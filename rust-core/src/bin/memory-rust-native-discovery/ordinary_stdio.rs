//! Ordinary profile browser host: read identity in Rust, preserving the existing writer.
use super::{ARCHIVE_CHANGED, isolated_stdio, success};
use memory_rust_catalog::{
    browser_capture_normalize::{
        normalize_direct_chatgpt_capture, normalize_direct_claude_capture,
        normalize_direct_dot_capture, normalize_direct_gemini_capture, normalize_isolated_capture,
    },
    import_writer::{
        DetachedImportError, OrdinaryBrowserError, apply_ordinary_local_browser_packet,
        apply_ordinary_local_gemini_packet,
    },
    native_discovery_envelope::MAX_DISCOVERY_BODY,
};
use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use rustix::{
    fs::{FlockOperation, MemfdFlags, Mode, OFlags, flock, memfd_create, open},
    io::Errno,
    process::geteuid,
};
use serde::Deserialize;
use serde_json::Value;
use std::{
    cell::Cell,
    ffi::OsString,
    fs::{File, Metadata},
    io::{self, Read, Seek, Write},
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

const UNAVAILABLE: &str = "archive_unavailable";
const INVALID: &str = "invalid_payload";
const UNAUTHORIZED: &str = "unauthorized";

type Identity = (u64, u64, u32, u32);

fn identity(stat: &Metadata) -> Identity {
    (stat.dev(), stat.ino(), stat.mode(), stat.uid())
}

fn companion(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn sidecar(path: &Path, suffix: &str, uid: u32) -> io::Result<Option<Identity>> {
    match companion(path, suffix).symlink_metadata() {
        Ok(stat)
            if stat.is_file()
                && stat.uid() == uid
                && stat.mode() & 0o077 == 0
                && stat.nlink() == 1 =>
        {
            Ok(Some(identity(&stat)))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
        Ok(_) => Err(io::ErrorKind::PermissionDenied.into()),
    }
}

type ColdJournal = (Identity, u64, u64, i64, i64, i64, i64);
type ReadQualification = ([Option<Identity>; 4], Option<ColdJournal>);

fn journal_stamp(stat: &Metadata) -> ColdJournal {
    (
        identity(stat),
        stat.len(),
        stat.nlink(),
        stat.mtime(),
        stat.mtime_nsec(),
        stat.ctime(),
        stat.ctime_nsec(),
    )
}

/// A committed PERSIST transaction invalidates its journal by zeroing the
/// 28-byte rollback header. An active journal can have zero magic bytes,
/// but its other header fields are populated. Inspect the entire header,
/// not just the magic, and pin the observed file across the SQLite read.
fn cold_journal(path: &Path, stat: &Metadata) -> Result<Option<ColdJournal>, &'static str> {
    let stamp = journal_stamp(stat);
    if stat.len() == 0 {
        return Ok(Some(stamp));
    }
    if stat.len() < 512 {
        return Ok(None);
    }
    let mut file = File::from(
        open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| ARCHIVE_CHANGED)?,
    );
    if journal_stamp(&file.metadata().map_err(|_| ARCHIVE_CHANGED)?) != stamp {
        return Err(ARCHIVE_CHANGED);
    }
    let mut header = [0; 28];
    file.read_exact(&mut header).map_err(|_| ARCHIVE_CHANGED)?;
    if journal_stamp(&file.metadata().map_err(|_| ARCHIVE_CHANGED)?) != stamp {
        return Err(ARCHIVE_CHANGED);
    }
    Ok((header == [0; 28]).then_some(stamp))
}

/// None denotes a legacy layout, never a selected Rust read failure.
fn qualify(path: &Path) -> Result<Option<[Option<Identity>; 4]>, &'static str> {
    Ok(qualify_read(path, false)?.map(|(files, _)| files))
}

fn qualify_read(
    path: &Path,
    allow_cold_journal: bool,
) -> Result<Option<ReadQualification>, &'static str> {
    let uid = geteuid().as_raw();
    if uid == 0 || !path.is_absolute() {
        return Ok(None);
    }
    let db = path.symlink_metadata().map_err(|_| ARCHIVE_CHANGED)?;
    if !db.is_file() {
        return Err(ARCHIVE_CHANGED);
    }
    if db.uid() != uid || db.nlink() != 1 {
        return Err(ARCHIVE_CHANGED);
    }
    if db.mode() & 0o077 != 0 {
        return Ok(None);
    }
    let dir = path.parent().ok_or(ARCHIVE_CHANGED)?;
    for ancestor in dir.ancestors() {
        let stat = ancestor.symlink_metadata().map_err(|_| ARCHIVE_CHANGED)?;
        if !stat.is_dir() {
            return Err(ARCHIVE_CHANGED);
        }
        if (stat.uid() != uid && stat.uid() != 0)
            || (stat.mode() & 0o022 != 0 && stat.mode() & 0o1000 == 0)
            || (ancestor == dir && (stat.uid() != uid || stat.mode() & 0o022 != 0))
        {
            return Ok(None);
        }
    }
    let directory = dir.symlink_metadata().map_err(|_| ARCHIVE_CHANGED)?;
    let journal_path = companion(path, "-journal");
    let journal = match journal_path.symlink_metadata() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Ok(stat) if stat.is_file() && stat.uid() == uid && stat.nlink() == 1 => {
            // TRUNCATE and PERSIST can leave inactive journals. Only the
            // read-only rollback scope may consider these; writable and
            // fresh registration admission stay exactly as before.
            if !allow_cold_journal || stat.mode() & 0o077 != 0 {
                return Ok(None);
            }
            let Some(stamp) = cold_journal(&journal_path, &stat)? else {
                return Ok(None);
            };
            Some(stamp)
        }
        _ => return Err(ARCHIVE_CHANGED),
    };

    let (Ok(wal), Ok(shm)) = (sidecar(path, "-wal", uid), sidecar(path, "-shm", uid)) else {
        return Err(ARCHIVE_CHANGED);
    };
    Ok(Some((
        [Some(identity(&db)), Some(identity(&directory)), wal, shm],
        journal,
    )))
}

#[derive(Clone, Copy)]
enum IdentityScope {
    WalOnly,
    RegistrationWal,
    IncludingCleanRollback,
}

#[derive(Clone, Copy)]
enum JournalRead {
    Wal,
    CleanRollback,
}

enum IdentityRead {
    Assigned(String),
    Unassigned,
}

fn current_identity(
    path: &Path,
    expected: Option<&str>,
    scope: IdentityScope,
) -> Result<Option<IdentityRead>, &'static str> {
    let allow_cold_journal = matches!(scope, IdentityScope::IncludingCleanRollback);
    let Some((before, journal)) = qualify_read(path, allow_cold_journal)? else {
        return Ok(None);
    };
    let mut file = File::from(
        open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| ARCHIVE_CHANGED)?,
    );
    if identity(&file.metadata().map_err(|_| ARCHIVE_CHANGED)?)
        != before[0].ok_or(ARCHIVE_CHANGED)?
    {
        return Err(ARCHIVE_CHANGED);
    }
    let mut header = [0; 20];
    if file.read_exact(&mut header).is_err() || &header[..16] != b"SQLite format 3\0" {
        return Ok(None);
    }
    let mode = match &header[18..] {
        [2, 2] if journal.is_none() => JournalRead::Wal,
        [1, 1]
            if matches!(scope, IdentityScope::IncludingCleanRollback)
                && before[2].is_none()
                && before[3].is_none() =>
        {
            JournalRead::CleanRollback
        }
        _ => return Ok(None),
    };
    // SQLite may manage ordinary WAL/SHM bookkeeping in WAL mode. A clean
    // rollback-journal snapshot cannot create or repair any companion.
    // Both paths are query-only, with no Store or archive migration.
    let mut conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| ARCHIVE_CHANGED)?;
    let deadline = Instant::now() + Duration::from_millis(500);
    conn.progress_handler(1000, Some(move || Instant::now() >= deadline));
    conn.busy_timeout(Duration::from_millis(250))
        .map_err(|_| UNAVAILABLE)?;
    conn.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF")
        .map_err(|_| UNAVAILABLE)?;
    let tx = conn.transaction().map_err(|_| UNAVAILABLE)?;
    tx.query_row("SELECT 1 FROM main.sqlite_schema LIMIT 1", [], |row| {
        row.get::<_, i64>(0)
    })
    .map_err(|_| ARCHIVE_CHANGED)?;
    let (after, after_journal) = qualify_read(path, allow_cold_journal)?.ok_or(ARCHIVE_CHANGED)?;
    let companions_match = match mode {
        JournalRead::Wal => after[2].is_some() && after[3].is_some(),
        JournalRead::CleanRollback => {
            let selected_mode: String = tx
                .pragma_query_value(None, "journal_mode", |r| r.get(0))
                .map_err(|_| ARCHIVE_CHANGED)?;
            selected_mode == "delete" && after[2].is_none() && after[3].is_none()
        }
    };
    if !companions_match
        || journal != after_journal
        || before
            .iter()
            .zip(&after)
            .any(|(old, new)| old.is_some() && old != new)
    {
        return Err(ARCHIVE_CHANGED);
    }
    // No raw DATABASE file open/close after beginning the SQLite transaction:
    // on POSIX that could drop this process's fcntl locks on the database.
    // Qualification may inspect the separately owned rollback journal.
    if matches!(scope, IdentityScope::RegistrationWal)
        && memory_rust_catalog::valid_archive(&tx).is_err()
    {
        return Ok(None);
    }
    let found = super::archive_identity(&tx);
    if qualify_read(path, allow_cold_journal)?.as_ref() != Some(&(after, journal)) {
        return Err(ARCHIVE_CHANGED);
    }
    match found {
        Ok(Some(actual))
            if actual.len() == 32
                && actual
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                && expected.is_none_or(|expected| expected == actual) =>
        {
            Ok(Some(IdentityRead::Assigned(actual)))
        }
        Ok(None) if expected.is_none() => Ok(Some(IdentityRead::Unassigned)),
        Ok(_) | Err(ARCHIVE_CHANGED) => Err(ARCHIVE_CHANGED),
        Err(_) => Err(UNAVAILABLE),
    }
}

/// Registration pins only the main database and its parent. Ordinary SQLite
/// WAL bookkeeping can differ between two readonly probes.
pub(super) fn registration_identity(
    path: &Path,
    archive: &str,
) -> Result<Option<[(u64, u64, u32, u32); 2]>, &'static str> {
    let Some(before) = qualify(path)? else {
        return Ok(None);
    };
    if current_identity(path, Some(archive), IdentityScope::RegistrationWal)?.is_none() {
        return Ok(None);
    }
    let after = qualify(path)?.ok_or(ARCHIVE_CHANGED)?;
    if before[..2] != after[..2] {
        return Err(ARCHIVE_CHANGED);
    }
    Ok(Some([
        after[0].ok_or(ARCHIVE_CHANGED)?,
        after[1].ok_or(ARCHIVE_CHANGED)?,
    ]))
}

/// Discover a previously initialized archive's identity without the Python Store.
pub(super) fn fresh_registration_identity(
    path: &Path,
) -> Result<Option<(Option<String>, [Identity; 2])>, &'static str> {
    let Some(before) = qualify(path)? else {
        return Ok(None);
    };
    let Some(archive) = current_identity(path, None, IdentityScope::RegistrationWal)? else {
        return Ok(None);
    };
    let after = qualify(path)?.ok_or(ARCHIVE_CHANGED)?;
    if before[..2] != after[..2] {
        return Err(ARCHIVE_CHANGED);
    }
    Ok(Some((
        match archive {
            IdentityRead::Assigned(id) => Some(id),
            IdentityRead::Unassigned => None,
        },
        [
            after[0].ok_or(ARCHIVE_CHANGED)?,
            after[1].ok_or(ARCHIVE_CHANGED)?,
        ],
    )))
}

pub(super) struct RegistrationLease {
    lock: File,
    path: PathBuf,
    lock_path: PathBuf,
    lock_identity: Identity,
    archive_stamp: [Identity; 2],
}

impl RegistrationLease {
    pub(super) fn check(&self) -> Result<(), &'static str> {
        let actual = self
            .lock_path
            .symlink_metadata()
            .map_err(|_| ARCHIVE_CHANGED)?;
        let held = self.lock.metadata().map_err(|_| ARCHIVE_CHANGED)?;
        let archive = qualify(&self.path)?.ok_or(ARCHIVE_CHANGED)?;
        if actual.nlink() == 1
            && held.nlink() == 1
            && identity(&actual) == self.lock_identity
            && identity(&held) == self.lock_identity
            && archive[..2] == self.archive_stamp.map(Some)
        {
            Ok(())
        } else {
            Err(ARCHIVE_CHANGED)
        }
    }
}

/// Bootstrap only the UUID row of a current, same-owner WAL archive. Keep the
/// application's cooperative writer lock held through browser manifest commit.
pub(super) fn provision_registration_identity(
    path: &Path,
    archive_stamp: [Identity; 2],
    proposed: &str,
    setup_fence: impl Fn(&str) -> Result<(), &'static str>,
) -> Result<(String, RegistrationLease), &'static str> {
    let lock_path = companion(path, ".sync.lock");
    let lock = File::from(
        open(
            &lock_path,
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|_| UNAVAILABLE)?,
    );
    let metadata = lock.metadata().map_err(|_| UNAVAILABLE)?;
    if !metadata.is_file()
        || metadata.uid() != geteuid().as_raw()
        || metadata.nlink() != 1
        || metadata.mode() & 0o7777 != 0o600
    {
        return Err(UNAVAILABLE);
    }
    flock(&lock, FlockOperation::NonBlockingLockExclusive).map_err(|_| UNAVAILABLE)?;
    let lease = RegistrationLease {
        lock,
        path: path.to_owned(),
        lock_path,
        lock_identity: identity(&metadata),
        archive_stamp,
    };
    lease.check()?;
    let mut conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| UNAVAILABLE)?;
    let deadline = Instant::now() + Duration::from_millis(500);
    conn.progress_handler(1000, Some(move || Instant::now() >= deadline));
    conn.busy_timeout(Duration::from_millis(250))
        .map_err(|_| UNAVAILABLE)?;
    conn.execute_batch(
        "PRAGMA trusted_schema=OFF; PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL",
    )
    .map_err(|_| UNAVAILABLE)?;
    let wal: String = conn
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .map_err(|_| UNAVAILABLE)?;
    if wal != "wal" {
        return Err(ARCHIVE_CHANGED);
    }
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| UNAVAILABLE)?;
    if memory_rust_catalog::valid_archive(&tx).is_err() {
        return Err(ARCHIVE_CHANGED);
    }
    lease.check()?;
    if let Some(existing) = super::archive_identity(&tx)? {
        if existing.len() != 32
            || !existing
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(ARCHIVE_CHANGED);
        }
        // SQLite's reserved writer lock also orders older Python callers:
        // observe and retain the ID if they won before our transaction.
        setup_fence(&existing)?;
        tx.rollback().map_err(|_| UNAVAILABLE)?;
        return Ok((existing, lease));
    }
    setup_fence(proposed)?;
    let exact_settings: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='table' AND name='settings' AND sql='CREATE TABLE settings (key TEXT PRIMARY KEY,value TEXT NOT NULL)')
         AND NOT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='trigger' AND tbl_name='settings' COLLATE NOCASE)",
        [],
        |row| row.get(0)
    ).map_err(|_| UNAVAILABLE)?;
    if !exact_settings {
        return Err(ARCHIVE_CHANGED);
    }
    let json = serde_json::to_string(proposed).map_err(|_| UNAVAILABLE)?;
    tx.execute(
        "INSERT INTO main.settings(key,value) VALUES('archive_instance_id', ?1)",
        [json],
    )
    .map_err(|_| UNAVAILABLE)?;
    if super::archive_identity(&tx)?.as_deref() != Some(proposed) {
        return Err(ARCHIVE_CHANGED);
    }
    lease.check()?;
    setup_fence(proposed)?;
    tx.commit()
        .map_err(|_| super::ordinary_install::COMMITTED_UNCONFIRMED)?;
    lease
        .check()
        .map_err(|_| super::ordinary_install::COMMITTED_UNCONFIRMED)?;
    Ok((proposed.to_owned(), lease))
}

/// Offline ordinary repair takes the UUID from the owned stored descriptor.
/// Return only disposition, not a database's identity or private details.
pub(super) fn repair_check(args: &[OsString]) -> &'static str {
    let [path, expected, pinned_sha] = args else {
        return "identity_changed";
    };
    let Some(expected) = expected.to_str() else {
        return "identity_changed";
    };
    let Some(pinned_sha) = pinned_sha.to_str() else {
        return "identity_changed";
    };
    let hex = |value: &str, width| {
        value.len() == width
            && value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    };
    if !hex(expected, 32)
        || !hex(pinned_sha, 64)
        || isolated_stdio::verify_executable_hash(pinned_sha).is_err()
    {
        return "identity_changed";
    }
    match current_identity(
        Path::new(path),
        Some(expected),
        IdentityScope::IncludingCleanRollback,
    ) {
        Ok(Some(_)) => "identity_ok",
        Ok(None) => "legacy_layout",
        Err(_) => "identity_changed",
    }
}

// No account or conversation authority is inferred from a zero-record batch.
// The result still goes through the ordinary writer's unchanged archive fence.
fn canonical_empty_capture(body: &[u8], archive: &str) -> bool {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct EmptyCapture<'a> {
        adapter: &'a str,
        source: &'a str,
        archive_instance_id: &'a str,
        #[serde(rename = "account")]
        _account: Option<String>,
        conversations: Vec<serde::de::IgnoredAny>,
    }

    serde_json::from_slice::<EmptyCapture<'_>>(body).is_ok_and(|packet| {
        packet.archive_instance_id == archive
            && matches!(packet.adapter, "chatgpt-web" | "claude-web")
            && packet.source == packet.adapter
            && packet.conversations.is_empty()
    })
}

// None is explicitly not a write result: either preflight declined or the
// transaction engine has confirmed rollback of an unsupported local shape.
fn ordinary_capture(
    path: &Path,
    archive: &str,
    body: &[u8],
) -> Result<Option<String>, &'static str> {
    let records = normalize_direct_dot_capture(body)
        .or_else(|| normalize_direct_chatgpt_capture(body))
        .or_else(|| normalize_direct_claude_capture(body))
        .or_else(|| canonical_empty_capture(body, archive).then(Vec::new))
        .or_else(|| {
            // A zero-row batch cannot enter any provider-specific identity or
            // reconciliation path. Still use the existing guarded transaction.
            let packet: Value = serde_json::from_slice(body).ok()?;
            if packet.get("archive_instance_id").and_then(Value::as_str) != Some(archive) {
                return None;
            }
            normalize_isolated_capture(&packet).filter(Vec::is_empty)
        });
    let gemini = if records.is_none() {
        normalize_direct_gemini_capture(body)
    } else {
        None
    };
    if records.is_none() && gemini.is_none() {
        return Ok(None);
    };
    let Some(baseline) = qualify(path)? else {
        return Ok(None);
    };
    // Only the guarded Rust read selects a same-user app-owned WAL archive.
    if current_identity(path, Some(archive), IdentityScope::WalOnly)?.is_none() {
        return Ok(None);
    }
    let lock_path = companion(path, ".sync.lock");
    let lock = File::from(
        open(
            &lock_path,
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|_| UNAVAILABLE)?,
    );
    let lock_stat = lock.metadata().map_err(|_| UNAVAILABLE)?;
    if !lock_stat.is_file()
        || lock_stat.uid() != geteuid().as_raw()
        || lock_stat.nlink() != 1
        || lock_stat.mode() & 0o7777 != 0o600
    {
        return Err(UNAVAILABLE);
    }
    match flock(&lock, FlockOperation::NonBlockingLockExclusive) {
        // The preexisting capture route can still ingest while sync owns
        // its cooperative lease. Never use Rust writable ownership then.
        Err(Errno::WOULDBLOCK) => return Ok(None),
        Err(_) => return Err(UNAVAILABLE),
        Ok(()) => {}
    }
    let locked = identity(&lock_stat);
    let observed = Cell::new(baseline);
    let check_path = || {
        let changed = DetachedImportError::OwnerRequired;
        if lock_path
            .symlink_metadata()
            .ok()
            .is_none_or(|meta| identity(&meta) != locked)
        {
            return Err(changed);
        }
        let current = qualify(path).map_err(|_| changed)?.ok_or(changed)?;
        if observed
            .get()
            .iter()
            .zip(&current)
            .any(|(old, new)| old.is_some() && old != new)
        {
            return Err(changed);
        }
        observed.set(current);
        Ok(())
    };
    check_path().map_err(|_| ARCHIVE_CHANGED)?;
    let mut writable = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| UNAVAILABLE)?;
    writable
        .busy_timeout(Duration::from_millis(250))
        .map_err(|_| UNAVAILABLE)?;
    let deadline = Instant::now() + Duration::from_secs(8);
    writable.progress_handler(1000, Some(move || Instant::now() >= deadline));
    writable
        .execute_batch(
            "PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL;",
        )
        .map_err(|_| UNAVAILABLE)?;
    let result = match (records, gemini) {
        (Some(records), _) => {
            apply_ordinary_local_browser_packet(&mut writable, archive, &records, check_path)
        }
        (None, Some(capture)) => {
            apply_ordinary_local_gemini_packet(&mut writable, archive, &capture, check_path)
        }
        (None, None) => return Ok(None),
    };
    match result {
        Ok(Some(receipt)) => Ok(Some(format!(
            r#"{{"conversations":{},"created":{},"updated":{},"unchanged":{}}}"#,
            receipt.conversations, receipt.created, receipt.updated, receipt.unchanged
        ))),
        Ok(None) | Err(OrdinaryBrowserError::Busy) => Ok(None),
        Err(OrdinaryBrowserError::ArchiveChanged) => Err(ARCHIVE_CHANGED),
        Err(OrdinaryBrowserError::Unconfirmed) => Err(isolated_stdio::UNCONFIRMED),
        Err(_) => Err(UNAVAILABLE),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LegacyMode {
    Discover,
    Check,
    Capture(Option<usize>, Instant),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyReceipt {
    conversations: u32,
    created: u32,
    updated: u32,
    unchanged: u32,
    #[serde(default)]
    capture_conflicts: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyError<'a> {
    error: &'a str,
}

fn legacy_reply(frame: &[u8], mode: LegacyMode, archive: &str) -> Option<String> {
    let (size, payload) = frame.split_at_checked(4)?;
    if u32::from_ne_bytes(size.try_into().ok()?) as usize != payload.len() {
        return None;
    }
    let public = if let Ok(error) = serde_json::from_slice::<LegacyError<'_>>(payload) {
        matches!(
            error.error,
            ARCHIVE_CHANGED | UNAVAILABLE | INVALID | UNAUTHORIZED | "body_too_large"
        )
    } else if let LegacyMode::Capture(expected, _) = mode {
        serde_json::from_slice::<LegacyReceipt>(payload).is_ok_and(|receipt| {
            receipt.conversations <= 100
                && expected.is_none_or(|count| count == receipt.conversations as usize)
                && receipt.capture_conflicts <= receipt.conversations
                && receipt
                    .created
                    .checked_add(receipt.updated)
                    .and_then(|count| count.checked_add(receipt.unchanged))
                    == Some(receipt.conversations)
        })
    } else {
        payload == success(archive).as_bytes()
    };
    public
        .then(|| std::str::from_utf8(payload).ok().map(str::to_owned))
        .flatten()
}

fn legacy(
    python: &Path,
    mode: LegacyMode,
    path: &Path,
    archive: &str,
    allowed: &str,
    origin: &str,
    body: &[u8],
) -> Result<String, &'static str> {
    let fd =
        memfd_create("memory-browser-original", MemfdFlags::CLOEXEC).map_err(|_| UNAVAILABLE)?;
    let mut original = File::from(fd);
    original
        .write_all(&(body.len() as u32).to_ne_bytes())
        .map_err(|_| UNAVAILABLE)?;
    original.write_all(body).map_err(|_| UNAVAILABLE)?;
    original.rewind().map_err(|_| UNAVAILABLE)?;
    let mut command = Command::new(python);
    command.args(["-m", "ai_memory.native"]);
    if mode == LegacyMode::Discover {
        command.arg("--discover");
    }
    let deadline = match mode {
        LegacyMode::Capture(_, deadline) => deadline,
        _ => Instant::now() + Duration::from_secs(7),
    };
    if Instant::now() >= deadline {
        return Err(UNAVAILABLE);
    }
    let mut child = command
        .arg(path)
        .args([archive, allowed, origin])
        .stdin(Stdio::from(original))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| UNAVAILABLE)?;
    // After spawning the selected writer, an abnormal exit, lost or
    // malformed receipt cannot be represented as an ordinary refusal.
    let failed = if matches!(mode, LegacyMode::Capture(_, _)) {
        isolated_stdio::UNCONFIRMED
    } else {
        UNAVAILABLE
    };
    let stdout = child.stdout.take().expect("requested child stdout");
    let (sender, receiver) = mpsc::sync_channel(1);
    let worker = thread::Builder::new().spawn(move || {
        let mut frame = Vec::new();
        let read = stdout.take(4097).read_to_end(&mut frame);
        let _ = sender.send(read.map(|_| frame));
    });
    let received = worker.ok().and_then(|_| {
        receiver
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .ok()
    });
    let complete = received.is_some()
        && loop {
            match child.try_wait() {
                Ok(Some(status)) => break status.success(),
                _ if Instant::now() >= deadline => break false,
                Ok(None) => thread::sleep(Duration::from_millis(2)),
                Err(_) => break false,
            }
        };
    if !complete {
        let _ = child.kill();
        let _ = child.wait();
        return Err(failed);
    }
    let frame = received.ok_or(failed)?.map_err(|_| failed)?;
    if frame.len() > 4096 {
        return Err(failed);
    }
    legacy_reply(&frame, mode, archive).ok_or(failed)
}

pub(super) fn run(args: &[OsString], input: &mut impl Read) -> Result<String, &'static str> {
    let [mode, hash, interpreter, path, archive, allowed, origin] = args else {
        return Err(UNAUTHORIZED);
    };
    let (Some(mode), Some(hash), Some(archive), Some(allowed), Some(origin)) = (
        mode.to_str(),
        hash.to_str(),
        archive.to_str(),
        allowed.to_str(),
        origin.to_str(),
    ) else {
        return Err(UNAUTHORIZED);
    };
    let canonical_origin = allowed
        .strip_prefix("chrome-extension://")
        .and_then(|value| value.strip_suffix('/'))
        .is_some_and(|value| {
            value.len() == 32 && value.bytes().all(|b| (b'a'..=b'p').contains(&b))
        });
    let hex = |value: &str, length: usize| {
        value.len() == length
            && value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    };
    if !matches!(mode, "discover" | "paired")
        || !canonical_origin
        || origin != allowed
        || !hex(archive, 32)
        || !hex(hash, 64)
    {
        return Err(UNAUTHORIZED);
    }
    let capture_deadline = Instant::now() + Duration::from_secs(18);
    isolated_stdio::verify_executable_hash(hash)?;
    let mut prefix = [0; 4];
    input.read_exact(&mut prefix).map_err(|_| INVALID)?;
    let size = u32::from_ne_bytes(prefix);
    if size > MAX_DISCOVERY_BODY {
        return Err("body_too_large");
    }
    let mut body = vec![0; size as usize];
    input.read_exact(&mut body).map_err(|_| INVALID)?;
    // The legacy decoder also rejects invalid UTF-8 before JSON or archive access.
    std::str::from_utf8(&body).map_err(|_| INVALID)?;
    let discover = mode == "discover";
    let path = Path::new(path);
    let python = Path::new(interpreter);
    let fallback = |mode| legacy(python, mode, path, archive, allowed, origin, &body);
    let Ok(packet) = serde_json::from_slice::<Value>(&body) else {
        // Independently unsupported JSON shapes keep their exact legacy
        // parser/writer semantics; nothing in this branch opens the archive.
        return fallback(if discover {
            LegacyMode::Discover
        } else {
            LegacyMode::Capture(None, capture_deadline)
        });
    };
    let operation = packet.get("op").and_then(Value::as_str);
    if discover {
        if operation != Some("discover") || packet.as_object().is_none_or(|value| value.len() != 1)
        {
            return Err(INVALID);
        }
    } else if packet.get("archive_instance_id").and_then(Value::as_str) != Some(archive) {
        return Err(ARCHIVE_CHANGED);
    } else if !matches!(operation, Some("check" | "discover")) {
        // Unsupported adapters cannot reach normalization or the writer.
        // Preserve the legacy archive-identity precedence on qualified reads.
        if !matches!(
            packet.get("adapter").and_then(Value::as_str),
            Some("chatgpt-web" | "dot-web" | "claude-web" | "gemini" | "gemini-web")
        ) {
            match current_identity(path, Some(archive), IdentityScope::IncludingCleanRollback)? {
                Some(IdentityRead::Assigned(_)) => return Err(INVALID),
                Some(IdentityRead::Unassigned) => return Err(ARCHIVE_CHANGED),
                None => {}
            }
        }
        return match ordinary_capture(path, archive, &body)? {
            Some(receipt) => Ok(receipt),
            None => fallback(LegacyMode::Capture(
                packet
                    .get("conversations")
                    .and_then(Value::as_array)
                    .map(Vec::len),
                capture_deadline,
            )),
        };
    }
    let Some(reply) = current_identity(path, Some(archive), IdentityScope::IncludingCleanRollback)?
    else {
        return fallback(if discover {
            LegacyMode::Discover
        } else {
            LegacyMode::Check
        });
    };
    if !discover && operation == Some("discover") {
        Err(INVALID)
    } else {
        match reply {
            IdentityRead::Assigned(actual) => Ok(success(&actual)),
            IdentityRead::Unassigned => Err(ARCHIVE_CHANGED),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(payload: &[u8]) -> Vec<u8> {
        [(payload.len() as u32).to_ne_bytes().as_slice(), payload].concat()
    }

    #[test]
    fn canonical_empty_capture_requires_a_strict_adapter_and_binding() {
        let archive = "a".repeat(32);
        let canonical = |adapter: &str| {
            serde_json::json!({
                "adapter": adapter, "source": adapter, "archive_instance_id": archive,
                "conversations": [], "account": null
            })
            .to_string()
        };
        assert!(canonical_empty_capture(
            canonical("chatgpt-web").as_bytes(),
            &archive
        ));
        assert!(canonical_empty_capture(
            canonical("claude-web").as_bytes(),
            &archive
        ));
        assert!(!canonical_empty_capture(
            canonical("gemini-web").as_bytes(),
            &archive
        ));
        for rejected in [
            canonical("chatgpt-web").replace(
                r#""source":"chatgpt-web""#,
                r#""source":"chatgpt-web-workspace""#,
            ),
            canonical("chatgpt-web").replace(r#""conversations":[]"#, r#""conversations":[null]"#),
            canonical("chatgpt-web").replace(
                r#""conversations":[]"#,
                r#""conversations":[],"conversations":[]"#,
            ),
            canonical("claude-web").replace(r#""account":null"#, r#""account":null,"extra":true"#),
            canonical("claude-web").replace(&archive, &"b".repeat(32)),
        ] {
            assert!(!canonical_empty_capture(rejected.as_bytes(), &archive));
        }
    }

    #[test]
    fn compatibility_accepts_exact_public_receipt_only() {
        let mode = LegacyMode::Capture(Some(1), Instant::now());
        let archive = "a".repeat(32);
        let valid =
            br#"{"conversations":1,"created":0,"updated":1,"unchanged":0,"capture_conflicts":1}"#;
        assert_eq!(
            legacy_reply(&frame(valid), mode, &archive).as_deref(),
            std::str::from_utf8(valid).ok()
        );
        assert!(
            legacy_reply(
                &frame(br#"{"error":"archive_unavailable"}"#),
                mode,
                &archive
            )
            .is_some()
        );
        for invalid in [
            br#"{"error":"private failure"}"#.as_slice(),
            br#"{"conversations":2,"created":2,"updated":0,"unchanged":0}"#,
            br#"{"conversations":1,"created":1,"updated":0,"unchanged":0,"private":"diagnostic"}"#,
            br#"{"conversations":1,"created":0,"created":1,"updated":0,"unchanged":0}"#,
            br#"{"conversations":1,"created":0,"updated":0,"unchanged":0}"#,
        ] {
            assert_eq!(legacy_reply(&frame(invalid), mode, &archive), None);
        }
        let mut extra = frame(valid);
        extra.extend(frame(valid));
        assert_eq!(legacy_reply(&extra, mode, &archive), None);
        assert_eq!(
            legacy_reply(
                &frame(success(&archive).as_bytes()),
                LegacyMode::Check,
                &archive
            ),
            Some(success(&archive))
        );
    }
}
