//! Flag-free manual sync: ordinary Rust outcomes with explicit scope admission.
use super::{
    ABSENT, live_show, output,
    protected_backup::{directory, same_directory, suffix},
};
use rusqlite::{Connection, Transaction};
use rustix::{
    fs::{self as rx, AtFlags, FlockOperation, Mode, OFlags},
    io::Errno,
};
use std::{ffi::OsStr, fs::File, os::unix::fs::MetadataExt, path::Path, process::ExitCode};

#[path = "local_sync_cleanup.rs"]
mod local_sync_cleanup;
#[path = "local_sync_stale.rs"]
mod local_sync_stale;
#[path = "local_sync_first_markdown.rs"]
pub(super) mod first_markdown;
#[path = "local_sync_first_dispatch.rs"]
mod first_dispatch;

pub(super) fn run_first(path: &Path, installed: &Path, uid: u32) -> Option<ExitCode> {
    first_dispatch::run(path, installed, uid)
}

const BASE: &str = include_str!("../../../../src/ai_memory/archive-schema-v1.sql");
const REVISIONS: &str = include_str!("../../../../src/ai_memory/archive-schema-revisions.sql");
const UNBOUND: &[u8] = b"{\"error\": {\"code\": \"invalid_configuration\", \"message\": \"Set a notebook ID with init --notebook-id before syncing\"}}\n";
const FAILURE: &[u8] = b"{\"error\": {\"code\": \"operation_failed\", \"message\": \"Operation failed; archive retained. Check configuration and retry.\"}}\n";
const QUERY_FAILURE: &str = "local_sync_projection_failed";

fn schema(db: &Connection) -> rusqlite::Result<Vec<(String, String, String, Option<String>)>> {
    let mut query = db.prepare(
        "SELECT type,name,tbl_name,CASE WHEN length(sql)<=16384 THEN sql END
         FROM main.sqlite_schema ORDER BY type COLLATE BINARY,name COLLATE BINARY LIMIT 100",
    )?;
    query
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect()
}

fn is_canonical_unbound(tx: &Transaction<'_>) -> Result<bool, &'static str> {
    let reference = Connection::open_in_memory().map_err(|_| QUERY_FAILURE)?;
    reference.execute_batch(BASE).map_err(|_| QUERY_FAILURE)?;
    reference
        .execute_batch(REVISIONS)
        .map_err(|_| QUERY_FAILURE)?;
    if schema(tx).map_err(|_| QUERY_FAILURE)? != schema(&reference).map_err(|_| QUERY_FAILURE)? {
        return Ok(false);
    }
    // In the ordinary CLI, missing/null/empty configuration returns the fixed
    // error before adapter construction. Leave noncanonical values to Python.
    tx.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM main.settings
         WHERE key='notebook_id' AND NOT (typeof(value)='text' AND value IN ('null','\"\"')))",
        [],
        |row| row.get(0),
    )
    .map_err(|_| QUERY_FAILURE)
}

fn private(meta: &std::fs::Metadata, uid: u32) -> bool {
    meta.is_file() && meta.uid() == uid && meta.nlink() == 1 && meta.mode() & 0o7777 == 0o600
}

fn lock_named(parent: &File, leaf: &OsStr, opened: &File, uid: u32) -> bool {
    opened.metadata().is_ok_and(|meta| {
        private(&meta, uid)
            && rx::statat(parent, leaf, AtFlags::SYMLINK_NOFOLLOW).is_ok_and(|stat| {
                (
                    stat.st_dev,
                    stat.st_ino,
                    stat.st_uid,
                    stat.st_mode,
                    stat.st_nlink,
                ) == (
                    meta.dev(),
                    meta.ino(),
                    meta.uid(),
                    meta.mode(),
                    meta.nlink(),
                )
            })
    })
}

fn open_lock(parent: &File, name: &OsStr, uid: u32) -> Option<File> {
    let flags = OFlags::RDWR | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = match rx::openat(parent, name, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => match rx::openat(
            parent,
            name,
            flags | OFlags::CREATE | OFlags::EXCL,
            Mode::RUSR | Mode::WUSR,
        ) {
            Ok(created) => {
                rx::fchmod(&created, Mode::RUSR | Mode::WUSR).ok()?;
                created
            }
            Err(Errno::EXIST) => rx::openat(parent, name, flags, Mode::empty()).ok()?,
            Err(_) => return None,
        },
        Err(_) => return None,
    };
    let lock = File::from(fd);
    if !lock_named(parent, name, &lock, uid) {
        return None;
    }
    // Do not claim the unbound outcome if another owner holds the lease. The
    // established owner keeps its normal busy/error handling in that case.
    rx::flock(&lock, FlockOperation::NonBlockingLockExclusive).ok()?;
    Some(lock)
}

pub(super) fn run_prompt(
    packet: &memory_rust_catalog::prompt_sync_binding::Packet,
    installed: &Path,
    uid: u32,
) -> Option<ExitCode> {
    local_sync_cleanup::run_bound(packet.path(), Some(packet))
        .or_else(|| first_dispatch::run_prompt(packet, installed, uid))
}

pub(super) fn run(path: &Path) -> Option<ExitCode> {
    if let Some(exit) = local_sync_cleanup::run(path).or_else(|| local_sync_stale::run(path)) {
        return Some(exit);
    }

    let uid = rustix::process::geteuid().as_raw();
    let before = match path.symlink_metadata() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Some(output(ABSENT.as_bytes(), ExitCode::FAILURE));
        }
        Ok(meta) if uid != 0 && private(&meta, uid) => meta,
        _ => return None,
    };
    let id = (before.dev(), before.ino());
    let parent_path = path.parent()?;
    let parent = directory(parent_path, uid)?;
    // Store validates the selected archive before its sync lock can be
    // created. Do not leave lock artifacts beside non-Memory or configured
    // files while declining. This is only a preflight, not authority: repeat
    // the entire eligibility check under the lock below.
    match live_show::inspect_cli_owner_at(path, id, is_canonical_unbound) {
        None | Some(Ok(false)) => return None,
        Some(Ok(true)) => (),
        Some(Err(_)) => return Some(output(FAILURE, ExitCode::FAILURE)),
    }
    let lock_leaf = suffix(path.file_name()?, ".sync.lock");
    let lock = open_lock(&parent, &lock_leaf, uid)?;
    let stable = || {
        same_directory(&parent, parent_path)
            && lock_named(&parent, &lock_leaf, &lock, uid)
            && path
                .symlink_metadata()
                .is_ok_and(|now| private(&now, uid) && (now.dev(), now.ino()) == id)
    };

    // The reader pins archive identity and fences WAL generation. No widened
    // admission: unsupported schema/settings can decline before any outcome.
    let inspected = live_show::inspect_cli_owner_at(path, id, |tx| {
        if !stable() {
            return Err(QUERY_FAILURE);
        }
        is_canonical_unbound(tx)
    });
    match inspected {
        Some(Ok(true)) if stable() => Some(output(UNBOUND, ExitCode::FAILURE)),
        None | Some(Ok(false)) if stable() => None,
        _ => Some(output(FAILURE, ExitCode::FAILURE)),
    }
}
