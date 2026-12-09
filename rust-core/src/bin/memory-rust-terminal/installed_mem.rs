//! Wheel-installed Mem launcher. Dispatch an admitted archive before any Python.

use crate::{chat_session, inline_reader, service_shell};
use rustix::fs::{Mode, OFlags, open, openat};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    env,
    ffi::{OsStr, OsString},
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    os::fd::AsRawFd,
    os::unix::{ffi::OsStrExt, fs::MetadataExt, process::CommandExt},
    path::{Component, Path, PathBuf},
    process::{Command, ExitCode},
};

#[path = "enrollment_write.rs"]
mod enrollment_write;

const RECEIPT_LIMIT: u64 = 512;
const SERVICE_LIMIT: u64 = 4096;
const SERVICE_UNREADABLE: &str =
    "Isolated reader enrollment is unreadable; use mem --textual to bypass.";
const SERVICE_INVALID: &str = "Isolated reader enrollment is invalid; use mem --textual to bypass.";
const SERVICE_TTY: &str = "Isolated archive reading requires an interactive Linux terminal.";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotReceipt {
    version: u8,
    stamp: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ServiceReceipt {
    version: u8,
    scope: (String, String, String, Vec<String>),
}

fn terminal_ok() -> bool {
    chat_session::interactive()
        && env::var_os("TERM").is_some_and(|term| !term.is_empty() && term != "dumb")
}

fn requested_archive(args: &[OsString]) -> Option<PathBuf> {
    let raw = match args {
        [flag, value] if flag == "--db" => value.as_os_str(),
        [equals] => OsStr::from_bytes(equals.as_bytes().strip_prefix(b"--db=")?),
        _ => return None,
    };
    let path = Path::new(raw);
    if !path.is_absolute() || path.components().any(|p| p == Component::ParentDir) {
        return None;
    }
    // Python's Path normalized repeated slash / dot components before naming
    // receipts. Keep the spelling of ordinary filenames, including non-UTF-8.
    Some(path.components().collect())
}

fn state_base() -> Result<Option<PathBuf>, ()> {
    let base = env::var_os("XDG_STATE_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".local/state"))
        });
    match base {
        Some(path) if path.is_absolute() => Ok(Some(path)),
        Some(_) => Err(()),
        // Native admission never discovers a hidden home through passwd/NSS.
        // Without an explicit HOME/XDG, keep the ordinary compatibility UI,
        // which does not repeat the native receipt admission.
        None => Ok(None),
    }
}

fn receipt_dir(base: &Path, category: &str) -> Option<File> {
    let directory = base.join("ai-memory").join(category);
    if directory.canonicalize().ok()? != directory {
        return None;
    }
    let opened = File::from(
        open(
            &directory,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .ok()?,
    );
    let meta = opened.metadata().ok()?;
    let uid = rustix::process::geteuid().as_raw();
    let current = directory.symlink_metadata().ok()?;
    (meta.is_dir()
        && meta.uid() == uid
        && meta.mode() & 0o077 == 0
        && (meta.dev(), meta.ino()) == (current.dev(), current.ino()))
        .then_some(opened)
}

fn read_receipt(directory: &File, name: &OsStr, limit: u64) -> Option<Vec<u8>> {
    let file = File::from(
        openat(
            directory,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .ok()?,
    );
    let meta = file.metadata().ok()?;
    let uid = rustix::process::geteuid().as_raw();
    if !meta.is_file()
        || meta.uid() != uid
        || meta.mode() & 0o077 != 0
        || meta.nlink() != 1
        || !(1..=limit).contains(&meta.len())
    {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 == meta.len()).then_some(bytes)
}

fn snapshot_receipt(base: &Path, archive: &Path) -> Option<SnapshotReceipt> {
    let directory = receipt_dir(base, "native-archive-enrollment")?;
    let name = format!("{:x}.json", Sha256::digest(archive.as_os_str().as_bytes()));
    let bytes = read_receipt(&directory, OsStr::new(&name), RECEIPT_LIMIT)?;
    let receipt: SnapshotReceipt = serde_json::from_slice(&bytes).ok()?;
    (receipt.version == 1
        && !receipt.stamp.is_empty()
        && receipt.stamp.len() <= 160
        && receipt
            .stamp
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b':' || b == b'-'))
    .then_some(receipt)
}

fn admitted_snapshot(path: &Path) -> Option<String> {
    if !terminal_ok() {
        return None;
    }
    let base = state_base().ok().flatten()?;
    let expected = snapshot_receipt(&base, path)?.stamp;
    chat_session::probe_enrolled(path, &expected).ok()?;
    (snapshot_receipt(&base, path)?.stamp == expected).then_some(expected)
}

fn enrolled_service() -> Result<Option<Vec<OsString>>, &'static str> {
    let Some(base) = state_base().map_err(|_| SERVICE_UNREADABLE)? else {
        return Ok(None);
    };
    let dir = base.join("ai-memory").join("isolated-reader-enrollment");
    match dir.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(SERVICE_UNREADABLE),
        Ok(_) => {}
    }
    let directory = receipt_dir(&base, "isolated-reader-enrollment").ok_or(SERVICE_UNREADABLE)?;
    let name = OsStr::new("scope.json");
    // Check absence relative to the protected directory descriptor so a
    // dangling symlink or unsafe file cannot turn opt-out into fallback.
    match rustix::fs::statat(&directory, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(_) => return Err(SERVICE_UNREADABLE),
        Ok(_) => {}
    }
    let packet = read_receipt(&directory, name, SERVICE_LIMIT).ok_or(SERVICE_UNREADABLE)?;
    let record: ServiceReceipt = serde_json::from_slice(&packet).map_err(|_| SERVICE_INVALID)?;
    let (socket, uid, instance, ids) = record.scope;
    if record.version != 1
        || !Path::new(&socket).is_absolute()
        || Path::new(&socket)
            .components()
            .any(|c| c == Component::ParentDir)
        || !(1..=107).contains(&socket.len())
        || socket.contains('\0')
        || uid
            .parse::<u32>()
            .ok()
            .filter(|n| *n != 0)
            .is_none_or(|n| n.to_string() != uid)
        || instance.len() != 32
        || !instance
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || !(1..=32).contains(&ids.len())
        || ids.iter().any(|id| !crate::valid_id(id))
        || ids.iter().collect::<std::collections::HashSet<_>>().len() != ids.len()
    {
        return Err(SERVICE_INVALID);
    }
    let mut args = vec![
        socket.into(),
        "--isolated-service-uid".into(),
        uid.into(),
        "--isolated-archive-id".into(),
        instance.into(),
    ];
    for id in ids {
        args.extend([OsString::from("--chat-id"), id.into()]);
    }
    Ok(Some(args))
}

fn protected_request(args: &[OsString]) -> Option<PathBuf> {
    if args.iter().filter(|arg| *arg == "--rust-archive").count() != 1 {
        return None;
    }
    let remainder = args
        .iter()
        .filter(|arg| *arg != "--rust-archive")
        .cloned()
        .collect::<Vec<_>>();
    requested_archive(&remainder)
}

fn report(result: Result<(), &'static str>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("mem: {error}");
            ExitCode::FAILURE
        }
    }
}

pub(super) fn trusted_shim(shim: &Path) -> bool {
    let uid = rustix::process::geteuid().as_raw();
    let Some(directory) = shim.parent().and_then(|path| path.symlink_metadata().ok()) else {
        return false;
    };
    if !directory.is_dir()
        || (directory.uid() != 0 && directory.uid() != uid)
        || directory.mode() & 0o022 != 0
    {
        return false;
    }
    shim.symlink_metadata().is_ok_and(|meta| {
        meta.is_file()
            && (meta.uid() == 0 || meta.uid() == uid)
            && meta.mode() & 0o6022 == 0
            && meta.mode() & 0o111 != 0
    })
}

fn installed_shim(this: &Path) -> Option<PathBuf> {
    let shim = this.with_file_name("mem-python");
    trusted_shim(&shim).then_some(shim)
}

fn private_owner_request(args: &[OsString], mode: &str) -> Option<PathBuf> {
    if args.iter().filter(|arg| *arg == mode).count() != 1 {
        return None;
    }
    let rest = args
        .iter()
        .filter(|arg| *arg != mode)
        .cloned()
        .collect::<Vec<_>>();
    requested_archive(&rest)
}

fn ordinary_archive(args: &[OsString]) -> Option<PathBuf> {
    // A repository override changes the backend implementation and config.
    // Do not substitute the packaged native runtime for that explicit choice.
    if env::var_os("AI_MEMORY_REPO").is_some() {
        return None;
    }
    let raw = match args {
        [] => env::var_os("AI_MEMORY_DB")
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "data/conversations.sqlite".into()),
        [flag, value] if flag == "--db" => value.clone(),
        [equals] => OsStr::from_bytes(equals.as_bytes().strip_prefix(b"--db=")?).to_owned(),
        _ => return None,
    };
    let input = PathBuf::from(raw);
    if input.as_os_str().is_empty()
        || input.as_os_str().as_bytes().starts_with(b"~")
        || input.components().any(|part| part == Component::ParentDir)
    {
        return None;
    }
    let full = if input.is_absolute() {
        input
    } else {
        env::current_dir().ok()?.join(input)
    };
    let path: PathBuf = full.components().collect();
    // Decline symlinks and unknown path spellings before accepting an input.
    (path.canonicalize().ok()? == path && path.to_str().is_some()).then_some(path)
}

pub(super) fn finish_handoff(
    owner: &chat_session::LocalOwner,
    line: &serde_json::Value,
) -> Result<(), &'static str> {
    use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, memfd_create};
    use rustix::io::{FdFlags, fcntl_setfd};
    const ERROR: &str = "compatibility_action_not_started";
    owner.check().map_err(|_| ERROR)?;
    let shim = owner
        .shim
        .as_deref()
        .filter(|path| trusted_shim(path))
        .ok_or(ERROR)?;
    let path = owner.path.to_str().ok_or(ERROR)?;
    let version = if owner.allow_idle_auto
        && owner
            .read(chat_session::idle_auto_enabled)
            .map_err(|_| ERROR)?
    {
        2
    } else {
        1
    };
    let packet = serde_json::to_vec(&serde_json::json!({
        "version": version, "path": path, "dev": owner.identity.0, "ino": owner.identity.1,
        "instance": owner.instance, "binding": owner.sync_binding, "input": line,
    }))
    .map_err(|_| ERROR)?;
    if packet.len() > 32_768 {
        return Err(ERROR);
    }
    let mut file = File::from(
        memfd_create(
            "memory-tui-handoff",
            MemfdFlags::ALLOW_SEALING | MemfdFlags::CLOEXEC,
        )
        .map_err(|_| ERROR)?,
    );
    file.write_all(&packet).map_err(|_| ERROR)?;
    file.seek(SeekFrom::Start(0)).map_err(|_| ERROR)?;
    fcntl_add_seals(
        &file,
        SealFlags::SEAL | SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE,
    )
    .map_err(|_| ERROR)?;
    fcntl_setfd(&file, FdFlags::empty()).map_err(|_| ERROR)?;
    // This replaces the now-clean native terminal. No shell, query in argv,
    // alternate archive, or second replay on return is permitted.
    let _error = Command::new(shim)
        .arg("--native-command-handoff")
        .arg(file.as_raw_fd().to_string())
        .arg("--db")
        .arg(path)
        .env_remove("PYTHONPATH")
        .env_remove("PYTHONHOME")
        .env("PYTHONSAFEPATH", "1")
        .exec();
    Err(ERROR)
}

pub fn dispatch_if_installed(args: &[OsString]) -> Option<ExitCode> {
    let executable = env::current_exe().ok()?;
    if executable.file_name() != Some(OsStr::new("mem")) {
        return None;
    }
    if let Some(code) = enrollment_write::dispatch(args) {
        return Some(code);
    }
    if let Some(archive) = private_owner_request(args, "--local-browse") {
        return Some(report(if terminal_ok() {
            chat_session::run_owner(archive, installed_shim(&executable))
        } else {
            Err("local_browse_requires_tty")
        }));
    }
    // Explicit only: the limited prompt cannot replace the full command set.
    if let Some(archive) = private_owner_request(args, "--native-prompt-sync") {
        return Some(report(if terminal_ok() {
            chat_session::run_sync_prompt(archive, installed_shim(&executable))
        } else {
            Err("native_prompt_sync_requires_tty")
        }));
    }
    if let Some(archive) = private_owner_request(args, "--native-prompt-pilot") {
        return Some(report(if terminal_ok() {
            chat_session::run_prompt_pilot(archive, installed_shim(&executable))
        } else {
            Err("native_prompt_pilot_requires_tty")
        }));
    }
    if args.is_empty() {
        match enrolled_service() {
            Ok(Some(binding)) => {
                return Some(report(if terminal_ok() {
                    service_shell::run(&binding)
                } else {
                    Err(SERVICE_TTY)
                }));
            }
            Err(error) => return Some(report(Err(error))),
            Ok(None) => {}
        }
    }
    if let Some(archive) = protected_request(args) {
        return Some(report(if chat_session::interactive() {
            chat_session::run_protected(archive, 50, None)
        } else {
            Err("protected_terminal_requires_tty")
        }));
    }
    if let Some(archive) = requested_archive(args) {
        if let Some(stamp) = admitted_snapshot(&archive) {
            return Some(report(chat_session::run_enrolled(&archive, &stamp)));
        }
    }
    // The explicit socket path already uses this same authenticated reader.
    // Preserve argparse for setup, unknown flags, and the explicit help path.
    if matches!(args, [verb, _, uid, _, instance, _, rest @ ..]
        if verb == "--isolated-socket" && uid == "--isolated-service-uid"
        && instance == "--isolated-archive-id" && !rest.is_empty())
        && !args
            .iter()
            .any(|arg| arg == "--help" || arg == "-h" || arg == "--enroll-isolated-reader")
    {
        return Some(report(if terminal_ok() {
            service_shell::run(&args[1..])
        } else {
            Err(SERVICE_TTY)
        }));
    }
    // size() reserves the last physical terminal column. A 32-column
    // terminal therefore has 31 usable cells; local input needs no shim.
    if terminal_ok() && inline_reader::size().is_ok_and(|(w, h)| w >= 31 && h >= 12) {
        if let Some(archive) = ordinary_archive(args) {
            if let Some(result) =
                chat_session::run_ordinary_prompt(archive, installed_shim(&executable))
            {
                return Some(report(result));
            }
        }
    }
    // Determine the compatibility destination from the installed executable,
    // never PATH, the current directory, the archive, or chosen config.
    if let Some(shim) = installed_shim(&executable) {
        let _error = Command::new(shim).args(args).exec();
    }
    eprintln!("mem: installed compatibility command unavailable; reinstall the wheel.");
    Some(ExitCode::FAILURE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_archive_arguments_only_and_python_hash_spelling() {
        assert_eq!(
            requested_archive(&["--db=//tmp/./fixture.sqlite".into()]),
            Some(PathBuf::from("/tmp/fixture.sqlite"))
        );
        for args in [
            vec!["--db".into(), "../fixture.sqlite".into()],
            vec!["--db=/tmp/../fixture.sqlite".into()],
            vec!["--db=/tmp/fixture.sqlite".into(), "--textual".into()],
        ] {
            assert_eq!(requested_archive(&args), None);
        }
    }
}
