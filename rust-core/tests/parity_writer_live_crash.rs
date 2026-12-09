#![cfg(target_os = "linux")]
#![forbid(unsafe_code)]
use memory_rust_catalog::import_writer::{
    DetachedImportError, apply_admitted_live_rows, isolated_owner::IsolatedOwner,
};
use rusqlite::{Connection, TransactionBehavior};
use serde_json::{Value, json};
use std::{
    fs,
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
const INSTANCE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const PREFIX: &str = "memory-lane03-crash-";
const CHILD: &str = "MEMORY_LANE03_SYNTHETIC_CRASH_ROOT";
static NEXT: AtomicUsize = AtomicUsize::new(0);
struct Fixture(PathBuf);
impl Fixture {
    fn new() -> (Self, Connection) {
        let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "{PREFIX}{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let f = Self(root);
        let db = Connection::open(f.path()).unwrap();
        fs::set_permissions(f.path(), fs::Permissions::from_mode(0o600)).unwrap();
        db.execute_batch(include_str!("../../src/ai_memory/archive-schema-v1.sql"))
            .unwrap();
        db.execute_batch(include_str!(
            "../../src/ai_memory/archive-schema-revisions.sql"
        ))
        .unwrap();
        db.execute_batch("PRAGMA user_version=3; PRAGMA journal_mode=WAL; INSERT INTO settings VALUES('archive_instance_id','\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"'),('lane03-crash-fixture','true');").unwrap();
        configure(&db);
        (f, db)
    }
    fn path(&self) -> PathBuf {
        self.0.join("archive.sqlite")
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn configure(db: &Connection) {
    db.execute_batch("PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL; PRAGMA wal_autocheckpoint=0;").unwrap();
    db.busy_timeout(Duration::ZERO).unwrap();
}
fn record(text: &str, clock: &str) -> Value {
    json!({"platform":"codex","account":"local","external_id":"synthetic-crash","models":[],"messages":[{"native_id":"m","sequence":1,"role":"user","text":text,"updated_at":clock}]})
}
fn project(db: &Connection) -> (String, i64, String) {
    db.query_row("SELECT m.text,c.revision,(SELECT value FROM checkpoints WHERE key='message-version:'||m.id) FROM messages m JOIN conversations c ON c.id=m.conversation_id",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap()
}
fn initial(db: &mut Connection) {
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    apply_admitted_live_rows(&tx, INSTANCE, &[record("original", "2025-01-01T00:00:00Z")]).unwrap();
    tx.commit().unwrap();
}
#[test]
fn wal_and_uid_admission_are_fail_closed() {
    let (f, mut db) = Fixture::new();
    initial(&mut db);
    let before = project(&db);
    let proposed = record("edit", "2025-01-01T00:00:01Z");
    let tx = db.transaction().unwrap();
    assert_eq!(
        apply_admitted_live_rows(&tx, INSTANCE, &[proposed.clone()]),
        Err(DetachedImportError::OwnerRequired)
    );
    tx.rollback().unwrap();
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    assert!(apply_admitted_live_rows(&tx, &"b".repeat(32), &[proposed.clone()]).is_err());
    tx.commit().unwrap();
    db.execute_batch("PRAGMA synchronous=NORMAL;").unwrap();
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    assert_eq!(
        apply_admitted_live_rows(&tx, INSTANCE, &[proposed]),
        Err(DetachedImportError::OwnerRequired)
    );
    tx.rollback().unwrap();
    assert_eq!(project(&db), before);
    let uid = fs::metadata(&f.0).unwrap().uid();
    assert!(matches!(
        IsolatedOwner::open_live_writer_service(&f.0, uid, INSTANCE),
        Err(DetachedImportError::OwnerRequired)
    ));
}
struct KillGuard(Child);
impl Drop for KillGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
#[test]
fn killed_writer_rolls_back_real_live_rows_and_releases_wal() {
    let (f, mut db) = Fixture::new();
    initial(&mut db);
    let before = project(&db);
    let mut child = KillGuard(
        Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "synthetic_crash_child"])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &f.0)
            .env("TMPDIR", f.0.parent().unwrap())
            .env(CHILD, &f.0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    while !f.0.join("armed").is_file() {
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "child exited before arming"
        );
        assert!(Instant::now() < deadline, "child did not arm");
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(project(&db), before);
    assert!(
        db.transaction_with_behavior(TransactionBehavior::Immediate)
            .is_err()
    );
    child.0.kill().unwrap();
    assert_eq!(child.0.wait().unwrap().signal(), Some(9));
    assert_eq!(project(&db), before);
    assert_eq!(
        db.query_row("PRAGMA quick_check", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    assert_eq!(
        apply_admitted_live_rows(
            &tx,
            INSTANCE,
            &[record("recovered", "2025-01-01T00:00:02Z")]
        )
        .unwrap()
        .updated,
        1
    );
    tx.commit().unwrap();
    assert_eq!(project(&db).0, "recovered");
}
#[test]
#[ignore = "only spawned by the synthetic crash test"]
fn synthetic_crash_child() {
    let root = PathBuf::from(std::env::var_os(CHILD).expect("synthetic root"));
    assert_eq!(root.canonicalize().unwrap(), root);
    assert_eq!(
        root.parent(),
        Some(std::env::temp_dir().canonicalize().unwrap().as_path())
    );
    assert!(
        root.file_name()
            .and_then(|s| s.to_str())
            .unwrap()
            .starts_with(PREFIX)
    );
    let path = root.join("archive.sqlite");
    assert_private(&root, &path);
    let mut db = Connection::open_with_flags(
        &path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .unwrap();
    configure(&db);
    assert_eq!(
        db.query_row(
            "SELECT value FROM settings WHERE key='lane03-crash-fixture'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "true"
    );
    db.execute_batch("PRAGMA cache_size=8; PRAGMA cache_spill=ON;")
        .unwrap();
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    assert_eq!(
        apply_admitted_live_rows(
            &tx,
            INSTANCE,
            &[record(&"X".repeat(2 * 1024 * 1024), "2025-01-01T00:00:01Z")]
        )
        .unwrap()
        .updated,
        1
    );
    assert!(project(&tx).0.len() > 1024 * 1024);
    fs::write(root.join("armed"), b"test-only").unwrap();
    thread::sleep(Duration::from_secs(30));
    tx.rollback().unwrap();
    panic!("parent failed to kill synthetic writer");
}
fn assert_private(root: &Path, path: &Path) {
    let d = fs::symlink_metadata(root).unwrap();
    let f = fs::symlink_metadata(path).unwrap();
    assert!(d.is_dir() && d.mode() & 0o7777 == 0o700);
    assert!(f.is_file() && f.mode() & 0o7777 == 0o600 && f.nlink() == 1 && f.uid() == d.uid());
}
