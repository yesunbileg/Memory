//! Reviewed stdin-only provisioning. All SQLite writes are to a fresh inode in
//! the already-isolated service user's directory, never to the original backup.

use super::{
    DB, Inode, Paths, distinct_unprivileged, supported_identity, valid_file, valid_identity,
};
use rusqlite::{Connection, OpenFlags, Transaction};
use rustix::{
    fs::{
        AtFlags, FlockOperation, Mode, OFlags, RenameFlags, flock, open, openat, renameat_with,
        unlinkat,
    },
    process::geteuid,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

const MAX_ARCHIVE_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_SCHEMA_ROWS: usize = 512;
const FILE_MODE: u32 = 0o600;
const PRIVATE: &str = "provision_directory_unverified";
const INPUT: &str = "provision_input_unverified";
const INTEGRITY: &str = "provision_integrity_unverified";
const STORAGE: &str = "provision_storage_failed";
const EXISTS: &str = "provision_destination_exists";
static NEXT: AtomicU64 = AtomicU64::new(0);

type PResult<T> = std::result::Result<T, &'static str>;

struct Stage<'a> {
    name: String,
    dir: &'a File,
}

impl Drop for Stage<'_> {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = unlinkat(self.dir, format!("{}{suffix}", self.name), AtFlags::empty());
        }
    }
}

fn private_dir(root: &Path, uid: u32, dir: &File) -> PResult<()> {
    Paths::check_ancestors(root, uid).map_err(|_| PRIVATE)?;
    if root.canonicalize().ok().as_deref() != Some(root) {
        return Err(PRIVATE);
    }
    let named = fs::symlink_metadata(root).map_err(|_| PRIVATE)?;
    let held = dir.metadata().map_err(|_| PRIVATE)?;
    if [&named, &held]
        .into_iter()
        .any(|meta| !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o7777 != 0o700)
        || Inode::of(&named) != Inode::of(&held)
    {
        return Err(PRIVATE);
    }
    Ok(())
}

fn absent(root: &Path, base: &str, include_base: bool) -> PResult<()> {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        if !include_base && suffix.is_empty() {
            continue;
        }
        match fs::symlink_metadata(root.join(format!("{base}{suffix}"))) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Ok(_) => return Err(EXISTS),
            Err(_) => return Err(STORAGE),
        }
    }
    Ok(())
}

fn start_stage(dir: &File) -> PResult<(Stage<'_>, File)> {
    for _ in 0..10 {
        let name = format!(
            ".memory-provision-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let flags =
            OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::RDWR;
        match openat(
            dir,
            name.as_str(),
            flags,
            Mode::from_bits_truncate(FILE_MODE),
        ) {
            Ok(fd) => return Ok((Stage { name, dir }, File::from(fd))),
            Err(err) if err == rustix::io::Errno::EXIST => continue,
            Err(_) => return Err(STORAGE),
        }
    }
    Err(STORAGE)
}

struct FileWitness {
    full_sha: String,
    page_sha: String,
    size: u64,
    header: [u8; 100],
}

fn stamp(file: &mut File) -> PResult<FileWitness> {
    file.seek(SeekFrom::Start(0)).map_err(|_| STORAGE)?;
    let mut header = [0_u8; 100];
    file.read_exact(&mut header).map_err(|_| INPUT)?;
    if &header[..16] != b"SQLite format 3\0" || header[24..28] != header[92..96] {
        return Err(INPUT);
    }
    let mut full = Sha256::new();
    full.update(header);
    let mut normalized = header;
    // Format specification: SQLite file write version, read version,
    // change counter, version-valid-for number, and SQLite writer version.
    // All other header and btree/page bytes participate exactly.
    normalized[18..20].fill(0);
    normalized[24..28].fill(0);
    normalized[92..100].fill(0);
    let mut pages = Sha256::new();
    pages.update(normalized);
    let mut size = 100;
    let mut block = [0_u8; 64 * 1024];
    loop {
        let len = file.read(&mut block).map_err(|_| STORAGE)?;
        if len == 0 {
            break;
        }
        size += len as u64;
        if size > MAX_ARCHIVE_BYTES {
            return Err(INPUT);
        }
        full.update(&block[..len]);
        pages.update(&block[..len]);
    }
    Ok(FileWitness {
        full_sha: format!("{:x}", full.finalize()),
        page_sha: format!("{:x}", pages.finalize()),
        size,
        header,
    })
}

fn stable_file(root: &Path, stage: &str, file: &File, uid: u32) -> PResult<()> {
    let info = fs::symlink_metadata(root.join(stage)).map_err(|_| STORAGE)?;
    let held = file.metadata().map_err(|_| STORAGE)?;
    if !valid_file(&info, uid) || !valid_file(&held, uid) || Inode::of(&info) != Inode::of(&held) {
        return Err(PRIVATE);
    }
    Ok(())
}

fn schema_sha(tx: &Transaction<'_>) -> PResult<String> {
    let mut hash = Sha256::new();
    hash.update(b"memory-v3-schema-v1\0");
    for name in ["user_version", "schema_version", "application_id"] {
        let setting: i64 = tx
            .pragma_query_value(None, name, |r| r.get(0))
            .map_err(|_| INTEGRITY)?;
        hash.update(setting.to_be_bytes());
    }
    let mut stmt = tx.prepare(
        "SELECT type,name,tbl_name,rootpage,sql FROM main.sqlite_schema ORDER BY type,name LIMIT ?1",
    ).map_err(|_| INTEGRITY)?;
    let mut rows = stmt
        .query([(MAX_SCHEMA_ROWS + 1) as i64])
        .map_err(|_| INTEGRITY)?;
    let mut count = 0;
    while let Some(row) = rows.next().map_err(|_| INTEGRITY)? {
        count += 1;
        if count > MAX_SCHEMA_ROWS {
            return Err(INTEGRITY);
        }
        hash.update([b'R']);
        for idx in [0, 1, 2, 4] {
            let field = row.get_ref(idx).map_err(|_| INTEGRITY)?;
            match field {
                rusqlite::types::ValueRef::Text(text) if text.len() <= 256 * 1024 => {
                    hash.update([b'T']);
                    hash.update((text.len() as u64).to_be_bytes());
                    hash.update(text);
                }
                rusqlite::types::ValueRef::Null if idx == 4 => hash.update([b'N']),
                _ => return Err(INTEGRITY),
            }
        }
        let page: i64 = row.get(3).map_err(|_| INTEGRITY)?;
        hash.update(page.to_be_bytes());
    }
    Ok(format!("{:x}", hash.finalize()))
}

fn inspect_with<T>(
    path: &Path,
    expected: &str,
    journal_mode: &str,
    project: impl FnOnce(&Transaction<'_>) -> PResult<T>,
) -> PResult<(String, T)> {
    let mut db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| INTEGRITY)?;
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON;")
        .map_err(|_| INTEGRITY)?;
    let tx = db.transaction().map_err(|_| INTEGRITY)?;
    let journal: String = tx
        .pragma_query_value(None, "journal_mode", |r| r.get(0))
        .map_err(|_| INTEGRITY)?;
    if journal != journal_mode {
        return Err(INTEGRITY);
    }
    let identity = supported_identity(&tx).map_err(|_| INTEGRITY)?;
    if expected != identity {
        return Err("provision_archive_changed");
    }
    let health: String = tx
        .query_row("PRAGMA quick_check(1)", [], |row| row.get(0))
        .map_err(|_| INTEGRITY)?;
    let foreign_bad: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_foreign_key_check)",
            [],
            |r| r.get(0),
        )
        .map_err(|_| INTEGRITY)?;
    if health != "ok" || foreign_bad {
        return Err(INTEGRITY);
    }
    let witness = schema_sha(&tx)?;
    let result = project(&tx)?;
    tx.rollback().map_err(|_| INTEGRITY)?;
    db.close().map_err(|_| INTEGRITY)?;
    Ok((witness, result))
}

fn inspect(path: &Path, expected: &str, journal_mode: &str) -> PResult<String> {
    inspect_with(path, expected, journal_mode, |tx| {
        super::super::offline_state(tx).map_err(|error| match error {
            super::DetachedImportError::UnsupportedState => "provision_unsupported_scope",
            _ => INTEGRITY,
        })
    })
    .map(|(witness, ())| witness)
}

fn read_bound_contracts(tx: &Transaction<'_>) -> PResult<Value> {
    // Fixed keys, counts and predicates only. Do not materialize provider
    // names, source aliases, remarks, failure text, IDs, or credentials.
    let probes = [
        (
            "notebook_binding_and_legacy_ownership",
            "SELECT count(*) FROM main.settings WHERE key IN ('notebook_id','storage_path')",
        ),
        (
            "docs_revision_and_browser_session_handoff",
            "SELECT (SELECT count(*) FROM main.settings WHERE key='docs_web_session')+(SELECT count(*) FROM main.sqlite_schema WHERE type='table' AND name GLOB 'google_docs_*')",
        ),
        (
            "auto_sync_quiescence_and_ack_handoff",
            "SELECT count(*) FROM main.settings WHERE key='tui_auto_sync' AND value<>'false'",
        ),
        (
            "open_segment_cache_invalidation",
            "SELECT count(*) FROM main.segments WHERE state='open'",
        ),
        (
            "sealed_and_retired_segment_immutability",
            "SELECT count(*) FROM main.segments WHERE state IN ('sealed','retired')",
        ),
        (
            "segment_message_metadata_and_parent_graph",
            "SELECT (SELECT count(*) FROM main.segment_messages)+(SELECT count(*) FROM main.segment_metadata)+(SELECT count(*) FROM main.segment_parents)",
        ),
        (
            "provider_mapping_and_alias_ownership",
            "SELECT (SELECT count(*) FROM main.source_map)+(SELECT count(*) FROM main.registered_sources)",
        ),
        (
            "source_receipt_reconciliation",
            "SELECT count(*) FROM main.source_receipts",
        ),
        (
            "pending_sync_recovery_and_request_ack",
            "SELECT count(*) FROM main.sync_jobs WHERE stage NOT IN ('done','superseded')",
        ),
        (
            "completed_sync_ledger_history",
            "SELECT count(*) FROM main.sync_jobs WHERE stage IN ('done','superseded')",
        ),
        (
            "immutable_outbound_payload_and_legacy_replay",
            "SELECT (SELECT count(*) FROM main.outbound_revisions)+(SELECT count(*) FROM main.legacy_job_snapshots)",
        ),
        (
            "triggers_or_virtual_schema_behavior",
            "SELECT count(*) FROM main.sqlite_schema WHERE type='trigger' OR (type='table' AND sql LIKE 'CREATE VIRTUAL TABLE%')",
        ),
    ];
    let mut blockers = Vec::new();
    for (contract, sql) in probes {
        let count: i64 = tx
            .query_row(sql, [], |row| row.get(0))
            .map_err(|_| INTEGRITY)?;
        if count > 0 {
            blockers.push(json!({"contract":contract,"witness_rows":count}));
        }
    }
    let offline_scope_admitted = match super::super::offline_state(tx) {
        Ok(()) => true,
        Err(super::DetachedImportError::UnsupportedState) => false,
        Err(_) => return Err(INTEGRITY),
    };
    if !offline_scope_admitted && blockers.is_empty() {
        blockers.push(json!({"contract":"unclassified_isolated_writer_scope","witness_rows":1}));
    }
    Ok(json!({"offline_scope_admitted":offline_scope_admitted,"blockers":blockers}))
}

fn switch_to_wal(path: &Path) -> PResult<()> {
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| STORAGE)?;
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL;")
        .map_err(|_| STORAGE)?;
    let mode: String = db
        .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
        .map_err(|_| STORAGE)?;
    let busy: i64 = db
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
        .map_err(|_| STORAGE)?;
    if mode != "wal" || busy != 0 {
        return Err(STORAGE);
    }
    db.close().map_err(|_| STORAGE)
}

/// Provision the supported, explicitly reviewed snapshot from bytes on stdin.
/// This does not enroll, start the service, or publish a browser socket.
pub fn provision_portable(
    root: &Path,
    peer_uid: u32,
    archive: &str,
    expected_sha: &str,
    source: impl Read,
) -> PResult<Value> {
    let uid = geteuid().as_raw();
    if !distinct_unprivileged(uid, peer_uid) {
        return Err(PRIVATE);
    }
    provision_owned(root, uid, archive, expected_sha, source)
}

/// Produce a no-activation, no-publication admission report for a reviewed
/// portable snapshot. Temporary input bytes are confined to an empty
/// service-owned staging directory and cleaned on every normal outcome.
pub fn assess_portable(
    root: &Path,
    peer_uid: u32,
    archive: &str,
    expected_sha: &str,
    source: impl Read,
) -> PResult<Value> {
    let uid = geteuid().as_raw();
    if !distinct_unprivileged(uid, peer_uid) {
        return Err(PRIVATE);
    }
    assess_owned(root, uid, archive, expected_sha, source)
}

fn assess_owned(
    root: &Path,
    uid: u32,
    archive: &str,
    expected_sha: &str,
    source: impl Read,
) -> PResult<Value> {
    let dir = checked_empty_directory(root, uid, archive, expected_sha)?;
    let (stage, mut file, original) = stage_input(root, uid, &dir, expected_sha, source)?;
    let (schema, assessment) = inspect_with(
        &root.join(&stage.name),
        archive,
        "delete",
        read_bound_contracts,
    )?;
    private_dir(root, uid, &dir)?;
    stable_file(root, &stage.name, &file, uid)?;
    absent(root, &stage.name, false)?;
    if stamp(&mut file)?.full_sha != original.full_sha {
        return Err(INTEGRITY);
    }
    Ok(json!({
        "version": 1,
        "archive_instance_id": archive,
        "source_sha256": original.full_sha,
        "schema_sha256": schema,
        "assessment": assessment,
        "published": false,
        "activated": false,
    }))
}

fn checked_empty_directory(
    root: &Path,
    uid: u32,
    archive: &str,
    expected_sha: &str,
) -> PResult<File> {
    if !valid_identity(archive)
        || expected_sha.len() != 64
        || !expected_sha
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(INPUT);
    }
    Paths::check_ancestors(root, uid).map_err(|_| PRIVATE)?;
    let dir = File::from(
        open(
            root,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| PRIVATE)?,
    );
    private_dir(root, uid, &dir)?;
    flock(&dir, FlockOperation::NonBlockingLockExclusive).map_err(|_| PRIVATE)?;
    absent(root, DB, true)?;
    if fs::read_dir(root).map_err(|_| STORAGE)?.next().is_some() {
        return Err(EXISTS);
    }
    Ok(dir)
}

fn stage_input<'a>(
    root: &Path,
    uid: u32,
    dir: &'a File,
    expected_sha: &str,
    source: impl Read,
) -> PResult<(Stage<'a>, File, FileWitness)> {
    let (stage, mut file) = start_stage(dir)?;
    file.set_permissions(fs::Permissions::from_mode(FILE_MODE))
        .map_err(|_| STORAGE)?;
    let bytes =
        io::copy(&mut source.take(MAX_ARCHIVE_BYTES + 1), &mut file).map_err(|_| STORAGE)?;
    if bytes > MAX_ARCHIVE_BYTES {
        return Err(INPUT);
    }
    file.sync_all().map_err(|_| STORAGE)?;
    stable_file(root, &stage.name, &file, uid)?;
    let original = stamp(&mut file)?;
    if original.full_sha != expected_sha || original.header[18..20] != [1, 1] {
        return Err(INPUT);
    }
    Ok((stage, file, original))
}

fn provision_owned(
    root: &Path,
    uid: u32,
    archive: &str,
    expected_sha: &str,
    source: impl Read,
) -> PResult<Value> {
    let dir = checked_empty_directory(root, uid, archive, expected_sha)?;
    let (stage, mut file, original) = stage_input(root, uid, &dir, expected_sha, source)?;
    let stage_path = root.join(&stage.name);
    let schema = inspect(&stage_path, archive, "delete")?;
    absent(root, &stage.name, false)?;
    switch_to_wal(&stage_path)?;
    absent(root, &stage.name, false).map_err(|_| "provision_wal_switch_unverified")?;
    if inspect(&stage_path, archive, "wal")? != schema {
        return Err(INTEGRITY);
    }
    // SQLite can leave newly created empty WAL/SHM companions after the
    // read-only verification. Give SQLite's own checkpoint/close one last
    // chance to clear them on the disposable stage. Never unlink WAL data
    // and never promote the main file while any sidecar remains.
    switch_to_wal(&stage_path)?;
    absent(root, &stage.name, false).map_err(|_| "provision_wal_not_closed")?;

    let provisioned = stamp(&mut file)?;
    if provisioned.header[18..20] != [2, 2]
        || original.size != provisioned.size
        || original.page_sha != provisioned.page_sha
    {
        return Err(INTEGRITY);
    }
    file.sync_all().map_err(|_| STORAGE)?;
    private_dir(root, uid, &dir)?;
    stable_file(root, &stage.name, &file, uid)?;
    absent(root, DB, true)?;
    renameat_with(&dir, stage.name.as_str(), &dir, DB, RenameFlags::NOREPLACE).map_err(|err| {
        if err == rustix::io::Errno::EXIST {
            EXISTS
        } else {
            STORAGE
        }
    })?;
    // The final file is renamed exactly once and never removed on a later
    // fsync/reporting failure. A failure after rename is not a retry permit.
    dir.sync_all().map_err(|_| "provision_commit_unconfirmed")?;
    Ok(json!({
        "version": 1,
        "archive_instance_id": archive,
        "source_sha256": original.full_sha,
        "provisioned_sha256": provisioned.full_sha,
        "normalized_page_sha256": original.page_sha,
        "schema_sha256": schema,
        "bytes": original.size,
        "activated": false,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::DirBuilderExt;

    const ID: &str = "0123456789abcdef0123456789abcdef";
    const WRONG: &str = "abcdef0123456789abcdef0123456789";
    const V3: &str = include_str!("../../../tests/fixtures/import_writer_v3.sql");

    struct Fixture(PathBuf);
    use std::path::PathBuf;
    impl Fixture {
        fn new() -> Self {
            let parent = Path::new(env!("CARGO_MANIFEST_DIR"))
                .canonicalize()
                .unwrap();
            loop {
                let dir = parent.join(format!(
                    ".memory-provision-test-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                match fs::DirBuilder::new().mode(0o700).create(&dir) {
                    Ok(()) => return Self(dir),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("fixture setup {error}"),
                }
            }
        }

        fn portable(&self, forbidden: bool) -> Vec<u8> {
            let path = self.0.join("portable.sqlite");
            let mut db = Connection::open(&path).unwrap();
            db.execute_batch(V3).unwrap();
            db.execute(
                "INSERT INTO settings VALUES ('archive_instance_id',?)",
                [json!(ID).to_string()],
            )
            .unwrap();
            if forbidden {
                db.execute(
                    "INSERT INTO settings VALUES ('notebook_id','\"fixture\"')",
                    [],
                )
                .unwrap();
            } else {
                db.execute("PRAGMA foreign_keys=ON", []).unwrap();
                db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL;")
                    .unwrap();
                let oracle: Value = serde_json::from_str(include_str!(
                    "../../../tests/fixtures/import_writer_oracle.json"
                ))
                .unwrap();
                super::super::super::apply_detached_browser_packet(
                    &mut db,
                    ID,
                    oracle["input"].as_array().unwrap(),
                )
                .unwrap();
            }
            db.close().unwrap();
            fs::read(&path).unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn provision_publishes_a_fresh_wal_inode_with_identical_pages_and_rows() {
        let source = Fixture::new();
        let dest = Fixture::new();
        let raw = source.portable(false);
        let sha = format!("{:x}", Sha256::digest(&raw));
        let uid = geteuid().as_raw();
        let receipt = provision_owned(&dest.0, uid, ID, &sha, raw.as_slice()).unwrap();
        let provisioned = fs::read(dest.0.join(DB)).unwrap();
        assert_eq!(receipt["source_sha256"], sha);
        assert_eq!(
            receipt["provisioned_sha256"],
            format!("{:x}", Sha256::digest(&provisioned))
        );
        assert_eq!(receipt["archive_instance_id"], ID);
        assert_eq!(receipt["activated"], false);
        assert_eq!(&raw[18..20], &[1, 1]);
        assert_eq!(&provisioned[18..20], &[2, 2]);
        assert_eq!(&raw[100..], &provisioned[100..]);
        assert_eq!(fs::read(source.0.join("portable.sqlite")).unwrap(), raw);
        let db =
            Connection::open_with_flags(dest.0.join(DB), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        assert_eq!(supported_identity(&db).unwrap(), ID);
        assert_eq!(
            db.query_row("SELECT count(*) FROM conversations", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            2
        );
        assert_eq!(
            provision_owned(&dest.0, uid, ID, &sha, raw.as_slice()),
            Err(EXISTS)
        );
        assert_eq!(fs::read(dest.0.join(DB)).unwrap(), provisioned);
    }

    #[test]
    fn hash_identity_active_provider_and_existing_entries_refuse_without_publication() {
        let source = Fixture::new();
        let bad = Fixture::new();
        let dest = Fixture::new();
        let data = source.portable(false);
        let sha = format!("{:x}", Sha256::digest(&data));
        let uid = geteuid().as_raw();
        assert_eq!(
            provision_portable(&dest.0, uid, ID, &sha, data.as_slice()),
            Err(PRIVATE)
        );
        assert_eq!(
            provision_owned(&dest.0, uid, ID, &"f".repeat(64), data.as_slice()),
            Err(INPUT)
        );
        assert_eq!(
            provision_owned(&dest.0, uid, WRONG, &sha, data.as_slice()),
            Err("provision_archive_changed")
        );
        let linked = bad.portable(true);
        let linked_sha = format!("{:x}", Sha256::digest(&linked));
        assert_eq!(
            provision_owned(&dest.0, uid, ID, &linked_sha, linked.as_slice()),
            Err("provision_unsupported_scope")
        );
        assert!(fs::read_dir(&dest.0).unwrap().next().is_none());
        fs::write(dest.0.join("owned-by-operator"), b"unchanged").unwrap();
        assert_eq!(
            provision_owned(&dest.0, uid, ID, &sha, data.as_slice()),
            Err(EXISTS)
        );
        assert_eq!(
            fs::read(dest.0.join("owned-by-operator")).unwrap(),
            b"unchanged"
        );
        assert!(!dest.0.join(DB).exists());
    }

    #[test]
    fn bound_assessment_reports_only_fixed_contracts_and_never_publishes() {
        let source = Fixture::new();
        let dest = Fixture::new();
        let data = source.portable(true);
        let sha = format!("{:x}", Sha256::digest(&data));
        let uid = geteuid().as_raw();
        let receipt = assess_owned(&dest.0, uid, ID, &sha, data.as_slice()).unwrap();
        assert_eq!(receipt["assessment"]["offline_scope_admitted"], false);
        assert_eq!(
            receipt["assessment"]["blockers"],
            json!([
                {"contract":"notebook_binding_and_legacy_ownership","witness_rows":1}
            ])
        );
        assert_eq!(receipt["published"], false);
        assert_eq!(receipt["activated"], false);
        assert!(fs::read_dir(&dest.0).unwrap().next().is_none());
        assert_eq!(fs::read(source.0.join("portable.sqlite")).unwrap(), data);
        assert_eq!(
            assess_owned(&dest.0, uid, WRONG, &sha, data.as_slice()),
            Err("provision_archive_changed")
        );
        assert!(fs::read_dir(&dest.0).unwrap().next().is_none());
    }
}
