//! The configured prompt's ordinary local-only manual sync completion.
use crate::chat_session::{LocalOwner, instance, manual_binding};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use rustix::{
    fs::{self as rx, AtFlags, FlockOperation, Mode, OFlags},
    io::Errno,
};
use std::{
    ffi::{OsStr, OsString},
    fs::File,
    os::unix::fs::MetadataExt,
    time::{Duration, Instant},
};

const BASE: &str = include_str!("../../../../src/ai_memory/archive-schema-v1.sql");
const REVISIONS: &str = include_str!("../../../../src/ai_memory/archive-schema-revisions.sql");
const PROJECTION: &str = "manual_local_sync_projection_unavailable";

pub(super) enum Outcome {
    Compatible,
    Completed,
    Busy,
    Changed,
    Unconfirmed,
}

impl Outcome {
    pub(super) fn banner(self) -> &'static str {
        match self {
            Self::Completed => "Sync complete: no publishable sources. Nothing sent.",
            Self::Busy => "Another archive operation or sync worker is active.",
            Self::Changed => "Sync archive changed or unavailable.",
            Self::Unconfirmed => "Local sync completion unconfirmed; check archive before retry.",
            Self::Compatible => unreachable!("compatibility keeps the existing sync worker"),
        }
    }
}

type Schema = Vec<(String, String, String, Option<String>)>;

fn schema(db: &Connection) -> rusqlite::Result<Schema> {
    let mut stmt = db.prepare(
        "SELECT type,name,tbl_name,CASE WHEN length(sql)<=16384 THEN sql END
         FROM main.sqlite_schema ORDER BY type COLLATE BINARY,name COLLATE BINARY LIMIT 100",
    )?;
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect()
}

fn eligible(db: &Connection) -> rusqlite::Result<bool> {
    // Without these shape checks, an empty archive may still need the
    // compatibility owner for migrations, hidden publication state or data
    // that would fail Store/status or NotebookLM adapter construction.
    let reference = Connection::open_in_memory()?;
    reference.execute_batch(BASE)?;
    reference.execute_batch(REVISIONS)?;
    if schema(db)? != schema(&reference)? {
        return Ok(false);
    }
    let clear = db.query_row(
        "SELECT NOT (
           EXISTS(SELECT 1 FROM main.segments)
           OR EXISTS(SELECT 1 FROM main.segment_messages)
           OR EXISTS(SELECT 1 FROM main.segment_metadata)
           OR EXISTS(SELECT 1 FROM main.segment_parents)
           OR EXISTS(SELECT 1 FROM main.source_map)
           OR EXISTS(SELECT 1 FROM main.sync_jobs)
           OR EXISTS(SELECT 1 FROM main.outbound_revisions)
           OR EXISTS(SELECT 1 FROM main.source_receipts)
           OR EXISTS(SELECT 1 FROM main.legacy_job_snapshots)
           OR EXISTS(SELECT 1 FROM main.registered_sources)
           OR EXISTS(SELECT 1 FROM main.checkpoints
                     WHERE key GLOB 'remote-absence:*' OR key GLOB 'cold-markdown:*')
           OR EXISTS(SELECT 1 FROM main.messages m
               LEFT JOIN main.conversations c ON c.id=m.conversation_id
               WHERE (c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:') IS NOT TRUE)
         )",
        [],
        |row| row.get::<_, bool>(0),
    )?;
    if !clear {
        return Ok(false);
    }
    for key in ["storage_path", "import_failures", "sync_preflight_errors"] {
        let raw: Option<String> = db
            .query_row(
                "SELECT value FROM main.settings WHERE key=?1 AND length(value)<=65536",
                [key],
                |r| r.get(0),
            )
            .optional()?;
        let Some(raw) = raw else {
            let present = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM main.settings WHERE key=?1)",
                [key],
                |r| r.get::<_, bool>(0),
            )?;
            if present {
                return Ok(false);
            }
            continue;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else {
            return Ok(false);
        };
        let accepted = match key {
            "storage_path" => {
                value.is_null()
                    || value.as_str().is_some_and(|path| {
                        !path.contains('\0') && (path.is_empty() || path.starts_with('/'))
                    })
            }
            "sync_preflight_errors" => value.as_array().is_some_and(|errors| {
                errors.iter().all(|e| {
                    e.as_object().is_none_or(|entry| {
                        entry
                            .get("reason")
                            .is_none_or(|reason| reason.is_null() || reason.is_string())
                    })
                })
            }),
            _ => value.is_array(),
        };
        if !accepted {
            return Ok(false);
        }
    }
    Ok(true)
}

fn suffix(leaf: &OsStr, end: &str) -> OsString {
    let mut value = leaf.to_os_string();
    value.push(end);
    value
}

fn private_at(parent: &File, leaf: &OsStr, uid: u32) -> Result<(u64, u64), Errno> {
    let stat = rx::statat(parent, leaf, AtFlags::SYMLINK_NOFOLLOW)?;
    if stat.st_mode & 0o177777 != 0o100600 || stat.st_uid != uid || stat.st_nlink != 1 {
        return Err(Errno::PERM);
    }
    Ok((stat.st_dev, stat.st_ino))
}

fn paired_sides(parent: &File, leaf: &OsStr, uid: u32) -> Option<Option<[(u64, u64); 2]>> {
    if private_at(parent, &suffix(leaf, "-journal"), uid) != Err(Errno::NOENT) {
        return None;
    }
    match (
        private_at(parent, &suffix(leaf, "-wal"), uid),
        private_at(parent, &suffix(leaf, "-shm"), uid),
    ) {
        (Ok(wal), Ok(shm)) => Some(Some([wal, shm])),
        (Err(Errno::NOENT), Err(Errno::NOENT)) => Some(None),
        _ => None,
    }
}

fn reset_preflight(db: &Connection) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO main.settings(key,value) VALUES('sync_preflight_errors','[]')
         ON CONFLICT(key) DO UPDATE SET value=excluded.value
         WHERE settings.value IS NOT excluded.value",
        [],
    )?;
    Ok(())
}

pub(super) fn complete(owner: &LocalOwner) -> Outcome {
    match owner.read(|tx| eligible(tx).map_err(|_| PROJECTION)) {
        Ok(true) => (),
        Ok(false) => return Outcome::Compatible,
        Err(PROJECTION) => return Outcome::Compatible,
        Err(_) => return Outcome::Changed,
    }
    let Some((parent_path, leaf)) = owner.path.parent().zip(owner.path.file_name()) else {
        return Outcome::Changed;
    };
    let uid = rustix::process::geteuid().as_raw();
    let Ok(dir) = rx::open(
        parent_path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) else {
        return Outcome::Changed;
    };
    let parent = File::from(dir);
    let Ok(parent_id) = parent.metadata() else {
        return Outcome::Changed;
    };
    let lock_leaf = suffix(leaf, ".sync.lock");
    let progress_leaf = suffix(leaf, ".sync-progress.json");
    let flags = OFlags::RDWR | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let opened = rx::openat(&parent, &lock_leaf, flags, Mode::empty()).or_else(|error| {
        if error != Errno::NOENT {
            return Err(error);
        }
        match rx::openat(
            &parent,
            &lock_leaf,
            flags | OFlags::CREATE | OFlags::EXCL,
            Mode::RUSR | Mode::WUSR,
        ) {
            Ok(created) => {
                rx::fchmod(&created, Mode::RUSR | Mode::WUSR)?;
                Ok(created)
            }
            Err(Errno::EXIST) => rx::openat(&parent, &lock_leaf, flags, Mode::empty()),
            Err(error) => Err(error),
        }
    });
    let Ok(lock) = opened else {
        return Outcome::Compatible;
    };
    let Ok(lock_id) = rx::fstat(&lock) else {
        return Outcome::Compatible;
    };
    if private_at(&parent, &lock_leaf, uid) != Ok((lock_id.st_dev, lock_id.st_ino)) {
        return Outcome::Compatible;
    }
    match rx::flock(&lock, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => (),
        Err(Errno::WOULDBLOCK) => return Outcome::Busy,
        Err(_) => return Outcome::Compatible,
    }
    let stable = || {
        parent_path.symlink_metadata().is_ok_and(|m| {
            m.is_dir()
                && m.uid() == uid
                && m.mode() & 0o022 == 0
                && (m.dev(), m.ino()) == (parent_id.dev(), parent_id.ino())
        }) && owner.path.canonicalize().as_deref().ok() == Some(owner.path.as_path())
            && private_at(&parent, leaf, uid) == Ok(owner.identity)
            && private_at(&parent, &lock_leaf, uid) == Ok((lock_id.st_dev, lock_id.st_ino))
    };
    let progress_missing = || private_at(&parent, &progress_leaf, uid) == Err(Errno::NOENT);
    if !stable() {
        return Outcome::Changed;
    }
    if !progress_missing() {
        // The worker normally removes this advisory sidecar on exit. Do not
        // leave a stale file while advertising exact local completion.
        return Outcome::Compatible;
    }
    let Some(before) = paired_sides(&parent, leaf, uid) else {
        return Outcome::Compatible;
    };
    let Ok(mut db) = Connection::open_with_flags(
        &owner.path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    ) else {
        return Outcome::Compatible;
    };
    let deadline = Instant::now() + Duration::from_millis(750);
    db.progress_handler(1_000, Some(move || Instant::now() >= deadline));
    if db.busy_timeout(Duration::from_millis(30)).is_err()
        || db
            .execute_batch(
                "PRAGMA trusted_schema=OFF; PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL;",
            )
            .is_err()
        || db
            .pragma_query_value(None, "journal_mode", |r| r.get::<_, String>(0))
            .as_deref()
            != Ok("wal")
    {
        return Outcome::Compatible;
    }
    let Ok(tx) = db.transaction_with_behavior(TransactionBehavior::Immediate) else {
        return if stable() {
            Outcome::Compatible
        } else {
            Outcome::Changed
        };
    };
    let Some(Some(observed)) = paired_sides(&parent, leaf, uid) else {
        return Outcome::Changed;
    };
    let verified = || {
        stable() && progress_missing() && paired_sides(&parent, leaf, uid) == Some(Some(observed))
    };
    if before.is_some_and(|pair| pair != observed)
        || !verified()
        || memory_rust_catalog::valid_archive(&tx).is_err()
        || instance(&tx).ok().as_deref() != Some(owner.instance.as_str())
        || manual_binding(&tx).ok().as_deref() != owner.sync_binding.as_deref()
    {
        return Outcome::Changed;
    }
    if !matches!(eligible(&tx), Ok(true)) {
        return if tx.rollback().is_ok() && stable() {
            Outcome::Compatible
        } else {
            Outcome::Changed
        };
    }
    if !verified() {
        return Outcome::Changed;
    }
    // This is the only persistent effect of the compatibility worker in
    // this exact scope. Once attempted, never hand off to another writer.
    if reset_preflight(&tx).is_err()
        || !verified()
        || tx.commit().is_err()
        || !verified()
        || db.close().is_err()
        || !stable()
    {
        return Outcome::Unconfirmed;
    }
    Outcome::Completed
}
