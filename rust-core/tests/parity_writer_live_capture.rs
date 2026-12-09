//! Synthetic ordinary browser capture: one verified Dot room, no publication.
#![cfg(target_os = "linux")]

use memory_rust_catalog::import_writer::{
    OrdinaryBrowserError, apply_ordinary_local_browser_packet,
};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    fs::{self, DirBuilder},
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

const INSTANCE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const BASE: &str = include_str!("../../src/ai_memory/archive-schema-v1.sql");
const REVISIONS: &str = include_str!("../../src/ai_memory/archive-schema-revisions.sql");
static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> (Self, Connection) {
        let root = loop {
            let path = std::env::temp_dir().join(format!(
                "memory-lane03-parity-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => break path,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("fixture directory: {e}"),
            }
        };
        let fixture = Self(root);
        let path = fixture.0.join("archive.sqlite");
        let db = Connection::open(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        // Use the same SQL source as verify_canonical_schema(), not a dump
        // whose textual schema could differ. No real provider or archive.
        db.execute_batch(BASE).unwrap();
        db.execute_batch(REVISIONS).unwrap();
        db.execute_batch(
            "PRAGMA user_version=3; PRAGMA journal_mode=WAL;
             PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF;
             PRAGMA synchronous=FULL;",
        )
        .unwrap();
        db.execute(
            "INSERT INTO settings(key,value) VALUES
             ('archive_instance_id',?1),('notebook_id','\"synthetic-notebook\"'),
             ('tui_auto_sync','false')",
            [serde_json::to_string(INSTANCE).unwrap()],
        )
        .unwrap();
        (fixture, db)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn records() -> (Value, Value) {
    let seed = json!({"platform":"chatgpt","account":format!("browser-principal-v1:{}", "b".repeat(64)),"external_id":"dot:synthetic","models":[],"messages":[{"native_id":"m1","sequence":1,"role":"user","text":"original \r\n Монгол","updated_at":"2025-01-01T00:00:00Z"}]});
    let mut edit = seed.clone();
    edit["messages"][0]["text"] = json!("new\r\n 🧪\u{0} exact ");
    edit["messages"][0]["updated_at"] = json!("2025-01-01T00:00:01Z");
    (seed, edit)
}
fn oracle(path: &std::path::Path, packets: &[Value]) {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap();
    let python = root.join(".venv/bin/python");
    let result = std::process::Command::new(if python.is_file() { python } else { PathBuf::from("python3") })
        .env_clear().env("PATH","/usr/bin:/bin").env("HOME", path.parent().unwrap()).env("PYTHONPATH",root.join("src")).env("PYTHONDONTWRITEBYTECODE","1")
        .args(["-c", "import sys,json; from ai_memory.store import Store\nwith Store(sys.argv[1], existing=True) as s:\n for packet in json.loads(sys.argv[2]): s.ingest(packet)"])
        .arg(path).arg(serde_json::to_string(packets).unwrap()).output().unwrap();
    assert!(
        result.status.success(),
        "Python oracle: {}",
        String::from_utf8_lossy(&result.stderr)
    );
}
fn projection(
    db: &Connection,
) -> (
    Vec<(String, i64)>,
    Vec<(String, String, String)>,
    Vec<(String, String)>,
) {
    let mut c = db
        .prepare("SELECT id,revision FROM conversations ORDER BY id")
        .unwrap();
    let mut m = db
        .prepare("SELECT id,text,content_hash FROM messages ORDER BY id")
        .unwrap();
    let mut k = db
        .prepare("SELECT key,value FROM checkpoints ORDER BY key")
        .unwrap();
    (
        c.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap(),
        m.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap(),
        k.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap(),
    )
}
#[test]
fn configured_exact_edit_matches_python_and_rolls_back_on_fence_failure() {
    let (_f, mut rs) = Fixture::new();
    let (p, py) = Fixture::new();
    let (seed, edit) = records();
    oracle(&p.0.join("archive.sqlite"), &[seed.clone(), edit.clone()]);
    assert!(
        apply_ordinary_local_browser_packet(&mut rs, INSTANCE, &[seed], || Ok(()))
            .unwrap()
            .is_some()
    );
    let before = projection(&rs);
    let calls = std::cell::Cell::new(0);
    let failed = apply_ordinary_local_browser_packet(&mut rs, INSTANCE, &[edit.clone()], || {
        calls.set(calls.get() + 1);
        if calls.get() == 3 {
            Err(memory_rust_catalog::import_writer::DetachedImportError::OwnerRequired)
        } else {
            Ok(())
        }
    });
    assert_eq!(projection(&rs), before);
    assert!(rs.is_autocommit());
    assert_eq!(failed, Err(OrdinaryBrowserError::ArchiveChanged));
    let receipt = apply_ordinary_local_browser_packet(&mut rs, INSTANCE, &[edit], || Ok(()))
        .unwrap()
        .expect("configured exact edit must not fall back");
    assert_eq!(
        (receipt.created, receipt.updated, receipt.unchanged),
        (0, 1, 0)
    );
    assert_eq!(projection(&rs), projection(&py));
}

fn admitted(
    db: &mut Connection,
    rows: &[Value],
) -> memory_rust_catalog::import_writer::DetachedBrowserReceipt {
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    let r =
        memory_rust_catalog::import_writer::apply_admitted_live_rows(&tx, INSTANCE, rows).unwrap();
    tx.commit().unwrap();
    r
}
fn attach(db: &Connection) {
    db.execute_batch("INSERT INTO segments(id,state,revision,created_at,content_hash) VALUES ('sealed','sealed',1,'synthetic','cached'),('open','open',0,'synthetic','cached');
        INSERT INTO segment_messages SELECT 'sealed',id,1 FROM messages;
        INSERT INTO segment_messages SELECT 'open',id,1 FROM messages;
        INSERT INTO outbound_revisions VALUES('sealed',1,4,'synthetic-sha',X'7261770D0A00');
        INSERT INTO source_map VALUES('sealed','synthetic-source',1);
        INSERT INTO registered_sources VALUES('synthetic-source');
        INSERT INTO sync_jobs(segment_id,revision,title,stage) VALUES('sealed',1,'synthetic','pending');").unwrap();
}
fn immutable(db: &Connection) -> (i64, String, Vec<u8>, String, i64) {
    db.query_row("SELECT r.masking_policy,r.sha256,r.snapshot,m.source_id,j.revision FROM outbound_revisions r JOIN source_map m ON m.segment_id=r.segment_id JOIN sync_jobs j ON j.segment_id=r.segment_id",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?))).unwrap()
}
#[test]
fn active_bound_edit_matches_python_and_preserves_immutable_bytes_and_pinned_reader() {
    let (f, mut rs) = Fixture::new();
    let (p, py) = Fixture::new();
    let (mut seed, mut edit) = records();
    seed["external_id"] = json!("synthetic-chat");
    edit["external_id"] = json!("synthetic-chat");
    oracle(&p.0.join("archive.sqlite"), &[seed.clone()]);
    assert_eq!(admitted(&mut rs, &[seed]).created, 1);
    attach(&rs);
    attach(&py);
    let history = immutable(&rs);
    let mut reader = Connection::open(f.0.join("archive.sqlite")).unwrap();
    let mut competitor = Connection::open(f.0.join("archive.sqlite")).unwrap();
    competitor.busy_timeout(std::time::Duration::ZERO).unwrap();
    let snapshot = reader.transaction().unwrap();
    let before = projection(&snapshot);
    let tx = rs
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    assert_eq!(
        memory_rust_catalog::import_writer::apply_admitted_live_rows(
            &tx,
            INSTANCE,
            &[edit.clone()]
        )
        .unwrap()
        .updated,
        1
    );
    assert!(
        competitor
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .is_err()
    );
    assert_eq!(projection(&snapshot), before);
    tx.commit().unwrap();
    assert_eq!(projection(&snapshot), before);
    snapshot.commit().unwrap();
    oracle(&p.0.join("archive.sqlite"), &[edit]);
    assert_eq!(projection(&rs), projection(&py));
    assert_eq!(projection(&reader), projection(&py));
    assert_eq!(immutable(&rs), history);
    assert_eq!(immutable(&rs), immutable(&py));
    for db in [&rs, &py] {
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM segments WHERE content_hash=''",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            2
        );
    }
}
#[test]
fn codex_alias_resolution_matches_python_and_conflict_rolls_back_packet() {
    let (_f, mut rs) = Fixture::new();
    let (p, py) = Fixture::new();
    let seed = json!({"platform":"codex","account":"local","external_id":"synthetic-codex","models":[],"messages":[{"native_id":"mirror","native_aliases":["first"],"first_record_id":"first","sequence":1,"role":"user","text":"raw\r\n Монгол","updated_at":"2025-01-01T00:00:00Z"}]});
    let mut edit = seed.clone();
    edit["messages"][0]["native_id"] = json!("other");
    edit["messages"][0]["native_aliases"] = json!(["mirror"]);
    edit["messages"][0]["first_record_id"] = json!("mirror");
    edit["messages"][0]["text"] = json!("edited");
    edit["messages"][0]["updated_at"] = json!("2025-01-01T00:00:01Z");
    oracle(&p.0.join("archive.sqlite"), &[seed.clone(), edit.clone()]);
    assert_eq!(admitted(&mut rs, &[seed]).created, 1);
    assert_eq!(admitted(&mut rs, &[edit.clone()]).updated, 1);
    assert_eq!(projection(&rs), projection(&py));
    let before = projection(&rs);
    let mut new = edit.clone();
    new["messages"][0]["native_id"] = json!("third");
    new["messages"][0]["text"] = json!("must roll back");
    new["messages"][0]["updated_at"] = json!("2025-01-01T00:00:02Z");
    let mut conflict = edit;
    let mut duplicate = conflict["messages"][0].clone();
    duplicate["native_id"] = json!("first");
    duplicate["sequence"] = json!(2);
    conflict["messages"].as_array_mut().unwrap().push(duplicate);
    let tx = rs
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    assert!(
        memory_rust_catalog::import_writer::apply_admitted_live_rows(
            &tx,
            INSTANCE,
            &[new, conflict]
        )
        .is_err()
    );
    assert_eq!(projection(&tx), before);
    tx.commit().unwrap();
    assert_eq!(projection(&rs), before);
}
