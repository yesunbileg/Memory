//! Synthetic ordinary browser capture: one verified Dot room, no publication.
#![cfg(target_os = "linux")]

use memory_rust_catalog::{
    browser_capture_normalize::normalize_direct_dot_capture,
    import_writer::{OrdinaryBrowserError, apply_ordinary_local_browser_packet},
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
                "memory-ordinary-dot-configured-{}-{}",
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

fn packet() -> Value {
    let room = format!("{}~{}", "b".repeat(64), "c".repeat(32));
    json!({
        "adapter":"dot-web", "source":"dot-web", "archive_instance_id":INSTANCE,
        "conversations":[{
            "externalId":format!("dot:{room}"), "title":"Synthetic room", "provider":"openai",
            "metadata":{"url":format!("https://chatgpt.com/dots/{room}"),
                "accountId":"synthetic-account", "capturePrincipal":["synthetic-user","synthetic-account"]},
            "messages":[{"role":"user","content":"synthetic question","createdAt":1,
                "metadata":{"id":"message-a"}}]
        }]
    })
}

fn normalize(packet: &Value) -> Option<Vec<Value>> {
    normalize_direct_dot_capture(&serde_json::to_vec(packet).unwrap())
}

fn settings(db: &Connection) -> Vec<(String, String)> {
    let mut query = db
        .prepare("SELECT key,value FROM settings ORDER BY key")
        .unwrap();
    let rows = query
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap();
    rows.collect::<rusqlite::Result<Vec<_>>>().unwrap()
}

fn counts(db: &Connection) -> (i64, i64, i64) {
    db.query_row(
        "SELECT (SELECT count(*) FROM conversations),
                (SELECT count(*) FROM messages),
                (SELECT count(*) FROM checkpoints)",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .unwrap()
}

fn assert_no_publication(db: &Connection) {
    for table in [
        "segments",
        "segment_messages",
        "segment_metadata",
        "segment_parents",
        "source_map",
        "sync_jobs",
        "source_receipts",
        "registered_sources",
        "outbound_revisions",
        "legacy_job_snapshots",
    ] {
        let n: i64 = db
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0, "unexpected state in {table}");
    }
}

#[test]
fn configured_dot_insert_replay_append_are_local_only() {
    let (_fixture, mut db) = Fixture::new();
    let before = settings(&db);
    let mut wire = packet();
    let rows = normalize(&wire).unwrap();
    let receipt = apply_ordinary_local_browser_packet(&mut db, INSTANCE, &rows, || Ok(()))
        .unwrap()
        .expect("qualified Dot room must not select compatibility");
    assert_eq!(
        (
            receipt.conversations,
            receipt.created,
            receipt.updated,
            receipt.unchanged
        ),
        (1, 1, 0, 0)
    );
    let original = counts(&db);
    let replay = apply_ordinary_local_browser_packet(&mut db, INSTANCE, &rows, || Ok(()))
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            replay.conversations,
            replay.created,
            replay.updated,
            replay.unchanged
        ),
        (1, 0, 0, 1)
    );
    assert_eq!(counts(&db), original);
    wire["conversations"][0]["messages"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "role":"assistant", "content":"synthetic answer", "createdAt":2,
            "metadata":{"id":"message-b"}
        }));
    let appended = normalize(&wire).unwrap();
    let receipt = apply_ordinary_local_browser_packet(&mut db, INSTANCE, &appended, || Ok(()))
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            receipt.conversations,
            receipt.created,
            receipt.updated,
            receipt.unchanged
        ),
        (1, 0, 1, 0)
    );
    assert_eq!((counts(&db).0, counts(&db).1), (1, 2));
    let actual: (String, String, String) = db
        .query_row(
            "SELECT platform,account,external_id FROM conversations",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(actual.0, "chatgpt");
    assert_eq!(actual.1, rows[0]["account"].as_str().unwrap());
    assert_eq!(actual.2, rows[0]["external_id"].as_str().unwrap());
    assert_eq!(settings(&db), before);
    assert_no_publication(&db);
}

#[test]
fn configured_dot_retains_principal_archive_and_batch_fences() {
    let (_fixture, mut db) = Fixture::new();
    let before = settings(&db);
    let wire = packet();
    let rows = normalize(&wire).unwrap();
    let mut forged = wire.clone();
    forged["conversations"][0]["metadata"]["capturePrincipal"][1] = json!("another-account");
    assert!(normalize(&forged).is_none());
    let mut ambiguous = wire.clone();
    ambiguous["conversations"][0]["messages"][0]["metadata"]["id"] = json!("record:1");
    assert!(normalize(&ambiguous).is_none());
    let mut hidden = wire.clone();
    hidden["conversations"][0]["messages"][0]["metadata"]["visibility"] = json!("hidden");
    assert!(normalize(&hidden).is_none());
    assert_eq!(
        apply_ordinary_local_browser_packet(&mut db, &"d".repeat(32), &rows, || Ok(())),
        Err(OrdinaryBrowserError::ArchiveChanged)
    );
    // The direct parser may normalize multiple valid rooms; configured
    // publication admission remains one room per transaction.
    let mut multi = wire.clone();
    let mut second = multi["conversations"][0].clone();
    let room = format!("{}~{}", "e".repeat(64), "f".repeat(32));
    second["externalId"] = json!(format!("dot:{room}"));
    second["metadata"]["url"] = json!(format!("https://chatgpt.com/dots/{room}"));
    multi["conversations"].as_array_mut().unwrap().push(second);
    let multiple = normalize(&multi).unwrap();
    assert!(
        apply_ordinary_local_browser_packet(&mut db, INSTANCE, &multiple, || Ok(()))
            .unwrap()
            .is_none()
    );
    assert_eq!(counts(&db), (0, 0, 0));
    assert_eq!(settings(&db), before);
    assert_no_publication(&db);
}

#[test]
fn configured_dot_declines_enabled_publication_or_existing_provider_effects() {
    let (_fixture, mut db) = Fixture::new();
    let rows = normalize(&packet()).unwrap();
    db.execute(
        "UPDATE settings SET value='true' WHERE key='tui_auto_sync'",
        [],
    )
    .unwrap();
    let before = settings(&db);
    assert!(
        apply_ordinary_local_browser_packet(&mut db, INSTANCE, &rows, || Ok(()))
            .unwrap()
            .is_none()
    );
    assert_eq!(counts(&db), (0, 0, 0));
    assert_eq!(settings(&db), before);
    db.execute(
        "UPDATE settings SET value='false' WHERE key='tui_auto_sync'",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO registered_sources(source_id) VALUES ('synthetic-existing-source')",
        [],
    )
    .unwrap();
    let before = settings(&db);
    assert!(
        apply_ordinary_local_browser_packet(&mut db, INSTANCE, &rows, || Ok(()))
            .unwrap()
            .is_none()
    );
    assert_eq!(counts(&db), (0, 0, 0));
    assert_eq!(settings(&db), before);
    assert_eq!(
        db.query_row("SELECT source_id FROM registered_sources", [], |r| r
            .get::<_, String>(0))
            .unwrap(),
        "synthetic-existing-source"
    );
}
