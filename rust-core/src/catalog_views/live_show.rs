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

fn archive(path: &Path, uid: u32, allow_empty_wal: bool) -> CatalogResult<Archive> {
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
    if (wal.len() < 32 && !(allow_empty_wal && wal.len() == 0)) || shm.len() == 0 {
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

fn same_archive(
    path: &Path,
    uid: u32,
    expected: &Archive,
    allow_empty_wal: bool,
) -> CatalogResult<()> {
    match archive(path, uid, allow_empty_wal) {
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

#[allow(dead_code)] // The CLI uses this one-shot entry point.
pub fn inspect<T>(
    path: &Path,
    id: &str,
    require_protected_files: bool,
    project: impl FnOnce(&Transaction<'_>, &str) -> CatalogResult<T>,
) -> CatalogResult<T> {
    let deadline = Instant::now() + READ_BUDGET;
    let uid = unprivileged_uid()?;
    let expected = archive(path, uid, false)?;
    if require_protected_files {
        require_readonly(&expected)?;
    }
    inspect_expected(path, uid, &expected, deadline, false, |tx| project(tx, id))
}

/// A trusted synchronous compatibility parent keeps an ordinary SQLite
/// connection open while this worker runs. It is safe to read an empty WAL
/// under that lease; the committed data can be on the main database pages.
/// This function checks scope and identities, but cannot establish the lease.
#[allow(dead_code)] // Only linked into selected binary targets.
pub fn inspect_leased<T>(
    path: &Path,
    project: impl FnOnce(&Transaction<'_>) -> CatalogResult<T>,
) -> CatalogResult<T> {
    let deadline = Instant::now() + READ_BUDGET;
    let uid = unprivileged_uid()?;
    let expected = archive(path, uid, true)?;
    inspect_expected(path, uid, &expected, deadline, true, project)
}

/// Additionally require the archive identity observed by the trusted parent
/// holding the SQLite lease for this request. Never retain it across calls.
#[allow(dead_code)] // Only linked into the MCP worker.
pub fn inspect_leased_identity<T>(
    path: &Path,
    identity: (u64, u64),
    project: impl FnOnce(&Transaction<'_>) -> CatalogResult<T>,
) -> CatalogResult<T> {
    let deadline = Instant::now() + READ_BUDGET;
    let uid = unprivileged_uid()?;
    let expected = archive(path, uid, true)?;
    if (expected.db.device, expected.db.inode) != identity {
        return Err(CHANGED);
    }
    inspect_expected(path, uid, &expected, deadline, true, project)
}

fn require_readonly(expected: &Archive) -> CatalogResult<()> {
    // A standalone front end has no trusted caller to hold its ordinary
    // archive lease. Only admit the no-write-permissions case.
    if [expected.directory, expected.db, expected.wal, expected.shm]
        .iter()
        .any(|file| file.mode & 0o222 != 0)
    {
        return Err("live_show_owner_lease_required");
    }
    Ok(())
}

/// Session-bound identity for an unprivileged, explicitly protected WAL read.
/// This is not a lease, and does not defend against a hostile archive owner.
#[allow(dead_code)] // Only the standalone MCP binary holds a session.
pub struct ProtectedArchive {
    path: PathBuf,
    uid: u32,
    expected: Archive,
}

#[allow(dead_code)]
impl ProtectedArchive {
    pub fn new(path: PathBuf) -> CatalogResult<Self> {
        let uid = unprivileged_uid()?;
        let expected = archive(&path, uid, false)?;
        require_readonly(&expected)?;
        Ok(Self {
            path,
            uid,
            expected,
        })
    }

    pub fn inspect<T>(
        &self,
        project: impl FnOnce(&Transaction<'_>) -> CatalogResult<T>,
    ) -> CatalogResult<T> {
        inspect_expected(
            &self.path,
            self.uid,
            &self.expected,
            Instant::now() + READ_BUDGET,
            false,
            project,
        )
    }
}

/// Ordinary CLI mode: SQLite itself holds the read lease on an app-owned WAL
/// archive. On a cold archive, a query-only SQLite connection owns the empty
/// companion lifecycle so SQLite can remove files on final close. The
/// projection always uses an independently read-only connection and never
/// requests application writes, migrations or journal changes.
/// `None` is preflight only. After the live view is selected, a failure must
/// not reopen a differently identified archive via a compatibility process.
#[allow(dead_code)]
pub fn inspect_cli_owner<T>(
    path: &Path,
    reject_intervening_commits: bool,
    project: impl FnOnce(&Transaction<'_>) -> CatalogResult<T>,
) -> Option<CatalogResult<T>> {
    inspect_cli_owner_inner(path, None, reject_intervening_commits, project)
}

/// Hold a caller's observed inode through ordinary read admission, while
/// returning preflight failures for paths not owned by the native reader.
#[allow(dead_code)]
pub fn inspect_cli_owner_at<T>(
    path: &Path,
    identity: (u64, u64),
    project: impl FnOnce(&Transaction<'_>) -> CatalogResult<T>,
) -> Option<CatalogResult<T>> {
    inspect_cli_owner_inner(path, Some(identity), true, project)
}

/// Session reader variant: apply the normal cold/active owner guards, but
/// refuse a different archive inode before opening even the query-only owner.
/// A caller that has already selected its session must never treat a failure
/// here as permission to select a different implementation.
#[allow(dead_code)]
pub fn inspect_cli_owner_identity<T>(
    path: &Path,
    identity: (u64, u64),
    project: impl FnOnce(&Transaction<'_>) -> CatalogResult<T>,
) -> CatalogResult<T> {
    inspect_cli_owner_inner(path, Some(identity), true, project).unwrap_or(Err(UNAVAILABLE))
}

fn inspect_cli_owner_inner<T>(
    path: &Path,
    identity: Option<(u64, u64)>,
    reject_intervening_commits: bool,
    project: impl FnOnce(&Transaction<'_>) -> CatalogResult<T>,
) -> Option<CatalogResult<T>> {
    let uid = unprivileged_uid().ok()?;
    let parent = path.parent()?;
    protected_ancestors(parent, uid).ok()?;
    let dir = parent.symlink_metadata().ok()?;
    if !parent.is_absolute()
        || parent.canonicalize().ok().as_deref() != Some(parent)
        || !dir.is_dir()
        || dir.uid() != uid
        || dir.mode() & 0o022 != 0
        || dir.mode() & 0o200 == 0
    {
        return None;
    }
    let owned = private_file(path, uid, UNAVAILABLE).ok()?;
    if owned.mode() & 0o600 != 0o600 {
        return None;
    }
    let db = Identity::from(&owned);
    if identity.is_some_and(|expected| expected != (db.device, db.inode)) {
        return Some(Err(CHANGED));
    }
    let directory = Identity::from(&dir);
    require_wal_header(path, db).ok()?;
    let companion_identity = |tail| {
        let file = companion(path, tail);
        match private_file(&file, uid, NO_SIDECARS) {
            Ok(entry) => Some(Some(Identity::from(&entry))),
            Err(NO_SIDECARS) => Some(None),
            Err(_) => None,
        }
    };
    let before = (companion_identity("-wal")?, companion_identity("-shm")?);
    if before.0.is_some() != before.1.is_some()
        || !matches!(
            companion(path, "-journal").symlink_metadata(),
            Err(error) if error.kind() == ErrorKind::NotFound
        )
    {
        return None;
    }
    let result: CatalogResult<T> = (|| {
        let _cold_owner = if before.0.is_none() {
            let owner = Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )
            .map_err(sql_failure)?;
            owner.busy_timeout(BUSY_WAIT).map_err(sql_failure)?;
            owner
                .execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")
                .map_err(sql_failure)?;
            if Identity::from(&private_file(path, uid, UNAVAILABLE)?) != db
                || Identity::from(&parent.symlink_metadata().map_err(|_| CHANGED)?) != directory
            {
                return Err(CHANGED);
            }
            owner
                .query_row("SELECT 1 FROM main.sqlite_schema LIMIT 1", [], |_| Ok(()))
                .map_err(sql_failure)?;
            Some(owner)
        } else {
            None
        };
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        let mut connection = Connection::open_with_flags(path, flags).map_err(sql_failure)?;
        let deadline = Instant::now() + READ_BUDGET;
        connection.busy_timeout(BUSY_WAIT).map_err(sql_failure)?;
        connection.progress_handler(1000, Some(move || Instant::now() >= deadline));
        connection
            .execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")
            .map_err(sql_failure)?;
        let version = if reject_intervening_commits {
            Some(
                connection
                    .pragma_query_value(None, "data_version", |row| row.get::<_, i64>(0))
                    .map_err(sql_failure)?,
            )
        } else {
            None
        };
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(sql_failure)?;
        tx.query_row("SELECT 1 FROM main.sqlite_schema LIMIT 1", [], |_| Ok(()))
            .map_err(sql_failure)?;
        let actual = archive(path, uid, true)?;
        if actual.db != db
            || actual.directory != directory
            || before.0.is_some_and(|receipt| receipt != actual.wal)
            || before.1.is_some_and(|receipt| receipt != actual.shm)
        {
            return Err(CHANGED);
        }
        memory_rust_catalog::valid_archive(&tx)?;
        let output = project(&tx)?;
        same_archive(path, uid, &actual, true)?;
        tx.rollback().map_err(|_| UNAVAILABLE)?;
        same_archive(path, uid, &actual, true)?;
        if let Some(version) = version {
            let observed = connection
                .pragma_query_value(None, "data_version", |row| row.get::<_, i64>(0))
                .map_err(sql_failure)?;
            if version != observed {
                return Err(CHANGED);
            }
        }
        if Instant::now() >= deadline {
            return Err("live_show_timeout");
        }
        Ok(output)
    })();
    match result {
        // The compatibility owner may initialize an older schema. Do not
        // select it after an identity error, lock loss, or projection failure.
        Err("unsupported_schema" | "not_memory_archive") => None,
        other => Some(other),
    }
}

/// Disabling publication is a local setting update, not a sync or a provider
/// action. The installed CLI uses this narrow WAL writer only for auto off.
#[allow(dead_code)]
pub fn disable_cli_auto<T>(
    path: &Path,
    project: impl FnOnce(&Transaction<'_>) -> CatalogResult<T>,
) -> Option<CatalogResult<T>> {
    disable_cli_auto_checked(path, |_, _| Ok(()), project)
}

/// The caller's narrower admission is evaluated under the writer reservation
/// before the new value could replace evidence of a concurrent enable.
pub fn disable_cli_auto_checked<T>(
    path: &Path,
    admit: impl FnOnce(&Transaction<'_>, (u64, u64)) -> CatalogResult<()>,
    project: impl FnOnce(&Transaction<'_>) -> CatalogResult<T>,
) -> Option<CatalogResult<T>> {
    change_cli_auto(path, false, admit, project)
}

/// Enabling automatic mode is local only when the post-change clock proves
/// no worker needs waking. A pending or future deadline keeps the complete
/// existing wake path; it never follows a native setting commit.
#[allow(dead_code)]
pub fn enable_cli_auto_idle<T>(
    path: &Path,
    project: impl FnOnce(&Transaction<'_>) -> CatalogResult<T>,
) -> Option<CatalogResult<T>> {
    enable_cli_auto_idle_checked(path, |_, _| Ok(()), project)
}

pub fn enable_cli_auto_idle_checked<T>(
    path: &Path,
    admit: impl FnOnce(&Transaction<'_>, (u64, u64)) -> CatalogResult<()>,
    project: impl FnOnce(&Transaction<'_>) -> CatalogResult<T>,
) -> Option<CatalogResult<T>> {
    change_cli_auto(path, true, admit, project)
}

fn change_cli_auto<T>(
    path: &Path,
    enable: bool,
    admit: impl FnOnce(&Transaction<'_>, (u64, u64)) -> CatalogResult<()>,
    project: impl FnOnce(&Transaction<'_>) -> CatalogResult<T>,
) -> Option<CatalogResult<T>> {
    let uid = unprivileged_uid().ok()?;
    let directory = path.parent()?;
    protected_ancestors(directory, uid).ok()?;
    let parent = directory.symlink_metadata().ok()?;
    let owned = private_file(path, uid, UNAVAILABLE).ok()?;
    if !directory.is_absolute()
        || directory.canonicalize().ok().as_deref() != Some(directory)
        || !parent.is_dir()
        || parent.uid() != uid
        || parent.mode() & 0o222 != 0o200
        || owned.mode() & 0o600 != 0o600
    {
        return None;
    }
    let owner = Identity::from(&owned);
    let parent_id = Identity::from(&parent);
    require_wal_header(path, owner).ok()?;
    let sides = ["-wal", "-shm"].map(|suffix| {
        match private_file(&companion(path, suffix), uid, NO_SIDECARS) {
            Ok(data) => Some(Some(Identity::from(&data))),
            Err(NO_SIDECARS) => Some(None),
            Err(_) => None,
        }
    });
    let [Some(wal), Some(shm)] = sides else {
        return None;
    };
    if wal.is_some() != shm.is_some()
        || !matches!(
            companion(path, "-journal").symlink_metadata(),
            Err(error) if error.kind() == ErrorKind::NotFound
        )
    {
        return None;
    }
    let mut db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .ok()?;
    db.busy_timeout(BUSY_WAIT).ok()?;
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA foreign_keys=ON;")
        .ok()?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .ok()?;
    let observed = match archive(path, uid, true) {
        Ok(value)
            if value.db == owner
                && value.directory == parent_id
                && wal.is_none_or(|before| before == value.wal)
                && shm.is_none_or(|before| before == value.shm) =>
        {
            value
        }
        _ => return Some(Err(CHANGED)),
    };
    memory_rust_catalog::valid_archive(&tx).ok()?;
    if tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type IN ('view','trigger')
             OR (type='table' AND sql LIKE 'CREATE VIRTUAL TABLE%'))",
            [],
            |r| r.get::<_, bool>(0),
        )
        .ok()?
    {
        return None;
    }
    let prepare = (|| -> CatalogResult<bool> {
        admit(&tx, (observed.db.device, observed.db.inode))?;
        // Check before the UPDATE, while the same IMMEDIATE reservation
        // pins the inputs a committed enable would see. A due path can
        // hand off without dirtying SQLite pages or committing a setting.
        if enable
            && memory_rust_catalog::archive_clock::deadline_when_enabled(
                &tx,
                memory_rust_catalog::outbound_receipts::RAW_POLICY,
            ) != Some(None)
        {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO main.settings(key,value) VALUES('tui_auto_sync',?1)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value
             WHERE settings.value IS NOT excluded.value",
            [if enable { "true" } else { "false" }],
        )
        .map_err(sql_failure)?;
        Ok(true)
    })();
    match prepare {
        Ok(true) => {}
        Ok(false) => {
            if tx.rollback().is_err() || same_archive(path, uid, &observed, true).is_err() {
                return Some(Err("auto_enable_unconfirmed"));
            }
            return None;
        }
        Err(error) => return Some(Err(error)),
    }
    Some((|| {
        let output = project(&tx)?;
        same_archive(path, uid, &observed, true)?;
        tx.commit().map_err(|_| {
            if enable {
                "auto_enable_unconfirmed"
            } else {
                "auto_disable_unconfirmed"
            }
        })?;
        same_archive(path, uid, &observed, true)?;
        Ok(output)
    })())
}

fn inspect_expected<T>(
    path: &Path,
    uid: u32,
    expected: &Archive,
    deadline: Instant,
    allow_empty_wal: bool,
    project: impl FnOnce(&Transaction<'_>) -> CatalogResult<T>,
) -> CatalogResult<T> {
    same_archive(path, uid, expected, allow_empty_wal)?;
    require_wal_header(path, expected.db)?;

    // No CREATE, URI or immutable flags. SQLite retains normal WAL locking.
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let mut connection = Connection::open_with_flags(path, flags).map_err(sql_failure)?;
    same_archive(path, uid, expected, allow_empty_wal)?;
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
        let output = project(&transaction)?;
        same_archive(path, uid, expected, allow_empty_wal)?;
        transaction.rollback().map_err(|_| UNAVAILABLE)?;
        Ok(output)
    })();
    same_archive(path, uid, expected, allow_empty_wal)?;
    if Instant::now() >= deadline {
        return Err("live_show_timeout");
    }
    result
}
