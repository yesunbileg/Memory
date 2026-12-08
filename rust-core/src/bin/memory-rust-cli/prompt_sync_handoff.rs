//! Private inherited pipe for the paired native mem worker. The compatible
//! worker receives the original bytes via another private pipe and exec,
//! preserving the actual worker PID/process group.
use memory_rust_catalog::prompt_sync_binding::Packet;
use rustix::{
    fs::{FileType, fstat},
    pipe::{PipeFlags, pipe_with},
};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::unix::{fs::MetadataExt, process::CommandExt},
    path::Path,
    process::{Command, ExitCode, Stdio},
};

fn fallback(shim: &Path, uid: u32, bytes: &[u8]) -> ExitCode {
    if !super::trusted_script(shim, uid) {
        return ExitCode::from(2);
    }
    let Ok((reader, writer)) = pipe_with(PipeFlags::CLOEXEC) else {
        return ExitCode::from(2);
    };
    // The bounded packet fits Linux PIPE_BUF; no second process or thread.
    if File::from(writer).write_all(bytes).is_err() {
        return ExitCode::from(2);
    }
    let _ = Command::new(shim)
        .arg("--native-prompt-sync-worker")
        .env_remove("PYTHONPATH")
        .env_remove("PYTHONHOME")
        .env("PYTHONSAFEPATH", "1")
        .stdin(Stdio::from(File::from(reader)))
        .stdout(Stdio::null())
        .exec();
    ExitCode::from(2)
}

pub(super) fn run(this: &Path, uid: u32) -> ExitCode {
    let declined = ExitCode::from(2);
    let stdin = io::stdin();
    if uid == 0
        || !fstat(&stdin).is_ok_and(|s| FileType::from_raw_mode(s.st_mode) == FileType::Fifo)
    {
        return declined;
    }
    if !super::trusted_mcp_elf(this, uid) {
        return declined;
    }
    let mut bytes = Vec::new();
    if stdin.lock().take(4097).read_to_end(&mut bytes).is_err() {
        return declined;
    }
    let Some(packet) = Packet::parse(&bytes) else {
        return declined;
    };
    let path = packet.path();
    let Some(parent) = path.parent() else {
        return declined;
    };
    if !fs::canonicalize(path).is_ok_and(|resolved| resolved == path)
        || !fs::symlink_metadata(path).is_ok_and(|m| {
            m.is_file()
                && m.nlink() == 1
                && m.uid() == uid
                && m.mode() & 0o077 == 0
                && (m.dev(), m.ino()) == packet.identity()
        })
        || !fs::symlink_metadata(parent)
            .is_ok_and(|m| m.is_dir() && m.uid() == uid && m.mode() & 0o022 == 0)
    {
        return declined;
    }
    match super::local_sync::run_prompt(&packet, this, uid) {
        Some(code) => code,
        // None is pre-effects only. The existing worker independently
        // validates the exact packet before Store and inside its own lock.
        None => fallback(&this.with_file_name("mem-python"), uid, &bytes),
    }
}
