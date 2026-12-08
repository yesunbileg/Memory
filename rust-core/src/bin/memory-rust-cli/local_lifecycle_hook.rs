//! Preserve exact stdin when the guarded native lifecycle route declines.

use memory_rust_catalog::import_writer::local_lifecycle_hook::{
    self, EVENT_LIMIT, Outcome, Platform,
};
use std::{
    env,
    ffi::OsString,
    fs::File,
    io::{Read, Seek, Write, stdin},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
};

fn failed() -> ExitCode {
    eprintln!("AI Memory capture failed. Check the archive, event and source.");
    ExitCode::FAILURE
}

fn parse(args: &[OsString]) -> Option<(PathBuf, Platform, Option<PathBuf>)> {
    let (db, tail) = match args {
        [flag, db, tail @ ..] if flag == "--db" => (db.clone(), tail),
        [flag, tail @ ..] if flag.to_str()?.starts_with("--db=") => {
            (flag.to_str()?.strip_prefix("--db=")?.into(), tail)
        }
        _ => (
            env::var_os("AI_MEMORY_DB").unwrap_or_else(|| "data/conversations.sqlite".into()),
            args,
        ),
    };
    let [hook, platform, options @ ..] = tail else {
        return None;
    };
    if hook != "hook" {
        return None;
    }
    let platform = match platform.to_str()? {
        "codex" => Platform::Codex,
        "opencode" => Platform::OpenCode,
        _ => return None,
    };
    let mut source = None;
    let mut account_seen = false;
    let mut pairs = options.chunks_exact(2);
    for pair in pairs.by_ref() {
        match pair[0].to_str()? {
            "--account" if !account_seen && pair[1] == "local" => account_seen = true,
            "--source" if platform == Platform::OpenCode && source.is_none() => {
                let path = PathBuf::from(&pair[1]);
                if !path.is_absolute() {
                    return None;
                }
                source = Some(path);
            }
            _ => return None,
        }
    }
    if !pairs.remainder().is_empty() || (platform == Platform::OpenCode && source.is_none()) {
        return None;
    }
    let db = env::current_dir().ok()?.join(db);
    local_lifecycle_hook::might_admit(&db).then_some((db, platform, source))
}

pub(super) fn try_run(args: &[OsString], compatibility: Option<&Path>) -> Option<ExitCode> {
    let (archive, platform, source) = parse(args)?;
    let mut bytes = Vec::new();
    if stdin()
        .lock()
        .take(EVENT_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return Some(failed());
    }
    Some(
        match local_lifecycle_hook::run(&archive, platform, source.as_deref(), &bytes) {
            Outcome::Complete => ExitCode::SUCCESS,
            Outcome::Failed => failed(),
            Outcome::Portable => {
                if let Some(shim) = compatibility {
                    let buffer = (|| -> std::io::Result<File> {
                        let mut fd = File::from(rustix::fs::memfd_create(
                            "memory-hook-original",
                            rustix::fs::MemfdFlags::CLOEXEC | rustix::fs::MemfdFlags::ALLOW_SEALING,
                        )?);
                        fd.write_all(&bytes)?;
                        fd.rewind()?;
                        use rustix::fs::SealFlags as Seal;
                        rustix::fs::fcntl_add_seals(
                            &fd,
                            Seal::WRITE | Seal::GROW | Seal::SHRINK | Seal::SEAL,
                        )?;
                        Ok(fd)
                    })();
                    if let Ok(buffer) = buffer {
                        let _error = Command::new(shim)
                            .args(args)
                            .stdin(Stdio::from(buffer))
                            .exec();
                    }
                }
                failed()
            }
        },
    )
}
