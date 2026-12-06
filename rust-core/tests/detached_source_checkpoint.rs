use memory_rust_catalog::import::prepare_normalized;
use memory_rust_catalog::import_writer::{
    DetachedImportError, DetachedOpenCodeCheckpoint, apply_detached_opencode_source,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::path::Path;

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const C: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
const ACCOUNT: &str = "local";
const SOURCE: &str = "/synthetic/Монгол 🦀/opencode.db";
const KEY: &str = "opencode:local:/synthetic/Монгол 🦀/opencode.db";

fn change<'a>(expected: Option<&'a str>, fingerprint: &'a str) -> DetachedOpenCodeCheckpoint<'a> {
    DetachedOpenCodeCheckpoint {
        account: ACCOUNT,
        selected_path: Path::new(SOURCE),
        expected,
        fingerprint,
    }
}

fn records() -> Vec<Value> {
    let oracle: Value =
        serde_json::from_str(include_str!("fixtures/import_writer_oracle.json")).unwrap();
    let mut records = oracle["input"].as_array().unwrap().clone();
    for record in &mut records {
        record["platform"] = json!("opencode");
        record["account"] = json!(ACCOUNT);
    }
    records
}

fn connect(path: &Path) -> Connection {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF;",
    )
    .unwrap();
    conn
}

fn fingerprint(conn: &Connection) -> Option<String> {
    conn.query_row("SELECT value FROM checkpoints WHERE key=?1", [KEY], |r| {
        r.get(0)
    })
    .optional()
    .unwrap()
}

#[test]
fn archive_checkpoint_and_suffix_commit_or_rollback_together() {
    let dir = std::env::temp_dir().join(format!(
        "memory-opencode-source-checkpoint-{}",
        std::process::id()
    ));
    std::fs::create_dir(&dir).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(dir.clone());
    let path = dir.join("detached.sqlite");
    let mut conn = connect(&path);
    conn.execute_batch(include_str!("fixtures/import_writer_v3.sql"))
        .unwrap();
    let records = records();
    let before = prepare_normalized(&records[0]).unwrap();
    assert_eq!(
        apply_detached_opencode_source(&mut conn, &records, change(None, A))
            .unwrap()
            .unwrap()
            .inserted,
        2
    );
    let original = std::fs::read(&path).unwrap();

    let mut extended = records[0].clone();
    let messages = extended["messages"].as_array_mut().unwrap();
    messages.push(json!({
        "native_id": "append/new-turn", "sequence": messages.len()+1, "role": "user",
        "text": "Synthetic exact suffix", "timestamp": "2025-01-01T00:00:08.000Z"
    }));
    let mut conflict = records[1].clone();
    conflict["messages"][0]["text"] = json!("conflict in later record");
    let total = conn.total_changes();
    assert_eq!(
        apply_detached_opencode_source(
            &mut conn,
            &[extended.clone(), conflict],
            change(Some(A), B)
        ),
        Err(DetachedImportError::RequiresReconciliation)
    );
    assert!(
        conn.total_changes() > total,
        "must exercise rollback after writes"
    );
    assert_eq!(fingerprint(&conn).as_deref(), Some(A));
    assert_eq!(std::fs::read(&path).unwrap(), original);

    assert_eq!(
        apply_detached_opencode_source(
            &mut conn,
            std::slice::from_ref(&extended),
            change(Some(A), B),
        )
        .unwrap()
        .unwrap()
        .appended,
        1
    );
    drop(conn);
    let mut conn = connect(&path);
    let expected = prepare_normalized(&extended).unwrap();
    let clocks: (i64, String, String) = conn
        .query_row(
            "SELECT revision, created_at, updated_at FROM conversations WHERE id=?1",
            [&expected.id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        clocks,
        (
            2,
            before.created_at.unwrap().into(),
            before.updated_at.unwrap().into()
        )
    );
    let mut query = conn.prepare(
        "SELECT id, sequence, timestamp FROM messages WHERE conversation_id=?1 ORDER BY sequence"
    ).unwrap();
    let rows: Vec<(String, i64, Option<String>)> = query
        .query_map([&expected.id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        rows,
        expected
            .messages
            .iter()
            .map(|m| (m.id.clone(), m.sequence, m.timestamp.map(str::to_owned)))
            .collect::<Vec<_>>()
    );
    drop(query);

    let committed = std::fs::read(&path).unwrap();
    assert_eq!(fingerprint(&conn).as_deref(), Some(B));
    assert_eq!(
        apply_detached_opencode_source(&mut conn, &[extended], change(Some(A), B)),
        Ok(None)
    );
    assert_eq!(
        apply_detached_opencode_source(&mut conn, &[], change(Some(A), C)),
        Err(DetachedImportError::RequiresReconciliation)
    );
    assert_eq!(std::fs::read(&path).unwrap(), committed);

    conn.execute(
        "UPDATE checkpoints SET value=?1 WHERE key=?2",
        params![B.as_bytes(), KEY],
    )
    .unwrap();
    assert_eq!(
        apply_detached_opencode_source(&mut conn, &[], change(Some(B), C)),
        Err(DetachedImportError::RequiresReconciliation)
    );
}
