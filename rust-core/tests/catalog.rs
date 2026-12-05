use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicU32, Ordering},
};

static NEXT: AtomicU32 = AtomicU32::new(0);

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        loop {
            let path = std::env::temp_dir().join(format!(
                "memory-rust-catalog-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("cannot create local fixture: {error}"),
            }
        }
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run(path: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_memory-rust-catalog"))
        .arg("--snapshot")
        .arg(path)
        .output()
        .expect("launch catalog")
}

const SCHEMA: &str = "
    PRAGMA user_version=3;
    CREATE TABLE conversations(id TEXT PRIMARY KEY, platform TEXT, created_at TEXT, updated_at TEXT, title TEXT, account TEXT);
    CREATE TABLE messages(id TEXT, text TEXT, conversation_id TEXT);
    CREATE INDEX message_conversation ON messages(conversation_id);
    CREATE TABLE segments(state TEXT);
    CREATE TABLE segment_messages(id TEXT);
    CREATE TABLE segment_metadata(id TEXT);
    CREATE TABLE segment_parents(id TEXT);
    CREATE TABLE source_map(id TEXT);
    CREATE TABLE sync_jobs(stage TEXT);
    CREATE TABLE checkpoints(key TEXT);
    CREATE TABLE settings(key TEXT PRIMARY KEY, value TEXT);
    CREATE TABLE outbound_revisions(id TEXT);
    CREATE TABLE source_receipts(id TEXT);
    CREATE TABLE legacy_job_snapshots(id TEXT);
    CREATE TABLE registered_sources(id TEXT);
    INSERT INTO settings VALUES ('receipt_key', json_quote(lower(hex(zeroblob(32)))));
    INSERT INTO conversations VALUES
        ('OC-4444444444444444','opencode',NULL,NULL,'private title','private account'),
        ('CX-3333333333333333','unknown platform marker','private date marker',NULL,'secrets not exported','owner'),
        ('CX-1111111111111111','codex','2026-11-10T15:00:00+08:00','2026-11-10T08:59:59.013Z','example','private owner'),
        ('CG-2222222222222222','chatgpt',NULL,NULL,'zero messages','owner');
    INSERT INTO messages VALUES ('a','synthetic hidden text','CX-1111111111111111'),
        ('b','second','CX-1111111111111111'),('c','third','OC-4444444444444444');
    INSERT INTO segments VALUES ('open'),('sealed'),('retired');
    INSERT INTO source_map VALUES ('owned');
    INSERT INTO sync_jobs VALUES ('done'),('superseded'),('cleanup'),('missing');
";

fn fixture(path: &Path) -> Connection {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(SCHEMA).unwrap();
    conn
}

fn failure(output: Output, expected: &str) {
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert_eq!(String::from_utf8(output.stderr).unwrap().trim(), expected);
}

#[test]
fn inspects_arbitrary_filename_and_does_not_modify_snapshot() {
    let dir = TestDir::new();
    let path = dir.0.join("β # ? + % archive.sqlite");
    drop(fixture(&path));
    let before = fs::read(&path).unwrap();
    let output = run(&path);
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty());
    let actual: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        actual,
        json!({"schema_version":3,"conversations":4,"messages":3,
               "active_segments":2,"mapped_sources":1,"pending_jobs":2})
    );
    assert_eq!(fs::read(path).unwrap(), before);
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
}

#[test]
fn rejects_missing_non_sqlite_foreign_old_and_new_without_path_output() {
    let dir = TestDir::new();
    let path = dir.0.join("Private synthetic filename.sqlite");
    failure(run(&path), "archive_unavailable");
    assert!(!path.exists());
    fs::write(&path, "not sqlite").unwrap();
    failure(run(&path), "not_memory_archive");
    fs::remove_file(&path).unwrap();
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch("PRAGMA user_version=3; CREATE TABLE messages(body TEXT)")
        .unwrap();
    drop(conn);
    failure(run(&path), "not_memory_archive");
    fs::remove_file(&path).unwrap();
    let conn = fixture(&path);
    for version in [1, 2, 4] {
        conn.pragma_update(None, "user_version", version).unwrap();
        failure(run(&path), "unsupported_schema");
    }
    conn.pragma_update(None, "user_version", 3).unwrap();
    conn.execute("UPDATE settings SET value='invalid marker'", [])
        .unwrap();
    drop(conn);
    failure(run(&path), "not_memory_archive");
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
}

#[test]
fn rejects_checkpointed_wal_header_and_journal_sidecars_without_changes() {
    let dir = TestDir::new();
    let path = dir.0.join("snapshot.sqlite");
    drop(fixture(&path));
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = dir.0.join(format!("snapshot.sqlite{suffix}"));
        fs::write(&sidecar, b"occupied").unwrap();
        failure(run(&path), "snapshot_required");
        assert_eq!(fs::read(&sidecar).unwrap(), b"occupied");
        fs::remove_file(sidecar).unwrap();
    }
    let conn = Connection::open(&path).unwrap();
    assert_eq!(
        conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "wal"
    );
    drop(conn);
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
    failure(run(&path), "snapshot_required");
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
}

fn list(path: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_memory-rust-catalog"))
        .arg("--snapshot")
        .arg(path)
        .arg("--list")
        .args(args)
        .output()
        .expect("launch pager")
}

fn json_page(output: Output) -> Value {
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty());
    let published = String::from_utf8(output.stdout).unwrap();
    for private in [
        "private",
        "secrets not exported",
        "synthetic hidden text",
        "unknown platform",
    ] {
        assert!(!published.contains(private));
    }
    serde_json::from_str(&published).unwrap()
}

#[test]
fn pages_binary_ids_across_boundary_and_hides_source_text() {
    let dir = TestDir::new();
    let path = dir.0.join("metadata snapshot.sqlite");
    drop(fixture(&path));
    let first = json_page(list(&path, &["--limit", "2"]));
    assert_eq!(
        first,
        json!({"page_version":1, "schema_version":3, "next_after":"CX-1111111111111111",
        "items":[
            {"id":"CG-2222222222222222","platform":"chatgpt","created_at":null,"updated_at":null,"message_count":0},
            {"id":"CX-1111111111111111","platform":"codex","created_at":"2026-11-10T07:00:00.000Z",
             "updated_at":"2026-11-10T08:59:59.013Z","message_count":2}
        ]})
    );
    let last = json_page(list(
        &path,
        &["--after", "CX-1111111111111111", "--limit", "2"],
    ));
    assert_eq!(
        last,
        json!({"page_version":1, "schema_version":3, "next_after":null, "items":[
            {"id":"CX-3333333333333333","platform":"other","created_at":null,"updated_at":null,"message_count":0},
            {"id":"OC-4444444444444444","platform":"opencode","created_at":null,"updated_at":null,"message_count":1}
        ]})
    );
    assert_eq!(
        json_page(list(&path, &["--after", "OC-4444444444444444"])),
        json!({"page_version":1,"schema_version":3,"next_after":null,"items":[]})
    );
}

#[test]
fn rejects_invalid_cursors_and_limits_without_echoing_them() {
    let dir = TestDir::new();
    let path = dir.0.join("snapshot.sqlite");
    drop(fixture(&path));
    for args in [
        ["--after", "%"],
        ["--after", "CX-111111111111111g"],
        ["--after", "some arbitrary private text"],
        ["--limit", "0"],
        ["--limit", "101"],
        ["--limit", "+1"],
        ["--limit", "1.2"],
    ] {
        let output = list(&path, &args);
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        assert_eq!(
            String::from_utf8(output.stderr).unwrap(),
            "invalid_arguments\n"
        );
    }
}
