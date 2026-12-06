use memory_rust_catalog::import::{ImportError, prepare_normalized};
use memory_rust_catalog::import_writer::{
    DetachedImportError as Error, DetachedImportSummary as Summary, apply_detached_import,
};
use rusqlite::{Connection, OpenFlags, types::ValueRef};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

const SCHEMA: &str = include_str!("fixtures/import_writer_v3.sql");
const ORACLE: &str = include_str!("fixtures/import_writer_oracle.json");
static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Archive(PathBuf);
impl Archive {
    fn create() -> (Self, Connection) {
        let dir = loop {
            let candidate = std::env::temp_dir().join(format!(
                "memory-rust-import-writer-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&candidate) {
                Ok(()) => break candidate,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("failed creating synthetic fixture: {error}"),
            }
        };
        let a = Self(dir);
        let c = Connection::open(a.path()).unwrap();
        c.execute_batch(SCHEMA).unwrap();
        c.execute_batch(
            "PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL;",
        )
        .unwrap();
        c.busy_timeout(Duration::ZERO).unwrap();
        (a, c)
    }
    fn path(&self) -> PathBuf {
        self.0.join("detached archive.sqlite")
    }
    fn has_sidecars(&self) -> bool {
        let archive = self.path();
        ["-journal", "-wal", "-shm"].into_iter().any(|suffix| {
            let mut sidecar = archive.as_os_str().to_os_string();
            sidecar.push(suffix);
            Path::new(&sidecar).exists()
        })
    }
}
impl Drop for Archive {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn entries() -> (Vec<Value>, Value) {
    let parsed: Value = serde_json::from_str(ORACLE).unwrap();
    (
        parsed["input"].as_array().unwrap().clone(),
        parsed["expected"].clone(),
    )
}
fn rows(c: &Connection, sql: &str) -> Value {
    let mut s = c.prepare(sql).unwrap();
    let width = s.column_count();
    let r = s
        .query_map([], |r| {
            (0..width)
                .map(|i| {
                    Ok(match r.get_ref(i)? {
                        ValueRef::Null => Value::Null,
                        ValueRef::Text(x) => json!(std::str::from_utf8(x).unwrap()),
                        ValueRef::Integer(x) => json!(x),
                        _ => panic!("unexpected data type in Python parity fixture"),
                    })
                })
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .unwrap();
    json!(r.map(Result::unwrap).collect::<Vec<_>>())
}
fn dump(c: &Connection) -> Value {
    json!({
      "conversations":rows(c,"SELECT * FROM conversations ORDER BY id"),
      "messages":rows(c,"SELECT * FROM messages ORDER BY conversation_id, sequence"),
      "checkpoints":rows(c,"SELECT * FROM checkpoints ORDER BY key"),
    })
}
fn count(c: &Connection, table: &str) -> i64 {
    c.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
        .unwrap()
}

#[test]
fn commits_actual_python_v3_rows_and_replays_without_drift() {
    let (input, oracle) = entries();
    let (archive, mut c) = Archive::create();
    let settings = rows(&c, "SELECT * FROM settings ORDER BY key");
    assert_eq!(
        apply_detached_import(&mut c, &input),
        Ok(Summary {
            inserted: 2,
            exact_replays: 0,
            appended: 0,
        })
    );
    assert_eq!(dump(&c), oracle);
    let readback =
        Connection::open_with_flags(archive.path(), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    assert_eq!(dump(&readback), oracle);
    drop(readback);
    let after = fs::read(archive.path()).unwrap();
    assert_eq!(
        apply_detached_import(&mut c, &input),
        Ok(Summary {
            inserted: 0,
            exact_replays: 2,
            appended: 0,
        })
    );
    assert_eq!(fs::read(archive.path()).unwrap(), after);
    assert_eq!(dump(&c), oracle);
    assert_eq!(rows(&c, "SELECT * FROM settings ORDER BY key"), settings);
    for table in [
        "source_map",
        "sync_jobs",
        "outbound_revisions",
        "segments",
        "source_receipts",
        "registered_sources",
    ] {
        assert_eq!(count(&c, table), 0);
    }
    assert!(!archive.has_sidecars());
}

#[test]
fn first_insert_in_packet_rolls_back_on_tied_edit_or_existing_different_row() {
    let (input, _) = entries();
    let (archive, mut c) = Archive::create();
    assert_eq!(
        apply_detached_import(&mut c, &input[..1]),
        Ok(Summary {
            inserted: 1,
            exact_replays: 0,
            appended: 0,
        })
    );
    let before = dump(&c);
    let mut conflicting = input[0].clone();
    conflicting["messages"][0]["text"] = json!("tied edit");
    assert_eq!(
        apply_detached_import(&mut c, &[input[1].clone(), conflicting]),
        Err(Error::RequiresReconciliation)
    );
    assert_eq!(dump(&c), before);
    assert!(!archive.has_sidecars());
    assert_eq!(
        apply_detached_import(&mut c, &input[1..]),
        Ok(Summary {
            inserted: 1,
            exact_replays: 0,
            appended: 0,
        })
    );
}

#[test]
fn requires_preflight_for_entire_packet_and_dense_source_sequence() {
    let (input, _) = entries();
    let (_archive, mut c) = Archive::create();
    let mut bad = input[1].clone();
    bad["messages"][1]["sequence"] = json!(1);
    assert_eq!(
        apply_detached_import(&mut c, &[input[0].clone(), bad]),
        Err(Error::InvalidInput(ImportError::DuplicateSequence))
    );
    let mut bad = input[1].clone();
    bad["messages"][1]["sequence"] = json!(9);
    assert_eq!(
        apply_detached_import(&mut c, &[input[0].clone(), bad]),
        Err(Error::RequiresReconciliation)
    );
    assert_eq!(count(&c, "conversations"), 0);
    assert_eq!(count(&c, "checkpoints"), 0);
}

#[test]
fn refuses_live_published_untrusted_and_wrong_schema_connections() {
    let (input, _) = entries();
    let (archive, mut c) = Archive::create();
    let mut readonly =
        Connection::open_with_flags(archive.path(), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    assert_eq!(
        apply_detached_import(&mut readonly, &input),
        Err(Error::OwnerRequired)
    );
    drop(readonly);
    c.execute_batch("BEGIN;").unwrap();
    assert_eq!(
        apply_detached_import(&mut c, &input),
        Err(Error::OwnerRequired)
    );
    c.execute_batch("ROLLBACK; PRAGMA trusted_schema=ON;")
        .unwrap();
    assert_eq!(
        apply_detached_import(&mut c, &input),
        Err(Error::OwnerRequired)
    );
    c.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA user_version=2;")
        .unwrap();
    assert_eq!(
        apply_detached_import(&mut c, &input),
        Err(Error::UnsupportedArchive)
    );
    c.execute_batch(
        "PRAGMA user_version=3; INSERT INTO settings VALUES('notebook_id','\"fixture\"');",
    )
    .unwrap();
    assert_eq!(
        apply_detached_import(&mut c, &input),
        Err(Error::UnsupportedState)
    );
    c.execute_batch("DELETE FROM settings WHERE key='notebook_id'; INSERT INTO segments(id,state,created_at) VALUES('r','retired','2026');").unwrap();
    assert_eq!(
        apply_detached_import(&mut c, &input),
        Err(Error::UnsupportedState)
    );
    c.execute_batch("DELETE FROM segments; PRAGMA journal_mode=WAL;")
        .unwrap();
    assert_eq!(
        apply_detached_import(&mut c, &input),
        Err(Error::OwnerRequired)
    );
    assert_eq!(count(&c, "conversations"), 0);
}

#[test]
fn refuses_disabled_docs_publication_schema_without_touching_archive() {
    let (input, _) = entries();
    for ddl in [
        "CREATE TABLE google_docs_parts (
            segment_id TEXT NOT NULL REFERENCES segments(id), part INTEGER NOT NULL,
            document_id TEXT UNIQUE, source_id TEXT UNIQUE,
            creating INTEGER NOT NULL DEFAULT 0, linking INTEGER NOT NULL DEFAULT 0,
            written_hash TEXT, indexed_hash TEXT, PRIMARY KEY(segment_id, part));",
        "CREATE TABLE google_docs_publications (
            segment_id TEXT PRIMARY KEY REFERENCES segments(id),
            ready_revision INTEGER, updating INTEGER NOT NULL DEFAULT 0,
            part_count INTEGER NOT NULL DEFAULT 0);",
    ] {
        let (archive, mut db) = Archive::create();
        // Docs backing schema may outlive its settings and all segments.
        // Match the Python copy admission check even for an empty Docs table.
        db.execute_batch(ddl).unwrap();
        let before = fs::read(archive.path()).unwrap();
        assert_eq!(
            apply_detached_import(&mut db, &input),
            Err(Error::UnsupportedState)
        );
        assert_eq!(fs::read(archive.path()).unwrap(), before);
        assert_eq!(count(&db, "conversations"), 0);
        assert!(!archive.has_sidecars());
    }
}

#[test]
fn competing_owner_and_unconfirmed_commit_do_not_report_success() {
    let (input, _) = entries();
    let (archive, mut c) = Archive::create();
    let other = Connection::open(archive.path()).unwrap();
    other.execute_batch("BEGIN IMMEDIATE;").unwrap();
    assert_eq!(apply_detached_import(&mut c, &input), Err(Error::Busy));
    other
        .execute_batch("ROLLBACK; BEGIN; SELECT count(*) FROM main.conversations;")
        .unwrap();
    assert_eq!(
        apply_detached_import(&mut c, &input),
        Err(Error::CommitUnconfirmed)
    );
    other.execute_batch("ROLLBACK;").unwrap();
    assert_eq!(count(&c, "conversations"), 0);
    assert_eq!(count(&c, "checkpoints"), 0);
    assert!(!archive.has_sidecars());
    assert!(apply_detached_import(&mut c, &input).is_ok());
}

#[test]
fn does_not_overwrite_dangling_version_checkpoint() {
    let (input, _) = entries();
    let (_archive, mut c) = Archive::create();
    let prepared = prepare_normalized(&input[1]).unwrap();
    let id = format!("message-version:{}", prepared.messages[1].id);
    c.execute(
        "INSERT INTO checkpoints VALUES (?1,'unknown old clock')",
        [id],
    )
    .unwrap();
    assert_eq!(
        apply_detached_import(&mut c, &input),
        Err(Error::RequiresReconciliation)
    );
    assert_eq!(count(&c, "conversations"), 0);
    assert_eq!(count(&c, "checkpoints"), 1);
}

#[test]
fn failed_later_record_rolls_back_appended_turn_revision_and_checkpoint() {
    check_append_rollback(false);
}

#[test]
fn failed_later_record_rolls_back_newer_conversation_and_fallback_clocks() {
    check_append_rollback(true);
}

fn check_append_rollback(advance_clock: bool) {
    let (input, _) = entries();
    let (archive, mut c) = Archive::create();
    apply_detached_import(&mut c, &input).unwrap();
    let original = dump(&c);
    let original_bytes = fs::read(archive.path()).unwrap();
    let mut extended = input[0].clone();
    if advance_clock {
        extended["updated_at"] = json!("2024-12-31T20:00:10.001-04:00");
    }
    let messages = extended["messages"].as_array_mut().unwrap();
    let sequence = messages.len() + 1;
    messages.push(json!({
        "native_id": "append/new-turn",
        "sequence": sequence,
        "role": "user",
        "text": "Synthetic exact suffix",
        "updated_at": "2025-01-01T00:01:00.000Z"
    }));
    let mut conflict = input[1].clone();
    conflict["messages"][0]["text"] = json!("unresolved competing snapshot");
    let writes = c.total_changes();
    assert_eq!(
        apply_detached_import(&mut c, &[extended.clone(), conflict]),
        Err(Error::RequiresReconciliation)
    );
    // Suffix, new version, and revision, plus two previously inherited clocks.
    assert_eq!(
        c.total_changes() - writes,
        if advance_clock { 5 } else { 3 }
    );
    assert_eq!(dump(&c), original);
    assert_eq!(fs::read(archive.path()).unwrap(), original_bytes);
    assert!(!archive.has_sidecars());

    drop(c);
    let mut reopened = Connection::open(archive.path()).unwrap();
    reopened
        .execute_batch(
            "PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL;",
        )
        .unwrap();
    assert_eq!(dump(&reopened), original);
    assert_eq!(
        apply_detached_import(&mut reopened, &[extended.clone()]),
        Ok(Summary {
            inserted: 0,
            exact_replays: 0,
            appended: 1,
        })
    );
    assert_eq!(
        count(&reopened, "checkpoints"),
        original["checkpoints"].as_array().unwrap().len() as i64 + 1
    );
    assert_eq!(
        count(&reopened, "messages"),
        original["messages"].as_array().unwrap().len() as i64 + 1
    );
    let key = prepare_normalized(&extended).unwrap().id;
    let clock: String = reopened
        .query_row(
            "SELECT updated_at FROM conversations WHERE id=?1",
            [key],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(clock, extended["updated_at"].as_str().unwrap());
    assert!(!archive.has_sidecars());
}

#[test]
fn distant_one_microsecond_advance_is_not_rounded_into_a_tie() {
    let (input, _) = entries();
    let (_archive, mut db) = Archive::create();
    let mut base = input[0].clone();
    base["updated_at"] = json!("9999-01-01T00:00:00.000000Z");
    apply_detached_import(&mut db, &[base.clone()]).unwrap();

    let mut later = base;
    later["updated_at"] = json!("9998-12-31T20:00:00.000001-04:00");
    let messages = later["messages"].as_array_mut().unwrap();
    let sequence = messages.len() + 1;
    messages.push(json!({
        "native_id": "append/microsecond",
        "sequence": sequence,
        "role": "assistant",
        "text": "Synthetic one-microsecond advance"
    }));
    assert_eq!(
        apply_detached_import(&mut db, &[later.clone()])
            .unwrap()
            .appended,
        1
    );
    assert_eq!(
        apply_detached_import(&mut db, &[later])
            .unwrap()
            .exact_replays,
        1
    );
}

#[test]
fn first_aware_clock_can_advance_an_undated_exact_suffix() {
    let (input, _) = entries();
    let (archive, mut db) = Archive::create();
    let mut base = input[0].clone();
    base["updated_at"] = Value::Null;
    for message in base["messages"].as_array_mut().unwrap() {
        message["updated_at"] = Value::Null;
        message["timestamp"] = Value::Null;
    }
    apply_detached_import(&mut db, &[base.clone()]).unwrap();
    let original = dump(&db);
    let original_bytes = fs::read(archive.path()).unwrap();
    let mut advanced = base;
    advanced["updated_at"] = json!("2025-02-01T12:00:00Z");
    assert_eq!(
        apply_detached_import(&mut db, &[advanced.clone()]),
        Err(Error::RequiresReconciliation)
    );
    let messages = advanced["messages"].as_array_mut().unwrap();
    messages.push(json!({
        "native_id":"first-clock-suffix", "sequence":messages.len()+1,
        "role":"assistant", "text":"Synthetic suffix begins dated history."
    }));
    let other = input[1].clone();
    let other_id = prepare_normalized(&other).unwrap().messages[0].id.clone();
    db.execute(
        "INSERT INTO checkpoints VALUES(?1, 'unrelated stale witness')",
        [format!("message-version:{other_id}")],
    )
    .unwrap();
    let before_failed_packet = fs::read(archive.path()).unwrap();
    let writes = db.total_changes();
    assert_eq!(
        apply_detached_import(&mut db, &[advanced.clone(), other]),
        Err(Error::RequiresReconciliation)
    );
    assert!(
        db.total_changes() > writes,
        "first record must exercise rollback"
    );
    assert_eq!(fs::read(archive.path()).unwrap(), before_failed_packet);
    assert_ne!(before_failed_packet, original_bytes);
    assert_eq!(dump(&db)["messages"], original["messages"]);
    assert!(!archive.has_sidecars());

    drop(db);
    let mut db = Connection::open(archive.path()).unwrap();
    db.execute_batch("PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL;")
        .unwrap();
    assert_eq!(
        apply_detached_import(&mut db, &[advanced.clone()])
            .unwrap()
            .appended,
        1
    );
    let after = dump(&db);
    assert_eq!(
        rows(&db, "SELECT revision FROM conversations"),
        json!([[2]])
    );
    assert_eq!(
        after["messages"].as_array().unwrap().len(),
        original["messages"].as_array().unwrap().len() + 1
    );
    for turn in prepare_normalized(&advanced).unwrap().messages {
        assert_eq!(
            db.query_row(
                "SELECT value FROM checkpoints WHERE key=?1",
                [format!("message-version:{}", turn.id)],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "2025-02-01T12:00:00Z"
        );
    }
    assert_eq!(
        apply_detached_import(&mut db, &[advanced])
            .unwrap()
            .exact_replays,
        1
    );
    assert_eq!(dump(&db), after);
    assert!(!archive.has_sidecars());
}

#[test]
fn first_aware_clock_does_not_infer_a_competing_prefix_clock() {
    let (input, _) = entries();
    for known_clock in ["timestamp", "updated_at"] {
        let (archive, mut db) = Archive::create();
        let mut base = input[0].clone();
        base["updated_at"] = Value::Null;
        for message in base["messages"].as_array_mut().unwrap() {
            message["updated_at"] = Value::Null;
            message["timestamp"] = Value::Null;
        }
        // The retained message has separate January evidence even though the
        // conversation itself was undated. The new fallback cannot guess it away.
        base["messages"][0][known_clock] = json!("2025-01-01T00:00:00Z");
        apply_detached_import(&mut db, &[base.clone()]).unwrap();
        let original = fs::read(archive.path()).unwrap();
        let mut advanced = base;
        advanced["updated_at"] = json!("2025-02-01T12:00:00Z");
        advanced["messages"][0]["updated_at"] = Value::Null;
        let messages = advanced["messages"].as_array_mut().unwrap();
        messages.push(json!({
            "native_id":"first-clock-suffix", "sequence":messages.len()+1,
            "role":"assistant", "text":"Synthetic suffix cannot erase a competing clock."
        }));
        assert_eq!(
            apply_detached_import(&mut db, &[advanced]),
            Err(Error::RequiresReconciliation)
        );
        assert_eq!(fs::read(archive.path()).unwrap(), original);
        assert!(!archive.has_sidecars());
    }
}

#[test]
fn legacy_missing_version_replay_restores_only_proven_checkpoints() {
    let (input, oracle) = entries();
    let (archive, mut db) = Archive::create();
    apply_detached_import(&mut db, &input).unwrap();

    let turn = prepare_normalized(&input[0]).unwrap().messages[0]
        .id
        .clone();
    let key = format!("message-version:{turn}");
    let original: String = db
        .query_row("SELECT value FROM checkpoints WHERE key=?1", [&key], |r| {
            r.get(0)
        })
        .unwrap();
    let inherited = input[0]["updated_at"].as_str().unwrap();
    assert_eq!(original, inherited);
    db.execute("DELETE FROM checkpoints WHERE key=?1", [&key])
        .unwrap();

    let before = fs::read(archive.path()).unwrap();
    let writes_before = db.total_changes();
    let mut conflicting = input[1].clone();
    conflicting["messages"][0]["text"] = json!("Conflicting later record");
    assert_eq!(
        apply_detached_import(&mut db, &[input[0].clone(), conflicting]),
        Err(Error::RequiresReconciliation)
    );
    assert!(
        db.total_changes() > writes_before,
        "repair must exercise rollback"
    );
    assert_eq!(fs::read(archive.path()).unwrap(), before);

    drop(db);
    let mut db = Connection::open(archive.path()).unwrap();
    db.execute_batch("PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL;")
        .unwrap();
    assert_eq!(
        apply_detached_import(&mut db, &input)
            .unwrap()
            .exact_replays,
        2
    );
    assert_eq!(dump(&db), oracle);
    let repaired = fs::read(archive.path()).unwrap();
    assert_eq!(
        apply_detached_import(&mut db, &input)
            .unwrap()
            .exact_replays,
        2
    );
    assert_eq!(fs::read(archive.path()).unwrap(), repaired);
    assert!(!archive.has_sidecars());
}

#[test]
fn legacy_checkpoint_repair_uses_retained_timestamp_and_refuses_new_clock() {
    let (input, _) = entries();
    let (archive, mut db) = Archive::create();
    let mut original = input[0].clone();
    original["updated_at"] = Value::Null;
    apply_detached_import(&mut db, &[original.clone()]).unwrap();
    let oracle = dump(&db);
    let turn = prepare_normalized(&original).unwrap().messages[0]
        .id
        .clone();
    db.execute(
        "DELETE FROM checkpoints WHERE key=?1",
        [format!("message-version:{turn}")],
    )
    .unwrap();
    let before = fs::read(archive.path()).unwrap();
    let mut uncertain = original.clone();
    uncertain["messages"][0]["updated_at"] = json!("2025-02-01T00:00:00Z");
    assert_eq!(
        apply_detached_import(&mut db, &[uncertain]),
        Err(Error::RequiresReconciliation)
    );
    assert_eq!(fs::read(archive.path()).unwrap(), before);
    assert_eq!(
        apply_detached_import(&mut db, &[original])
            .unwrap()
            .exact_replays,
        1
    );
    assert_eq!(dump(&db), oracle);
}
