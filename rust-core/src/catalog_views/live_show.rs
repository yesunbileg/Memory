//! Private process route for an existing, trusted app-owned WAL archive.
//!
//! The eventual trusted caller must retain its ordinary owner open through
//! the child lifetime, keeping its WAL/SHM in place. Path and ownership gates
//! detect missing/substituted files, but do not establish a cross-process
//! lease. Normal SQLite SHM locking/read marks may occur; this route performs
//! no application writes, migrations, checkpoints, or journal-mode changes.

use crate::CatalogResult;
use rusqlite::{Connection, ErrorCode, OpenFlags, Transaction, TransactionBehavior};
use rustix::fs::{Mode, OFlags, open};
use std::{
    fs::{self, File, Metadata},
    io::{ErrorKind, Read},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const READ_BUDGET: Duration = Duration::from_millis(500);
const BUSY_WAIT: Duration = Duration::from_millis(40);
const UNPROTECTED: &str = "live_show_path_unprotected";
const NO_SIDECARS: &str = "live_show_sidecars_required";
const UNAVAILABLE: &str = "archive_unavailable";
const CHANGED: &str = "live_show_archive_changed";

#[derive(Clone, Copy, Eq, PartialEq)]
struct Identity {
    device: u64,
    inode: u64,
    mode: u32,
    uid: u32,
}

impl From<&Metadata> for Identity {
    fn from(stat: &Metadata) -> Self {
        Self {
            device: stat.dev(),
            inode: stat.ino(),
            mode: stat.mode(),
            uid: stat.uid(),
        }
    }
}

#[derive(Eq, PartialEq)]
struct Archive {
    directory: Identity,
    db: Identity,
    wal: Identity,
    shm: Identity,
}

fn companion(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn unprivileged_uid() -> CatalogResult<u32> {
    let status = fs::read_to_string("/proc/self/status").map_err(|_| UNPROTECTED)?;
    let uid = status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .and_then(|text| text.split_whitespace().nth(1))
        .and_then(|text| text.parse::<u32>().ok())
        .filter(|uid| *uid != 0)
        .ok_or(UNPROTECTED)?;
    let effective = status
        .lines()
        .find_map(|line| line.strip_prefix("CapEff:"))
        .and_then(|text| u64::from_str_radix(text.trim(), 16).ok())
        .ok_or(UNPROTECTED)?;
    if effective != 0 {
        return Err(UNPROTECTED);
    }
    Ok(uid)
}

fn private_file(path: &Path, uid: u32, missing: &'static str) -> CatalogResult<Metadata> {
    let stat = fs::symlink_metadata(path).map_err(|error| {
        if error.kind() == ErrorKind::NotFound {
            missing
        } else {
            UNAVAILABLE
        }
    })?;
    if !stat.is_file() || stat.uid() != uid || stat.mode() & 0o077 != 0 || stat.nlink() != 1 {
        return Err(UNPROTECTED);
    }
    Ok(stat)
}

fn protected_ancestors(parent: &Path, uid: u32) -> CatalogResult<()> {
    // A writable non-sticky ancestor could replace a private child directory.
    // Root/caller-owned sticky directories such as /tmp protect owned entries.
    for path in parent.ancestors() {
        let meta = fs::symlink_metadata(path).map_err(|_| UNAVAILABLE)?;
        if !meta.is_dir()
            || (meta.uid() != 0 && meta.uid() != uid)
            || (meta.mode() & 0o022 != 0 && meta.mode() & 0o1000 == 0)
        {
            return Err(UNPROTECTED);
        }
    }
    Ok(())
}

fn archive(path: &Path, uid: u32) -> CatalogResult<Archive> {
    if !path.is_absolute() {
        return Err(UNPROTECTED);
    }
    let parent = path.parent().ok_or(UNPROTECTED)?;
    protected_ancestors(parent, uid)?;
    let directory = fs::symlink_metadata(parent).map_err(|_| UNAVAILABLE)?;
    if !directory.is_dir()
        || directory.uid() != uid
        || directory.mode() & 0o022 != 0
        || parent.canonicalize().map_err(|_| UNAVAILABLE)? != parent
    {
        return Err(UNPROTECTED);
    }
    let db = private_file(path, uid, UNAVAILABLE)?;
    let wal = private_file(&companion(path, "-wal"), uid, NO_SIDECARS)?;
    let shm = private_file(&companion(path, "-shm"), uid, NO_SIDECARS)?;
    if wal.len() < 32 || shm.len() == 0 {
        return Err(NO_SIDECARS);
    }
    match fs::symlink_metadata(companion(path, "-journal")) {
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Ok(_) => return Err(UNPROTECTED),
        Err(_) => return Err(UNAVAILABLE),
    }
    Ok(Archive {
        directory: (&directory).into(),
        db: (&db).into(),
        wal: (&wal).into(),
        shm: (&shm).into(),
    })
}

fn require_wal_header(path: &Path, expected: Identity) -> CatalogResult<()> {
    // The read handle is checked before reading even its header. SQLite's
    // later separate open uses SQLITE_OPEN_NOFOLLOW and is rechecked again.
    let mut file = File::from(
        open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| UNAVAILABLE)?,
    );
    if Identity::from(&file.metadata().map_err(|_| UNAVAILABLE)?) != expected {
        return Err(CHANGED);
    }
    let mut header = [0; 100];
    file.read_exact(&mut header)
        .map_err(|_| "not_memory_archive")?;
    if &header[..16] != b"SQLite format 3\0" {
        return Err("not_memory_archive");
    }
    if header[18..20] != [2, 2] {
        return Err("wal_owner_required");
    }
    Ok(())
}

fn same_archive(path: &Path, uid: u32, expected: &Archive) -> CatalogResult<()> {
    match archive(path, uid) {
        Ok(current) if &current == expected => Ok(()),
        _ => Err(CHANGED),
    }
}

fn sql_failure(error: rusqlite::Error) -> &'static str {
    match error.sqlite_error_code() {
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => "archive_busy",
        Some(ErrorCode::OperationInterrupted) => "live_show_timeout",
        _ => UNAVAILABLE,
    }
}

pub fn inspect<T>(
    path: &Path,
    id: &str,
    require_protected_files: bool,
    project: impl FnOnce(&Transaction<'_>, &str) -> CatalogResult<T>,
) -> CatalogResult<T> {
    let deadline = Instant::now() + READ_BUDGET;
    let uid = unprivileged_uid()?;
    let expected = archive(path, uid)?;
    // A standalone front end has no trusted caller to hold its ordinary
    // archive lease. Compile/probe only the no-write-permissions case.
    if require_protected_files
        && [expected.directory, expected.db, expected.wal, expected.shm]
            .iter()
            .any(|file| file.mode & 0o222 != 0)
    {
        return Err("live_show_owner_lease_required");
    }
    require_wal_header(path, expected.db)?;

    // No CREATE, URI or immutable flags. SQLite retains normal WAL locking.
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let mut connection = Connection::open_with_flags(path, flags).map_err(sql_failure)?;
    same_archive(path, uid, &expected)?;
    connection
        .busy_timeout(BUSY_WAIT)
        .map_err(|_| UNAVAILABLE)?;
    connection.progress_handler(1000, Some(move || Instant::now() >= deadline));
    let result = (|| {
        connection
            .execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")
            .map_err(sql_failure)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(sql_failure)?;
        // A real table read pins a WAL snapshot; BEGIN alone does not.
        transaction
            .query_row("SELECT 1 FROM main.sqlite_schema LIMIT 1", [], |_| Ok(()))
            .map_err(sql_failure)?;
        let output = project(&transaction, id)?;
        same_archive(path, uid, &expected)?;
        transaction.rollback().map_err(|_| UNAVAILABLE)?;
        Ok(output)
    })();
    same_archive(path, uid, &expected)?;
    if Instant::now() >= deadline {
        return Err("live_show_timeout");
    }
    result
}
