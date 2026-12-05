//! Synthetic parity for the complete borrowed-transaction show projection.

use memory_rust_catalog::show::{live_show, live_show_pretty};
use rusqlite::{Connection, OpenFlags, params_from_iter, types::Value as SqlValue};
use serde_json::Value;
use std::{
    env, fs,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

const SCHEMA: &str = include_str!("fixtures/import_writer_v3.sql");
const ORACLE: &str = include_str!("fixtures/live_show_python_oracle.json");
static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Fixture {
    dir: PathBuf,
    oracle: Value,
}

impl Fixture {
    fn open() -> (Self, Connection) {
        let dir = loop {
            let candidate = env::temp_dir().join(format!(
                "memory-test-live-show-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            match fs::create_dir(&candidate) {
                Ok(()) => break candidate,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("could not create synthetic fixture: {e}"),
            }
        };
        let fixture = Self {
            dir,
            oracle: serde_json::from_str(ORACLE).unwrap(),
        };
        let db = Connection::open(fixture.path()).unwrap();
        db.execute_batch(SCHEMA).unwrap();
        db.execute_batch(
            "ALTER TABLE conversations ADD COLUMN synthetic_annotation TEXT;
             ALTER TABLE messages ADD COLUMN synthetic_rank INTEGER;",
        )
        .unwrap();
        for name in ["conversations", "messages", "checkpoints"] {
            for row in fixture.oracle["tables"][name].as_array().unwrap() {
                let values = row.as_object().unwrap();
                let columns: Vec<_> = values.keys().map(String::as_str).collect();
                let binds = vec!["?"; columns.len()].join(",");
                db.execute(
                    &format!(
                        "INSERT INTO {name} ({}) VALUES ({binds})",
                        columns.join(",")
                    ),
                    params_from_iter(columns.iter().map(|key| match &values[*key] {
                        Value::Null => SqlValue::Null,
                        Value::String(s) => SqlValue::Text(s.clone()),
                        Value::Number(n) => SqlValue::Integer(n.as_i64().unwrap()),
                        _ => panic!("fixture does not include JSON directly in SQLite"),
                    })),
                )
                .unwrap();
            }
        }
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
            .unwrap();
        (fixture, db)
    }

    fn path(&self) -> PathBuf {
        self.dir.join("synthetic-show.sqlite")
    }

    fn reader(&self) -> Connection {
        let connection =
            Connection::open_with_flags(self.path(), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        connection
            .execute_batch("PRAGMA trusted_schema=OFF;")
            .unwrap();
        connection
    }

    fn id(&self, key: &str) -> &str {
        self.oracle[key].as_str().unwrap()
    }

    fn expected(&self, key: &str) -> &Value {
        &self.oracle["expected"][self.id(key)]
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn pin(tx: &rusqlite::Transaction<'_>) {
    tx.query_row("SELECT count(*) FROM main.conversations", [], |r| {
        r.get::<_, i64>(0)
    })
    .unwrap();
}

#[test]
fn pinned_full_projection_matches_actual_python_oracle_for_messages_conflicts_and_empty() {
    let (fixture, _writer) = Fixture::open();
    let mut reader = fixture.reader();
    let pinned = reader.transaction().unwrap();
    assert_eq!(
        live_show(&pinned, fixture.id("first")),
        Err("snapshot_not_pinned")
    );
    pin(&pinned);
    assert_eq!(
        live_show(&pinned, fixture.id("first")).unwrap(),
        *fixture.expected("first")
    );
    assert_eq!(
        live_show(&pinned, fixture.id("other")).unwrap(),
        *fixture.expected("other")
    );
    assert_eq!(live_show(&pinned, "synthetic-missing"), Err("chat_missing"));
    assert!(!pinned.is_autocommit());
}

#[test]
fn concurrent_wal_commit_cannot_change_messages_or_conflicts_in_pinned_show() {
    let (fixture, mut writer) = Fixture::open();
    let mut reader = fixture.reader();
    let pinned = reader.transaction().unwrap();
    pin(&pinned);
    let id = fixture.id("first");
    let update = writer.transaction().unwrap();
    update
        .execute(
            "UPDATE conversations SET title='synthetic new title' WHERE id=?1",
            [id],
        )
        .unwrap();
    update
        .execute(
            "UPDATE messages SET text='synthetic new body' WHERE conversation_id=?1 AND sequence=1",
            [id],
        )
        .unwrap();
    update
        .execute(
            "INSERT INTO checkpoints VALUES (?1,?2)",
            rusqlite::params![
                format!("capture-conflict:{id}:z"),
                serde_json::json!({"title": "synthetic concurrent alternate"}).to_string(),
            ],
        )
        .unwrap();
    update.commit().unwrap();
    assert_eq!(live_show(&pinned, id).unwrap(), *fixture.expected("first"));
    pinned.commit().unwrap();
    let current = reader.transaction().unwrap();
    pin(&current);
    let visible = live_show(&current, id).unwrap();
    assert_eq!(visible["title"], "synthetic new title");
    assert_eq!(visible["messages"][0]["text"], "synthetic new body");
    assert_eq!(visible["snapshot_conflicts"].as_array().unwrap().len(), 3);
}

#[test]
fn unsafe_owner_oversized_values_and_lossy_stored_json_fail_closed() {
    let (fixture, mut writer) = Fixture::open();
    writer.execute_batch("PRAGMA trusted_schema=OFF;").unwrap();
    let id = fixture.id("first");
    let writable = writer.transaction().unwrap();
    pin(&writable);
    assert_eq!(live_show(&writable, id), Err("readonly_owner_required"));
    writable.rollback().unwrap();

    let mut untrusted =
        Connection::open_with_flags(fixture.path(), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let tx = untrusted.transaction().unwrap();
    pin(&tx);
    assert_eq!(live_show(&tx, id), Err("unsafe_owner_settings"));
    tx.rollback().unwrap();

    writer
        .execute(
            "UPDATE conversations SET models='[184467440737095516160]' WHERE id=?1",
            [id],
        )
        .unwrap();
    let mut reader = fixture.reader();
    let tx = reader.transaction().unwrap();
    pin(&tx);
    assert_eq!(live_show(&tx, id), Err("unsupported_show_value"));
    tx.rollback().unwrap();
    writer
        .execute("UPDATE conversations SET models='[]' WHERE id=?1", [id])
        .unwrap();
    // Each NUL consumes six encoded bytes. Bound wire size separately from raw input.
    writer
        .execute(
            "UPDATE messages SET text=?1 WHERE conversation_id=?2 AND sequence=1",
            rusqlite::params!["\0".repeat(3 * 1024 * 1024), id],
        )
        .unwrap();
    let tx = reader.transaction().unwrap();
    pin(&tx);
    assert_eq!(live_show(&tx, id), Err("show_too_large"));
    assert_eq!(live_show_pretty(&tx, id), Err("show_too_large"));
}

#[test]
fn row_limits_fail_the_whole_response_instead_of_returning_a_partial_page() {
    let (fixture, writer) = Fixture::open();
    let id = fixture.id("other");
    writer
        .execute(
            "WITH RECURSIVE ids(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM ids WHERE i<257)
         INSERT INTO checkpoints SELECT ?1 || i, '{}' FROM ids",
            [format!("capture-conflict:{id}:")],
        )
        .unwrap();
    let mut reader = fixture.reader();
    let tx = reader.transaction().unwrap();
    pin(&tx);
    assert_eq!(live_show(&tx, id), Err("show_too_large"));
    tx.rollback().unwrap();

    writer
        .execute(
            "DELETE FROM checkpoints WHERE key LIKE ?1",
            [format!("capture-conflict:{id}:%")],
        )
        .unwrap();
    writer.execute(
        "WITH RECURSIVE ids(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM ids WHERE i<25001)
         INSERT INTO messages(id,conversation_id,native_id,sequence,role,kind,text,content_hash)
         SELECT 'synthetic-row-'||i, ?1, 'synthetic-native-'||i, i, 'user', 'text', 'x', 'x' FROM ids",
        [id],
    ).unwrap();
    let tx = reader.transaction().unwrap();
    pin(&tx);
    assert_eq!(live_show(&tx, id), Err("show_too_large"));
}
