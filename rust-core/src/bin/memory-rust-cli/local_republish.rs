//! Local explicit authorization for a missing notebook source; no transport.

use super::{
    ABSENT, output,
    protected_backup::{directory, same_directory, suffix},
};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use rustix::fs::{self as rx, AtFlags, FlockOperation, Mode, OFlags};
use std::{
    fs::File,
    os::{unix::fs::FileExt, unix::fs::MetadataExt},
    path::Path,
    process::ExitCode,
    time::{Duration, Instant},
};

const BASE: &str = include_str!("../../../../src/ai_memory/archive-schema-v1.sql");
const REVISIONS: &str = include_str!("../../../../src/ai_memory/archive-schema-revisions.sql");
const FAILED: &[u8] = b"{\"error\": {\"code\": \"operation_failed\", \"message\": \"Operation failed; archive retained. Check configuration and retry.\"}}\n";
const INVALID: &[u8] = b"{\"error\": {\"code\": \"invalid_configuration\", \"message\": \"Invalid input or configuration; check the selected archive and command arguments.\"}}\n";
const UNCERTAIN: &[u8] = b"{\"error\": {\"code\": \"republish_unconfirmed\", \"message\": \"Republish authorization could not be confirmed. Inspect the archive before retrying.\"}}\n";

#[derive(Clone, Copy, Eq, PartialEq)]
struct Identity(u64, u64);

fn private_named(parent: &File, name: &std::ffi::OsStr, uid: u32) -> Option<Identity> {
    let stat = rx::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW).ok()?;
    (stat.st_mode & 0o170000 == 0o100000
        && stat.st_mode & 0o7777 == 0o600
        && stat.st_uid == uid
        && stat.st_nlink == 1)
        .then_some(Identity(stat.st_dev, stat.st_ino))
}

fn sidecars(parent: &File, leaf: &std::ffi::OsStr, uid: u32) -> Option<Option<[Identity; 2]>> {
    let absent = |tail| {
        matches!(
            rx::statat(parent, suffix(leaf, tail), AtFlags::SYMLINK_NOFOLLOW),
            Err(rustix::io::Errno::NOENT)
        )
    };
    if !absent("-journal") {
        return None;
    }
    let wal = private_named(parent, &suffix(leaf, "-wal"), uid);
    let shm = private_named(parent, &suffix(leaf, "-shm"), uid);
    match (wal, shm) {
        (Some(wal), Some(shm)) => Some(Some([wal, shm])),
        (None, None) if absent("-wal") && absent("-shm") => Some(None),
        _ => None,
    }
}

fn schema(db: &Connection) -> rusqlite::Result<Vec<(String, String, String, Option<String>)>> {
    let mut query = db.prepare(
        "SELECT type,name,tbl_name,CASE WHEN length(sql)>16384 THEN '' ELSE sql END
         FROM main.sqlite_schema ORDER BY type COLLATE BINARY,name COLLATE BINARY LIMIT 100",
    )?;
    query
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect()
}

fn ordinary_notebook(tx: &Transaction<'_>) -> rusqlite::Result<bool> {
    let canonical = Connection::open_in_memory()?;
    canonical.execute_batch(BASE)?;
    canonical.execute_batch(REVISIONS)?;
    if schema(tx)? != schema(&canonical)? {
        return Ok(false);
    }
    let docs = tx
        .query_row(
            "SELECT value FROM main.settings WHERE key='docs_web_session'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    // Keep all nontrivial/malformed Docs options with the existing owner.
    Ok(matches!(docs.as_deref(), None | Some("false" | "null")))
}

fn has_missing(tx: &Transaction<'_>, id: &str) -> rusqlite::Result<bool> {
    tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.source_map sm
         JOIN main.segments s ON s.id=sm.segment_id
         WHERE sm.segment_id=?1 AND s.state!='retired' AND EXISTS (
            SELECT 1 FROM main.sync_jobs j WHERE j.segment_id=sm.segment_id AND j.stage='missing'))",
        [id],
        |row| row.get(0),
    )
}

fn authorize(tx: &Transaction<'_>, id: &str) -> rusqlite::Result<()> {
    tx.execute("DELETE FROM main.source_map WHERE segment_id=?1", [id])?;
    let prefix = format!("remote-absence:{id}:");
    tx.execute(
        "DELETE FROM main.checkpoints WHERE key>=?1 AND key<?2",
        params![&prefix, format!("{prefix}~")],
    )?;
    tx.execute(
        "UPDATE main.segments SET revision=revision+1 WHERE id=?1",
        [id],
    )?;
    tx.execute(
        "UPDATE main.sync_jobs SET stage='pending',new_source_id=NULL,next_attempt=0,error=NULL
         WHERE segment_id=?1 AND stage='missing'",
        [id],
    )?;
    Ok(())
}

pub(super) fn run(path: &Path, id: &str) -> Option<ExitCode> {
    if !id.strip_prefix("SEG-").is_some_and(|tail| {
        (1..=18).contains(&tail.len()) && tail.bytes().all(|b| b.is_ascii_digit())
    }) {
        return None;
    }
    if path
        .symlink_metadata()
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        return Some(output(ABSENT.as_bytes(), ExitCode::FAILURE));
    }
    let uid = rustix::process::geteuid().as_raw();
    if uid == 0 {
        return None;
    }
    let parent_path = path.parent()?;
    let parent = directory(parent_path, uid)?;
    let leaf = path.file_name()?;
    let db_identity = private_named(&parent, leaf, uid)?;
    let flags = OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let file = File::from(rx::openat(&parent, leaf, flags | OFlags::RDONLY, Mode::empty()).ok()?);
    let metadata = file.metadata().ok()?;
    let mut header = [0; 20];
    if Identity(metadata.dev(), metadata.ino()) != db_identity
        || file.read_exact_at(&mut header, 0).is_err()
        || &header[..16] != b"SQLite format 3\0"
        || header[18..20] != [2, 2]
    {
        return None;
    }
    let initial = sidecars(&parent, leaf, uid)?;
    let lock_name = suffix(leaf, ".sync.lock");
    let lock = File::from(
        rx::openat(
            &parent,
            &lock_name,
            flags | OFlags::RDWR | OFlags::CREATE,
            Mode::RUSR | Mode::WUSR,
        )
        .ok()?,
    );
    let lock_meta = lock.metadata().ok()?;
    let lock_id = Identity(lock_meta.dev(), lock_meta.ino());
    let owner_ok = || {
        same_directory(&parent, parent_path)
            && private_named(&parent, leaf, uid) == Some(db_identity)
            && private_named(&parent, &lock_name, uid) == Some(lock_id)
    };
    let failed = || Some(output(FAILED, ExitCode::FAILURE));
    if !owner_ok() {
        return None; // No transaction or ownership selected.
    }
    if rx::flock(&lock, FlockOperation::NonBlockingLockExclusive).is_err() || !owner_ok() {
        return failed(); // No alternative writer on the busy/rebound path.
    }
    let mut db = match Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    ) {
        Ok(db) => db,
        Err(_) => return failed(),
    };
    let deadline = Instant::now() + Duration::from_secs(4);
    db.progress_handler(1000, Some(move || Instant::now() >= deadline));
    if db.busy_timeout(Duration::from_millis(250)).is_err()
        || db
            .execute_batch(
                "PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL;",
            )
            .is_err()
        || !owner_ok()
    {
        return failed();
    }
    let tx = match db.transaction_with_behavior(TransactionBehavior::Immediate) {
        Ok(tx) => tx,
        Err(_) => return failed(),
    };
    let Some(Some(open_sidecars)) = sidecars(&parent, leaf, uid) else {
        return failed();
    };
    let verify = || owner_ok() && sidecars(&parent, leaf, uid) == Some(Some(open_sidecars));
    if initial.is_some_and(|pair| pair != open_sidecars) || !verify() {
        return failed();
    }
    if let Err(_) = memory_rust_catalog::valid_archive(&tx) {
        return if tx.rollback().is_ok() && owner_ok() {
            None
        } else {
            failed()
        };
    }
    match ordinary_notebook(&tx) {
        Ok(false) => {
            return if tx.rollback().is_ok() && owner_ok() {
                None
            } else {
                failed()
            };
        }
        Err(_) => return failed(),
        Ok(true) => {}
    }
    match has_missing(&tx, id) {
        Ok(false) if verify() => return Some(output(INVALID, ExitCode::FAILURE)),
        Ok(true) => {}
        _ => return failed(),
    }
    if !verify() || authorize(&tx, id).is_err() || !verify() {
        // A transaction may have staged writes. Never enter another writer.
        return failed();
    }
    if tx.commit().is_err() || !verify() || db.close().is_err() || !owner_ok() {
        return Some(output(UNCERTAIN, ExitCode::FAILURE));
    }
    let result = format!(
        "{{\n  \"republish_authorized\": \"{id}\",\n  \"action\": \"Run sync to publish the current revision.\"\n}}\n"
    );
    Some(output(result.as_bytes(), ExitCode::SUCCESS))
}
