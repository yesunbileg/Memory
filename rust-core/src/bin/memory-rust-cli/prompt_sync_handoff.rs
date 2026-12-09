//! Private inherited pipe for the paired native mem worker.
//! Validate the original packet before native dispatch; decline without retry.
use memory_rust_catalog::prompt_sync_binding::Packet;
use rustix::fs::{FileType, fstat};
use std::{
    fs,
    io::{self, Read},
    os::unix::fs::MetadataExt,
    path::Path,
    process::ExitCode,
};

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
        None => {
            eprintln!("Native prompt sync unavailable; archive retained.");
            declined
        }
    }
}
