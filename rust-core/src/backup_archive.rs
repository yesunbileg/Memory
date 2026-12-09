//! Portable SQLite backups from a caller-owned, protected WAL snapshot.
use rusqlite::{
    Connection, OpenFlags, Transaction,
    backup::{Backup, StepResult},
};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsString,
    fs::{self, OpenOptions},
    io::ErrorKind,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path);
    name.push(suffix);
    name.into()
}

fn absent(path: &Path) -> Result<(), &'static str> {
    for entry in [
        path.into(),
        sidecar(path, "-wal"),
        sidecar(path, "-shm"),
        sidecar(path, "-journal"),
    ] {
        match entry.symlink_metadata() {
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Ok(_) => return Err("backup_destination_exists"),
            Err(_) => return Err("backup_destination_unavailable"),
        }
    }
    Ok(())
}

struct Temporary(PathBuf);
impl Drop for Temporary {
    fn drop(&mut self) {
        for entry in [
            &self.0,
            &sidecar(&self.0, "-wal"),
            &sidecar(&self.0, "-shm"),
            &sidecar(&self.0, "-journal"),
        ] {
            let _ = fs::remove_file(entry);
        }
    }
}

fn validate_snapshots(tx: &Transaction<'_>) -> Result<(), rusqlite::Error> {
    visit_snapshots(tx, |_, _, _| Ok(()))
}

fn visit_snapshots(
    tx: &Transaction<'_>,
    mut visit: impl FnMut(String, Vec<u8>, bool) -> Result<(), rusqlite::Error>,
) -> Result<(), rusqlite::Error> {
    let mut statement = tx.prepare(
        "SELECT j.segment_id,j.revision,j.title,o.snapshot,o.sha256,l.snapshot,l.title
         FROM main.sync_jobs j
         LEFT JOIN main.outbound_revisions o ON o.segment_id=j.segment_id AND o.revision=j.revision
         LEFT JOIN main.legacy_job_snapshots l ON l.job_id=j.id
         WHERE j.stage NOT IN ('done','superseded','cleanup','missing')",
    )?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let segment: String = row.get(0)?;
        let revision: i64 = row.get(1)?;
        let title: String = row.get(2)?;
        let prefix = format!("{segment}-r{revision}-");
        let valid_segment = segment.strip_prefix("SEG-").is_some_and(|digits| {
            !digits.is_empty() && digits.bytes().all(|digit| digit.is_ascii_digit())
        });
        if !valid_segment || revision < 0 {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let current: Option<Vec<u8>> = row.get(3)?;
        let (bytes, digest, immutable) = if let Some(bytes) = current {
            std::str::from_utf8(&bytes).map_err(|_| rusqlite::Error::InvalidQuery)?;
            let digest = format!("{:x}", Sha256::digest(&bytes));
            if row.get::<_, String>(4)? != digest {
                return Err(rusqlite::Error::InvalidQuery);
            }
            (bytes, digest, true)
        } else {
            let bytes: Vec<u8> = row.get(5)?;
            if row.get::<_, String>(6)? != title {
                return Err(rusqlite::Error::InvalidQuery);
            }
            let text = std::str::from_utf8(&bytes).map_err(|_| rusqlite::Error::InvalidQuery)?;
            let encoded = serde_json::to_vec(text).map_err(|_| rusqlite::Error::InvalidQuery)?;
            (bytes, format!("{:x}", Sha256::digest(encoded)), false)
        };
        if title != format!("{prefix}{}.md", &digest[..16]) {
            return Err(rusqlite::Error::InvalidQuery);
        }
        visit(title, bytes, immutable)?;
    }
    Ok(())
}

/// Publish a non-overwriting, 0600 backup from the exact validated archive snapshot.
///
/// The caller must pin a protected read-only WAL archive and provide an absolute
/// filename in an already-existing private directory it controls. This does not
/// acquire archive ownership or turn on backup for the ordinary CLI.
pub fn backup_pinned(tx: &Transaction<'_>, destination: &Path) -> Result<PathBuf, &'static str> {
    crate::validate_live_owner(tx)?;
    copy_pinned(tx, destination)
}

// Keep the native recovery admission deliberately narrow: existing immutable
// batches, or one legacy pending snapshot with at most one immutable peer.
// Larger mixed batches and multiple legacy snapshots retain the portable path.
fn recovery_within_limits(pending: u64, legacy: u64, bytes: u64) -> bool {
    pending <= 256
        && bytes <= 16 * 1024 * 1024
        && (legacy == 0 || (legacy == 1 && (1..=2).contains(&pending)))
}

/// Check recovery shape without reading snapshot payloads. This is admission
/// only; visit_snapshots must still verify the actual bytes and titles.
pub fn closed_restore_recovery_supported(tx: &Transaction<'_>) -> Result<bool, rusqlite::Error> {
    let (pending, legacy, bytes, invalid): (u64, u64, u64, u64) = tx.query_row(
        "SELECT count(*),
                COALESCE(sum(CASE WHEN o.snapshot IS NULL THEN 1 ELSE 0 END),0),
                COALESCE(sum(length(COALESCE(o.snapshot,l.snapshot))),0),
                COALESCE(sum(CASE WHEN typeof(COALESCE(o.snapshot,l.snapshot))!='blob' THEN 1 ELSE 0 END),0)
         FROM main.sync_jobs j
         LEFT JOIN main.outbound_revisions o ON o.segment_id=j.segment_id AND o.revision=j.revision
         LEFT JOIN main.legacy_job_snapshots l ON l.job_id=j.id
         WHERE j.stage NOT IN ('done','superseded','cleanup','missing')",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    Ok(invalid == 0 && recovery_within_limits(pending, legacy, bytes))
}

// Read-only v2 admission for a historical restore source. The shared
// valid_archive is intentionally v3-only; keep this exception confined to
// closed restore copies, never the active writer or live reader gates.
fn validate_closed_restore_source(tx: &Transaction<'_>) -> Result<(), &'static str> {
    let version: i64 = tx
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|_| "not_memory_archive")?;
    if version != 2 {
        return crate::valid_archive(tx);
    }
    if tx
        .pragma_query_value(None, "trusted_schema", |row| row.get::<_, bool>(0))
        .map_err(|_| "restore_source_unsupported")?
    {
        return Err("unsafe_owner_settings");
    }
    let tables: i64 = tx
        .query_row(
            "SELECT count(*) FROM main.sqlite_schema WHERE type='table' AND name IN (
             'conversations','messages','segments','segment_messages','segment_metadata',
             'segment_parents','source_map','sync_jobs','checkpoints','settings',
             'outbound_revisions','source_receipts','legacy_job_snapshots','registered_sources')",
            [],
            |row| row.get(0),
        )
        .map_err(|_| "not_memory_archive")?;
    if tables != 14 {
        return Err("not_memory_archive");
    }
    let marker: bool = tx
        .query_row(
            r#"SELECT EXISTS(SELECT 1 FROM main.settings WHERE key='receipt_key'
               AND typeof(value)='text' AND length(value)=66
               AND substr(value,1,1)='"' AND substr(value,-1)='"'
               AND substr(value,2,64) NOT GLOB '*[^0-9a-f]*')"#,
            [],
            |row| row.get(0),
        )
        .map_err(|_| "not_memory_archive")?;
    if !marker {
        return Err("not_memory_archive");
    }
    let unsafe_objects: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='trigger'
            OR (type='table' AND sql LIKE 'CREATE VIRTUAL TABLE%'))",
            [],
            |row| row.get(0),
        )
        .map_err(|_| "restore_source_unsupported")?;
    if unsafe_objects {
        return Err("restore_source_unsupported");
    }
    Ok(())
}

/// Produce a staged copy of a validated, closed v2 or v3 backup. A restore with
/// pending recovery snapshots must use a caller that also preserves those files
/// in a private recovery workspace before exposing the new archive path.
pub fn copy_closed_for_restore(
    tx: &Transaction<'_>,
    destination: &Path,
) -> Result<(PathBuf, Vec<(String, Vec<u8>)>), &'static str> {
    validate_closed_restore_source(tx)?;
    if !tx
        .is_readonly(rusqlite::DatabaseName::Main)
        .map_err(|_| "restore_source_unsupported")?
        || tx
            .transaction_state(Some(rusqlite::DatabaseName::Main))
            .map_err(|_| "restore_source_unsupported")?
            != rusqlite::TransactionState::Read
    {
        return Err("restore_source_unsupported");
    }
    let mode: String = tx
        .query_row("PRAGMA main.journal_mode", [], |r| r.get(0))
        .map_err(|_| "restore_source_unsupported")?;
    if mode != "delete" {
        return Err("restore_source_unsupported");
    }
    if !closed_restore_recovery_supported(tx).map_err(|_| "restore_snapshot_unavailable")? {
        return Err("restore_snapshot_unavailable");
    }
    let mut recovery = Vec::new();
    let mut total = 0_u64;
    let mut legacy = 0_u64;
    visit_snapshots(tx, |title, bytes, immutable| {
        total = total
            .checked_add(bytes.len() as u64)
            .ok_or(rusqlite::Error::InvalidQuery)?;
        legacy += u64::from(!immutable);
        if !recovery_within_limits(recovery.len() as u64 + 1, legacy, total) {
            return Err(rusqlite::Error::InvalidQuery);
        }
        recovery.push((title, bytes));
        Ok(())
    })
    .map_err(|_| "restore_snapshot_unavailable")?;
    copy_pinned(tx, destination).map(|path| (path, recovery))
}

fn copy_pinned(tx: &Transaction<'_>, destination: &Path) -> Result<PathBuf, &'static str> {
    copy_database(tx, destination, true)
}

// The migration writer has already reserved the original database and this
// independent read transaction pins its pre-DDL image. A v1 archive has no
// immutable revision tables yet, so its recovery image cannot use v3 validation.
pub(crate) fn copy_pre_v2(
    tx: &Transaction<'_>,
    destination: &Path,
) -> Result<PathBuf, &'static str> {
    if tx
        .pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
        .ok()
        != Some(1)
        || !tx
            .is_readonly(rusqlite::DatabaseName::Main)
            .unwrap_or(false)
        || tx
            .transaction_state(Some(rusqlite::DatabaseName::Main))
            .ok()
            != Some(rusqlite::TransactionState::Read)
    {
        return Err("restore_source_unsupported");
    }
    copy_database(tx, destination, false)
}

fn copy_database(
    tx: &Transaction<'_>,
    destination: &Path,
    snapshots: bool,
) -> Result<PathBuf, &'static str> {
    if !tx
        .pragma_query_value(None, "query_only", |row| row.get::<_, bool>(0))
        .map_err(|_| "archive_unavailable")?
    {
        return Err("unsafe_owner_settings");
    }
    let filename = destination
        .file_name()
        .ok_or("backup_destination_unavailable")?;
    let parent = destination
        .parent()
        .ok_or("backup_destination_unavailable")?;
    if !parent.is_absolute()
        || destination != parent.join(filename)
        || parent.canonicalize().ok().as_deref() != Some(parent)
        || !parent
            .metadata()
            .is_ok_and(|data| data.is_dir() && data.permissions().mode() & 0o077 == 0)
    {
        return Err("backup_destination_unavailable");
    }
    absent(destination)?;
    if snapshots {
        validate_snapshots(tx).map_err(|_| "backup_snapshot_unavailable")?;
    }

    let path = parent.join(format!(
        ".memory-rust-db-{}-{}",
        std::process::id(),
        NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
    ));
    let file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&path)
        .map_err(|_| "backup_destination_unavailable")?;
    let temporary = Temporary(path);
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(|_| "backup_destination_unavailable")?;
    let mut db = Connection::open_with_flags(
        &temporary.0,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| "backup_destination_unavailable")?;
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL;")
        .map_err(|_| "backup_failed")?;
    {
        let backup = Backup::new(tx, &mut db).map_err(|_| "backup_failed")?;
        let start = Instant::now();
        loop {
            match backup.step(128).map_err(|_| "backup_failed")? {
                StepResult::Done => break,
                _ if start.elapsed() >= Duration::from_secs(15) => return Err("backup_timeout"),
                StepResult::Busy | StepResult::Locked => thread::sleep(Duration::from_millis(10)),
                _ => {}
            }
        }
    }
    let mode: String = db
        .query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))
        .map_err(|_| "backup_failed")?;
    let health: String = db
        .query_row("PRAGMA quick_check", [], |row| row.get(0))
        .map_err(|_| "backup_integrity_failed")?;
    let invalid_reference: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_foreign_key_check)",
            [],
            |row| row.get(0),
        )
        .map_err(|_| "backup_integrity_failed")?;
    if mode != "delete" || health != "ok" || invalid_reference {
        return Err("backup_integrity_failed");
    }
    db.close().map_err(|_| "backup_failed")?;
    file.sync_all().map_err(|_| "backup_failed")?;
    absent(destination)?;
    fs::hard_link(&temporary.0, destination).map_err(|error| {
        if error.kind() == ErrorKind::AlreadyExists {
            "backup_destination_exists"
        } else {
            "backup_destination_unavailable"
        }
    })?;
    Ok(destination.into())
}

/// Read-only candidate names, never authorization to unlink. Caller must hold
/// the WAL lease or supply a closed detached backup; revalidate before deletion.
#[cfg(target_os = "linux")]
pub fn snapshot_prune_plan(
    tx: &Transaction<'_>,
    directory: &Path,
) -> Result<Vec<String>, &'static str> {
    use rustix::fs::{Dir, Mode, OFlags, open, openat};
    use std::{io::Read, os::unix::fs::MetadataExt};
    crate::valid_archive(tx)?;
    if !tx
        .is_readonly(rusqlite::DatabaseName::Main)
        .unwrap_or(false)
        || tx
            .transaction_state(Some(rusqlite::DatabaseName::Main))
            .ok()
            != Some(rusqlite::TransactionState::Read)
        || !tx
            .pragma_query_value(None, "query_only", |r| r.get::<_, bool>(0))
            .unwrap_or(false)
        || tx
            .pragma_query_value(None, "trusted_schema", |r| r.get::<_, bool>(0))
            .unwrap_or(true)
    {
        return Err("unsafe_owner_settings");
    }
    let mode: String = tx
        .query_row("PRAGMA main.journal_mode", [], |r| r.get(0))
        .map_err(|_| "archive_unavailable")?;
    if mode == "wal" {
        crate::validate_live_owner(tx)?;
    } else if mode != "delete" {
        return Err("archive_unavailable");
    }
    let invalid: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_foreign_key_check)",
            [],
            |r| r.get(0),
        )
        .map_err(|_| "archive_integrity_failed")?;
    if invalid {
        return Err("archive_integrity_failed");
    }
    let dir = match open(
        directory,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(dir) => dir,
        Err(rustix::io::Errno::NOENT | rustix::io::Errno::NOTDIR | rustix::io::Errno::LOOP) => {
            return Ok(Vec::new());
        }
        Err(_) => return Err("prune_directory_unavailable"),
    };
    let info = rustix::fs::fstat(&dir).map_err(|_| "prune_directory_unavailable")?;
    let uid = rustix::process::geteuid().as_raw();
    if info.st_uid != uid || info.st_mode & 0o022 != 0 {
        return Err("prune_directory_unprotected");
    }
    let mut candidates = Vec::new();
    let mut statement = tx
        .prepare(
            "SELECT j.stage,j.segment_id,j.revision,o.snapshot,o.sha256
         FROM main.sync_jobs j LEFT JOIN main.outbound_revisions o
         ON o.segment_id=j.segment_id AND o.revision=j.revision WHERE j.title=?1 LIMIT 2",
        )
        .map_err(|_| "archive_unavailable")?;
    for entry in Dir::read_from(&dir).map_err(|_| "prune_directory_unavailable")? {
        let entry = entry.map_err(|_| "prune_directory_unavailable")?;
        let Ok(name) = entry.file_name().to_str() else {
            continue;
        };
        let Some(body) = name
            .strip_prefix("SEG-")
            .and_then(|s| s.strip_suffix(".md"))
        else {
            continue;
        };
        let Some((segment, rest)) = body.split_once("-r") else {
            continue;
        };
        let Some((revision, prefix)) = rest.split_once('-') else {
            continue;
        };
        if segment.is_empty()
            || revision.is_empty()
            || !segment.bytes().all(|b| b.is_ascii_digit())
            || !revision.bytes().all(|b| b.is_ascii_digit())
            || prefix.len() != 16
            || !prefix
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            continue;
        }
        let mut rows = statement.query([name]).map_err(|_| "archive_unavailable")?;
        let Some(row) = rows.next().map_err(|_| "archive_unavailable")? else {
            continue;
        };
        let (Ok(stage), Ok(segment), Ok(revision), Ok(Some(snapshot)), Ok(Some(sha))) = (
            row.get::<_, String>(0),
            row.get::<_, String>(1),
            row.get::<_, i64>(2),
            row.get::<_, Option<Vec<u8>>>(3),
            row.get::<_, Option<String>>(4),
        ) else {
            continue;
        };
        if rows.next().map_err(|_| "archive_unavailable")?.is_some()
            || !matches!(stage.as_str(), "done" | "superseded")
            || name != format!("{segment}-r{revision}-{prefix}.md")
            || sha != format!("{:x}", Sha256::digest(&snapshot))
            || !sha.starts_with(prefix)
        {
            continue;
        }
        let Ok(fd) = openat(
            &dir,
            entry.file_name(),
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) else {
            continue;
        };
        let mut file = fs::File::from(fd);
        let Ok(before) = file.metadata() else {
            continue;
        };
        if !before.is_file() || before.uid() != uid || before.len() != snapshot.len() as u64 {
            continue;
        }
        let mut buffer = [0u8; 8192];
        let mut equal = true;
        for chunk in snapshot.chunks(buffer.len()) {
            if file.read_exact(&mut buffer[..chunk.len()]).is_err()
                || &buffer[..chunk.len()] != chunk
            {
                equal = false;
                break;
            }
        }
        if !equal || !matches!(file.read(&mut buffer[..1]), Ok(0)) {
            continue;
        }
        let Ok(after) = file.metadata() else { continue };
        if before.len() == after.len()
            && before.mtime() == after.mtime()
            && before.mtime_nsec() == after.mtime_nsec()
            && before.ctime() == after.ctime()
            && before.ctime_nsec() == after.ctime_nsec()
        {
            candidates.push(name.to_owned());
        }
    }
    candidates.sort_unstable();
    Ok(candidates)
}

/// Read-only diagnostic for a private, closed portable v3 backup. The caller
/// must keep the backup closed and unchanged. This is neither proof of
/// authenticity/source equivalence nor authorization to restore.
#[cfg(target_os = "linux")]
#[derive(Debug, serde::Serialize, PartialEq, Eq)]
pub struct BackupVerification {
    pub schema_version: i64,
    pub integrity_ok: bool,
    pub pending_snapshots: u64,
    pub immutable_snapshots: u64,
    pub legacy_snapshots: u64,
    pub recovery_bytes: u64,
    pub recovery_within_native_restore_limits: bool,
}

#[cfg(target_os = "linux")]
pub fn verify_closed_backup(path: &Path) -> Result<BackupVerification, &'static str> {
    use std::os::unix::fs::MetadataExt;
    const UNPROTECTED: &str = "backup_path_unprotected";
    const CHANGED: &str = "backup_changed";
    let uid = rustix::process::geteuid().as_raw();
    let parent = path.parent().ok_or(UNPROTECTED)?;
    if uid == 0 || !path.is_absolute() || path.canonicalize().ok().as_deref() != Some(path) {
        return Err(UNPROTECTED);
    }
    let identity = || -> Result<_, &'static str> {
        for ancestor in parent.ancestors() {
            let m = ancestor.symlink_metadata().map_err(|_| UNPROTECTED)?;
            if !m.is_dir()
                || (m.uid() != 0 && m.uid() != uid)
                || (m.mode() & 0o022 != 0 && m.mode() & 0o1000 == 0)
            {
                return Err(UNPROTECTED);
            }
        }
        let directory = parent.symlink_metadata().map_err(|_| UNPROTECTED)?;
        let file = path.symlink_metadata().map_err(|_| UNPROTECTED)?;
        if directory.uid() != uid
            || directory.mode() & 0o7777 != 0o700
            || !file.is_file()
            || file.uid() != uid
            || file.nlink() != 1
            || file.mode() & 0o7777 != 0o600
        {
            return Err(UNPROTECTED);
        }
        for suffix in ["-wal", "-shm", "-journal"] {
            match sidecar(path, suffix).symlink_metadata() {
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                _ => return Err("snapshot_required"),
            }
        }
        Ok((
            (directory.dev(), directory.ino()),
            (
                file.dev(),
                file.ino(),
                file.len(),
                file.mtime(),
                file.mtime_nsec(),
                file.ctime(),
                file.ctime_nsec(),
            ),
        ))
    };
    let before = identity()?;
    // Reuse the existing header, closed-pager, schema, sidecar and pinned
    // read-only transaction gates. No application data is written or returned.
    let report = crate::storage::inspect_detached_snapshot(path, |tx| {
        let health: String = tx
            .query_row("PRAGMA main.integrity_check(1)", [], |r| r.get(0))
            .map_err(|_| "backup_integrity_failed")?;
        let invalid: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_foreign_key_check)",
                [],
                |r| r.get(0),
            )
            .map_err(|_| "backup_integrity_failed")?;
        if health != "ok" || invalid {
            return Err("backup_integrity_failed");
        }
        let mut report = BackupVerification {
            schema_version: crate::SCHEMA_VERSION,
            integrity_ok: true,
            pending_snapshots: 0,
            immutable_snapshots: 0,
            legacy_snapshots: 0,
            recovery_bytes: 0,
            recovery_within_native_restore_limits: false,
        };
        visit_snapshots(tx, |_, bytes, immutable| {
            report.pending_snapshots = report
                .pending_snapshots
                .checked_add(1)
                .ok_or(rusqlite::Error::InvalidQuery)?;
            if immutable {
                report.immutable_snapshots += 1;
            } else {
                report.legacy_snapshots += 1;
            }
            report.recovery_bytes = report
                .recovery_bytes
                .checked_add(bytes.len() as u64)
                .ok_or(rusqlite::Error::InvalidQuery)?;
            Ok(())
        })
        .map_err(|_| "backup_snapshot_unavailable")?;
        // Mirrors the recovery payload limits of copy_closed_for_restore.
        // Other restore admission and publication requirements still apply.
        report.recovery_within_native_restore_limits = recovery_within_limits(
            report.pending_snapshots,
            report.legacy_snapshots,
            report.recovery_bytes,
        );
        Ok(report)
    })?;
    if identity().map_err(|_| CHANGED)? != before {
        return Err(CHANGED);
    }
    Ok(report)
}
