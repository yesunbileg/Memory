use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicU32, Ordering},
};

static NEXT: AtomicU32 = AtomicU32::new(0);

struct Fixture {
    path: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = loop {
            let dir = std::env::temp_dir().join(format!(
                "memory-detached-chrono-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&dir) {
                Ok(()) => break dir,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("cannot create synthetic fixture: {error}"),
            }
        };
        let path = dir.join("private fixture β?#.sqlite");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "PRAGMA user_version=3;
             CREATE TABLE conversations(id TEXT PRIMARY KEY, created_at TEXT, updated_at TEXT,
                 revision INTEGER NOT NULL, title TEXT, account TEXT);
             CREATE TABLE messages(id TEXT PRIMARY KEY, conversation_id TEXT, text TEXT);
             CREATE INDEX idx ON messages(conversation_id);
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
               ('CX-1111111111111111','1970-01-01T00:00:01Z',NULL,1,'hidden title','hidden account'),
               ('CG-2222222222222222','1970-01-01T03:00:03+03:00',NULL,2,'hidden title','hidden account'),
               ('OC-3333333333333333','1970-01-01T00:00:11Z','1970-01-01T00:00:03Z',3,'hidden title','hidden account'),
               ('CX-4444444444444444','1970-01-01T00:00:02Z','1970-01-01T00:00:00Z',4,'hidden title','hidden account');
             INSERT INTO messages VALUES ('m1','CG-2222222222222222','hidden body');",
        ).unwrap();
        drop(db);
        Self { path }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.path.parent().unwrap());
    }
}

fn run(path: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_memory-rust-catalog"))
        .arg("--snapshot")
        .arg(path)
        .arg("--chronological")
        .args(args)
        .output()
        .expect("launch catalog endpoint")
}

fn reject(output: Output, code: i32, expected: &str) {
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    assert!(output.stdout.is_empty());
    assert_eq!(String::from_utf8(output.stderr).unwrap().trim(), expected);
}

#[test]
fn detached_chronology_preserves_order_and_leaks_no_private_fields_or_writes() {
    let f = Fixture::new();
    let initial = fs::read(&f.path).unwrap();
    let modified = f.path.metadata().unwrap().modified().unwrap();
    let result = run(&f.path, &["--limit", "2"]);
    assert!(result.status.success(), "{result:?}");
    assert!(result.stderr.is_empty());
    assert_eq!(
        serde_json::from_slice::<Value>(&result.stdout).unwrap(),
        json!({"schema_version":3, "page_version":1, "has_more":true, "items":[
            {"id":"CG-2222222222222222", "epoch_seconds":3.0, "message_count":1, "revision":2},
            {"id":"OC-3333333333333333", "epoch_seconds":3.0, "message_count":0, "revision":3}
        ]})
    );
    assert_eq!(fs::read(&f.path).unwrap(), initial);
    assert_eq!(f.path.metadata().unwrap().modified().unwrap(), modified);
    assert_eq!(fs::read_dir(f.path.parent().unwrap()).unwrap().count(), 1);
    let output: Value = serde_json::from_slice(&run(&f.path, &[]).stdout).unwrap();
    assert_eq!(output["has_more"], false);
    assert_eq!(output["items"].as_array().unwrap().len(), 4);
}

#[test]
fn rejects_invalid_limits_unsupported_timestamps_and_live_wal() {
    let f = Fixture::new();
    for args in [["--limit", "0"], ["--limit", "101"], ["--after", "private"]] {
        reject(run(&f.path, &args), 2, "invalid_arguments");
    }
    let db = Connection::open(&f.path).unwrap();
    db.execute(
        "UPDATE conversations SET updated_at='synthetic private value' WHERE id='CX-1111111111111111'",
        [],
    ).unwrap();
    drop(db);
    // An unsupported lower-ranked item cannot be silently ignored.
    reject(run(&f.path, &["--limit", "1"]), 1, "unsupported_timestamp");
    let db = Connection::open(&f.path).unwrap();
    db.query_row("PRAGMA journal_mode=WAL", [], |row| row.get::<_, String>(0))
        .unwrap();
    drop(db);
    reject(run(&f.path, &[]), 1, "snapshot_required");
    assert_eq!(fs::read_dir(f.path.parent().unwrap()).unwrap().count(), 1);
}
