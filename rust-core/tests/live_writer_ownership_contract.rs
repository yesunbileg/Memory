#![cfg(unix)]

//! Synthetic qualification of potential Rust-WAL owner mechanics, not a live importer.
//! The actual detached writer must fail closed on WAL. Raw probe SQL below tests
//! SQLite locking/snapshot/crash mechanics only; it is not an alternate writer.

use memory_rust_catalog::import_writer::{DetachedImportError, apply_detached_import};
use rusqlite::{Connection, ErrorCode, Transaction, TransactionBehavior, params};
use serde_json::Value;
use std::{
    env,
    ffi::OsStr,
    fs::{self, DirBuilder, OpenOptions},
    io::ErrorKind,
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, PermissionsExt},
        process::ExitStatusExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant},
};

const SCHEMA: &str = include_str!("fixtures/import_writer_v3.sql");
const ORACLE: &str = include_str!("fixtures/import_writer_oracle.json");
const PREFIX: &str = "memory-test-synthetic-wal-owner-";
const DB_NAME: &str = "synthetic-v3.sqlite";
const MARKER: &str = "test-only-wal-owner-fixture";
const SENTINEL: &str = "controlled-process-crash-armed";
const CHILD_DIR: &str = "MEMORY_TEST_SYNTHETIC_WAL_OWNER_DIR";
static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> (Self, Connection) {
        let root = loop {
            let path = env::temp_dir().join(format!(
                "{PREFIX}{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => break path.canonicalize().unwrap(),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("failed to create isolated test fixture: {error}"),
            }
        };
        let fixture = Self(root);
        let mut db = Connection::open(fixture.path()).unwrap();
        fs::set_permissions(fixture.path(), fs::Permissions::from_mode(0o600)).unwrap();
        db.execute_batch(SCHEMA).unwrap();
        configure(&db);
        db.execute("INSERT INTO settings VALUES (?1,'true')", [MARKER])
            .unwrap();
        assert!(apply_detached_import(&mut db, &input()[..1]).is_ok());
        (fixture, db)
    }

    fn path(&self) -> PathBuf {
        self.0.join(DB_NAME)
    }

    fn arm_path(&self) -> PathBuf {
        self.0.join(SENTINEL)
    }

    fn wal_path(&self) -> PathBuf {
        let mut name = self.path().into_os_string();
        name.push("-wal");
        name.into()
    }

    fn wal_len(&self) -> u64 {
        fs::metadata(self.wal_path())
            .map(|stat| stat.len())
            .unwrap_or(0)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn configure(db: &Connection) {
    db.execute_batch(
        "PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL;
         PRAGMA wal_autocheckpoint=0;",
    )
    .unwrap();
    db.busy_timeout(Duration::ZERO).unwrap();
}

fn input() -> Vec<Value> {
    let parsed: Value = serde_json::from_str(ORACLE).unwrap();
    parsed["input"].as_array().unwrap().clone()
}

fn open_same(path: &Path) -> Connection {
    let db = Connection::open(path).unwrap();
    configure(&db);
    db
}

fn journal(db: &Connection) -> String {
    db.query_row("PRAGMA main.journal_mode", [], |row| row.get(0))
        .unwrap()
}

fn begin_wal(db: &Connection) {
    db.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
    assert_eq!(journal(db), "wal");
}

fn state(db: &Connection) -> (i64, i64, i64) {
    db.query_row(
        "SELECT (SELECT count(*) FROM main.conversations),
                (SELECT count(*) FROM main.messages),
                (SELECT count(*) FROM main.checkpoints)",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .unwrap()
}

fn probe_insert(tx: &Transaction<'_>, name: &str, bytes: usize) {
    // This trio demonstrates SQLite's atomic visibility of source rows and a
    // checkpoint; it is intentionally not the existing normalized Rust API.
    tx.execute(
        "INSERT INTO main.conversations(id,external_id,platform,account,models)
         VALUES (?1,?1,'opencode','synthetic-only','[]')",
        [name],
    )
    .unwrap();
    tx.execute(
        "INSERT INTO main.messages(id,conversation_id,native_id,sequence,role,kind,text,content_hash)
         VALUES (?1,?1,?1,1,'user','text',?2,'synthetic')",
        params![name, "X".repeat(bytes)],
    )
    .unwrap();
    tx.execute("INSERT INTO main.checkpoints VALUES (?1,'probe')", [name])
        .unwrap();
}

fn assert_writer_excluded(db: &mut Connection) {
    let error = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .expect_err("a competing connection must not acquire the already held writer");
    assert!(matches!(
        error.sqlite_error_code(),
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    ));
    assert!(
        db.is_autocommit(),
        "failed begin must not give writer ownership"
    );
}

#[test]
fn current_normalized_writer_refuses_wal_without_touching_committed_rows_or_wal() {
    let (fixture, mut owner) = Fixture::new();
    begin_wal(&owner);
    // Leave a legitimate WAL commit visible to a second normal SQLite connection.
    owner
        .execute("INSERT INTO settings VALUES('test-seed-wal','true')", [])
        .unwrap();
    let reader = open_same(&fixture.path());
    let baseline = state(&reader);
    let original_main = fs::read(fixture.path()).unwrap();
    let original_wal = fs::read(fixture.wal_path()).unwrap();
    assert!(!original_wal.is_empty());
    assert_eq!(
        apply_detached_import(&mut owner, &input()[1..]),
        Err(DetachedImportError::OwnerRequired)
    );
    assert_eq!(journal(&owner), "wal");
    assert!(owner.is_autocommit());
    assert_eq!(state(&reader), baseline);
    assert_eq!(state(&owner), baseline);
    assert_eq!(fs::read(fixture.path()).unwrap(), original_main);
    assert_eq!(fs::read(fixture.wal_path()).unwrap(), original_wal);
}

#[test]
fn detached_normalized_writer_will_not_adopt_a_callers_transaction_or_relaxed_pragmas() {
    let (_fixture, mut owner) = Fixture::new();
    let baseline = state(&owner);
    for (bad, repaired) in [
        ("BEGIN IMMEDIATE", "ROLLBACK"),
        ("PRAGMA foreign_keys=OFF", "PRAGMA foreign_keys=ON"),
        ("PRAGMA synchronous=NORMAL", "PRAGMA synchronous=FULL"),
        ("PRAGMA trusted_schema=ON", "PRAGMA trusted_schema=OFF"),
    ] {
        owner.execute_batch(bad).unwrap();
        assert_eq!(
            apply_detached_import(&mut owner, &input()[1..]),
            Err(DetachedImportError::OwnerRequired),
            "bad owner state {bad}"
        );
        assert_eq!(state(&owner), baseline);
        if bad.starts_with("BEGIN") {
            assert!(
                !owner.is_autocommit(),
                "must not consume the caller's transaction"
            );
        }
        owner.execute_batch(repaired).unwrap();
    }
    assert!(apply_detached_import(&mut owner, &input()[1..]).is_ok());
}

#[test]
fn synthetic_wal_one_writer_and_pinned_reader_only_refreshes_on_new_snapshot() {
    let (fixture, mut writer) = Fixture::new();
    begin_wal(&writer);
    let mut reader = open_same(&fixture.path());
    let mut competitor = open_same(&fixture.path());
    let pinned = reader.transaction().unwrap();
    let baseline = state(&pinned);
    let tx = writer
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    probe_insert(&tx, "synthetic-committed", 64);
    assert_writer_excluded(&mut competitor);
    assert_eq!(state(&pinned), baseline);
    assert_eq!(state(&competitor), baseline);
    tx.commit().unwrap();
    assert_eq!(state(&pinned), baseline);
    let committed = (baseline.0 + 1, baseline.1 + 1, baseline.2 + 1);
    assert_eq!(state(&competitor), committed);
    pinned.commit().unwrap();
    assert_eq!(state(&reader), committed);
    competitor
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap()
        .rollback()
        .unwrap();
}

struct CrashChild(Child);

impl Drop for CrashChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn synthetic_wal_crash_releases_writer_and_discards_spilled_uncommitted_rows_and_receipt() {
    let (fixture, mut seed) = Fixture::new();
    begin_wal(&seed);
    let baseline_tx = seed
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    probe_insert(&baseline_tx, "synthetic-before-crash", 32);
    baseline_tx.commit().unwrap();
    let mut observer = open_same(&fixture.path());
    let baseline = state(&observer);
    let committed_frames = fixture.wal_len();
    let mut child = CrashChild(
        Command::new(env::current_exe().unwrap())
            .args(["--ignored", "--exact", "wal_crash_child"])
            .env(CHILD_DIR, &fixture.0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while !fixture.arm_path().is_file() {
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "probe exited before its write was armed"
        );
        assert!(
            Instant::now() < deadline,
            "probe did not arm before timeout"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        fixture.wal_len() > committed_frames,
        "probe must spill uncommitted WAL frames"
    );
    assert_writer_excluded(&mut observer);
    assert_eq!(state(&observer), baseline);
    child.0.kill().unwrap();
    // Child::kill sends SIGKILL here; this is a process-crash test, not a
    // simulated filesystem or power failure.
    assert_eq!(child.0.wait().unwrap().signal(), Some(9));
    assert_eq!(state(&observer), baseline);
    assert!(
        observer
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM main.conversations WHERE id='synthetic-before-crash')
                AND NOT EXISTS(SELECT 1 FROM main.conversations WHERE id='synthetic-do-not-commit')
                AND NOT EXISTS(SELECT 1 FROM main.messages WHERE id='synthetic-do-not-commit')
                AND NOT EXISTS(SELECT 1 FROM main.checkpoints WHERE key='synthetic-do-not-commit')",
                [],
                |row| row.get::<_, bool>(0),
            )
            .unwrap()
    );
    assert_eq!(
        observer
            .query_row("PRAGMA main.quick_check", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
    assert!(
        !observer
            .prepare("PRAGMA main.foreign_key_check")
            .unwrap()
            .exists([])
            .unwrap()
    );
    let recovered = observer
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    probe_insert(&recovered, "synthetic-after-crash", 16);
    recovered.commit().unwrap();
    assert_eq!(
        state(&seed),
        (baseline.0 + 1, baseline.1 + 1, baseline.2 + 1)
    );
}

#[test]
#[ignore = "child must be launched by the synthetic process-crash test"]
fn wal_crash_child() {
    let root: PathBuf = env::var_os(CHILD_DIR)
        .expect("missing synthetic fixture")
        .into();
    assert_eq!(root, root.canonicalize().unwrap());
    assert_eq!(
        root.parent(),
        Some(env::temp_dir().canonicalize().unwrap().as_path())
    );
    assert!(
        root.file_name()
            .and_then(OsStr::to_str)
            .unwrap()
            .starts_with(PREFIX)
    );
    let path = root.join(DB_NAME);
    let directory = fs::symlink_metadata(&root).unwrap();
    let metadata = fs::symlink_metadata(&path).unwrap();
    assert!(directory.is_dir() && directory.mode() & 0o777 == 0o700);
    assert!(metadata.is_file() && metadata.mode() & 0o777 == 0o600);
    assert_eq!(metadata.nlink(), 1);
    assert_eq!(metadata.uid(), directory.uid());
    let mut db = Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .unwrap();
    configure(&db);
    assert_eq!(journal(&db), "wal");
    assert_eq!(
        db.query_row(
            "SELECT value FROM main.settings WHERE key=?1",
            [MARKER],
            |row| row.get::<_, String>(0)
        )
        .unwrap(),
        "true"
    );
    db.execute_batch("PRAGMA cache_size=8; PRAGMA cache_spill=ON;")
        .unwrap();
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    probe_insert(&tx, "synthetic-do-not-commit", 2 * 1024 * 1024);
    let _armed = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(root.join(SENTINEL))
        .unwrap();
    // Await forced termination; deterministic test timeout on the parent also
    // kills and reaps this child even if any assertion fails.
    thread::sleep(Duration::from_secs(20));
    tx.rollback().unwrap();
    panic!("parent failed to kill the armed synthetic probe");
}
