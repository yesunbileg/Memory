//! Launches the native first-publication owner using a sealed local witness.
//! Presence of an approved file alone never substitutes for its SQLite owner.
use super::{
    super::{browser_connect::wheel_python, trusted_mcp_elf, trusted_script},
    first_markdown,
};
use memory_rust_catalog::prompt_sync_binding::{
    PUBLICATION_CLEANUP_PENDING_EXIT, PUBLICATION_COMPLETED_EXIT, PUBLICATION_UNCONFIRMED_EXIT,
    Packet,
};
use memory_rust_catalog::local_sync_prequeue::supports_current_publication;
use rustix::fs::{self, MemfdFlags, SealFlags};
use std::{
    fs::File,
    io::{Read, Seek, Write},
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    time::{Duration, Instant},
};

pub(super) fn run(path: &Path, installed: &Path, uid: u32) -> Option<ExitCode> {
    run_bound(path, installed, uid, None)
}

pub(super) fn run_prompt(packet: &Packet, installed: &Path, uid: u32) -> Option<ExitCode> {
    run_bound(packet.path(), installed, uid, Some(packet))
}

fn run_bound(path: &Path, installed: &Path, uid: u32, prompt: Option<&Packet>) -> Option<ExitCode> {
    // The old native owner creates policy-3 snapshots. Decline *before*
    // interpreter/worker probes or archive access, so the existing ordinary
    // publisher receives the untouched request for the current policy.
    if !supports_current_publication() {
        return None;
    }
    let worker = installed.with_file_name("memory-rust-sync-owner");
    let shim = installed.with_file_name("ai-memory-python");
    if !trusted_mcp_elf(&worker, uid)
        || !trusted_script(&shim, uid)
        || !supports(
            &worker,
            "--first-publication-owner-protocol",
            b"memory-first-publication-owner-v2\n",
        )
        || !trusted_mcp_elf(&worker, uid)
    {
        return None;
    }
    let python = wheel_python(&shim, uid)?;
    let mut lease = match first_markdown::select(path) {
        Ok(Some(lease)) => lease,
        Ok(None) => return run_unapproved(path, &worker, python, prompt),
        Err(_) => return Some(refused(prompt.is_some())),
    };
    if prompt.is_some_and(|p| p.identity() != lease.identity()) {
        return Some(refused(true));
    }
    let w = lease.witness();
    let storage = w
        .storage
        .as_deref()
        .filter(|s| Path::new(s).is_absolute())?;
    if w.snapshot.is_empty() || w.snapshot.len() > (2 * 1024 * 1024) {
        return None;
    }
    let (device, inode) = lease.identity();
    let mut packet = serde_json::json!({
        "version": 1, "archive": lease.archive(), "device": device, "inode": inode,
        "job_id": w.job_id, "segment": w.segment, "revision": w.revision,
        "title": w.title, "sha256": w.sha256, "original_hash": w.original_hash,
        "notebook": w.notebook, "instance": w.instance, "storage": storage,
        "python": python, "parent_pid": std::process::id(),
    });
    if let Some(prior) = &w.prior {
        packet["prior"] = serde_json::to_value(prior).ok()?;
    }
    if let Some(replacement) = &w.replacement {
        packet["replacement"] = serde_json::to_value(replacement).ok()?;
    }
    if let Some(prompt) = prompt {
        packet["prompt_binding"] = serde_json::json!(prompt.binding_digest());
    }
    let recheck = |lease: &mut first_markdown::FirstMarkdownLease| {
        let tx = lease.revalidate().ok()?;
        let bound = prompt.is_none_or(|p| p.matches_tx(&tx));
        tx.rollback().ok()?;
        bound.then_some(())
    };
    let prepared = (|| -> Option<(File, File)> {
        // Revalidation holds an owner transaction but the child must begin
        // its own scoped transaction after inheriting this same lock.
        recheck(&mut lease)?;
        Some((
            seal("memory-first-publication", &packet)?,
            lease.lock().try_clone().ok()?,
        ))
    })();
    let Some((packet, lock)) = prepared else {
        return Some(refused(prompt.is_some()));
    };
    let status = launch(&worker, "--owned-first-publication-v2", packet, lock);
    if prompt.is_some()
        && status.as_ref().is_ok_and(|s| s.code() == Some(79))
        && recheck(&mut lease).is_none()
    {
        return Some(refused(true));
    }
    drop(lease);
    interpret(status, prompt.is_some())
}

fn run_unapproved(
    path: &Path,
    worker: &Path,
    python: PathBuf,
    prompt: Option<&Packet>,
) -> Option<ExitCode> {
    if !supports(
        worker,
        "--first-prequeue-protocol",
        b"memory-first-prequeue-v6\n",
    ) {
        return None;
    }
    let mut lease = match first_markdown::select_unapproved(path) {
        Ok(Some(lease)) => lease,
        Ok(None) => return None,
        Err(_) => return Some(refused(prompt.is_some())),
    };
    if prompt.is_some_and(|p| p.identity() != lease.identity()) {
        return Some(refused(true));
    }
    let w = lease.witness();
    let storage = w
        .storage
        .as_deref()
        .filter(|s| Path::new(s).is_absolute())?;
    let (device, inode) = lease.identity();
    let mut packet = serde_json::json!({
        "version": 1, "archive": lease.archive(), "device": device, "inode": inode,
        "target": w.target, "prior": w.prior, "unapproved_replacement": w.replacement,
        "notebook": w.notebook, "instance": w.instance, "storage": storage,
        "binding": w.binding, "python": python, "parent_pid": std::process::id(),
    });
    if let Some(prompt) = prompt {
        packet["prompt_binding"] = serde_json::json!(prompt.binding_digest());
    }
    let recheck = |lease: &mut first_markdown::FirstMarkdownLease<
        first_markdown::UnapprovedMarkdownWitness,
    >| {
        let tx = lease.revalidate().ok()?;
        let bound = prompt.is_none_or(|p| p.matches_tx(&tx));
        tx.rollback().ok()?;
        bound.then_some(())
    };
    let prepared = (|| -> Option<(File, File)> {
        recheck(&mut lease)?;
        Some((
            seal("memory-first-prequeue", &packet)?,
            lease.lock().try_clone().ok()?,
        ))
    })();
    let Some((packet, lock)) = prepared else {
        return Some(refused(prompt.is_some()));
    };
    let outcome = launch(worker, "--owned-first-prequeue-v6", packet, lock);
    if prompt.is_some()
        && outcome.as_ref().is_ok_and(|s| s.code() == Some(79))
        && recheck(&mut lease).is_none()
    {
        return Some(refused(true));
    }
    drop(lease);
    interpret(outcome, prompt.is_some())
}

fn seal(name: &str, packet: &serde_json::Value) -> Option<File> {
    let mut file =
        File::from(fs::memfd_create(name, MemfdFlags::ALLOW_SEALING | MemfdFlags::CLOEXEC).ok()?);
    file.write_all(&serde_json::to_vec(packet).ok()?).ok()?;
    file.rewind().ok()?;
    fs::fcntl_add_seals(
        &file,
        SealFlags::SEAL | SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE,
    )
    .ok()?;
    Some(file)
}

fn launch(
    worker: &Path,
    operation: &str,
    packet: File,
    lock: File,
) -> std::io::Result<std::process::ExitStatus> {
    let status = Command::new(worker)
        .arg(operation)
        .arg(packet.as_raw_fd().to_string())
        .stdin(Stdio::from(lock))
        .status();
    // 79 proves no durable side effects; all other refusals are terminal.
    drop(packet);
    status
}

fn interpret(status: std::io::Result<std::process::ExitStatus>, prompt: bool) -> Option<ExitCode> {
    match status {
        Ok(status) if status.code() == Some(79) => None,
        Ok(status) if status.code() == Some(i32::from(PUBLICATION_CLEANUP_PENDING_EXIT)) => {
            Some(if prompt {
                ExitCode::from(PUBLICATION_CLEANUP_PENDING_EXIT)
            } else {
                ExitCode::SUCCESS
            })
        }
        Ok(status) if status.success() => Some(if prompt {
            ExitCode::from(PUBLICATION_COMPLETED_EXIT)
        } else {
            ExitCode::SUCCESS
        }),
        _ => Some(refused(prompt)),
    }
}

fn refused(prompt: bool) -> ExitCode {
    eprintln!("Native first publication was not confirmed. Check the archive before retrying.");
    if prompt {
        ExitCode::from(PUBLICATION_UNCONFIRMED_EXIT)
    } else {
        ExitCode::FAILURE
    }
}

fn supports(worker: &Path, operation: &str, response: &[u8]) -> bool {
    let Ok(mut child) = Command::new(worker)
        .arg(operation)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let limit = Instant::now() + Duration::from_millis(400);
    loop {
        match child.try_wait() {
            Ok(Some(exit)) if exit.success() => break,
            Ok(None) if Instant::now() < limit => std::thread::sleep(Duration::from_millis(2)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
    let Some(pipe) = child.stdout.take() else {
        return false;
    };
    let Ok(flags) = fs::fcntl_getfl(&pipe) else {
        return false;
    };
    if fs::fcntl_setfl(&pipe, flags | fs::OFlags::NONBLOCK).is_err() {
        return false;
    }
    let mut bytes = Vec::new();
    pipe.take(96).read_to_end(&mut bytes).is_ok() && bytes == response
}
