use memory_rust_catalog::import_writer::{
    DetachedBrowserReceipt, DetachedImportError, apply_detached_browser_packet,
};
use rusqlite::{Connection, params, types::ValueRef};
use serde_json::{Value, json};

const INSTANCE: &str = "0123456789abcdef0123456789abcdef";
const WRONG: &str = "abcdef0123456789abcdef0123456789";

fn detached() -> (Fixture, Connection) {
    let path = std::env::temp_dir().join(format!(
        "memory-browser-receipt-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
    ));
    std::fs::create_dir(&path).unwrap();
    let fixture = Fixture(path);
    let conn = Connection::open(fixture.0.join("archive.sqlite")).unwrap();
    conn.execute_batch(include_str!("fixtures/import_writer_v3.sql"))
        .unwrap();
    conn.execute_batch(
        "PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF;",
    )
    .unwrap();
    (fixture, conn)
}

struct Fixture(std::path::PathBuf);
static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn set_instance(conn: &Connection) {
    conn.execute(
        "INSERT INTO settings VALUES ('archive_instance_id',?1)",
        params![json!(INSTANCE).to_string()],
    )
    .unwrap();
}

fn rows(c: &Connection) -> Value {
    json!(
        [
            "SELECT * FROM conversations ORDER BY id",
            "SELECT * FROM messages ORDER BY conversation_id, sequence",
            "SELECT * FROM checkpoints ORDER BY key",
        ]
        .into_iter()
        .map(|sql| {
            let mut stmt = c.prepare(sql).unwrap();
            let width = stmt.column_count();
            stmt.query_map([], |r| {
                Ok((0..width)
                    .map(|i| match r.get_ref(i).unwrap() {
                        ValueRef::Null => Value::Null,
                        ValueRef::Text(v) => json!(std::str::from_utf8(v).unwrap()),
                        ValueRef::Integer(v) => json!(v),
                        _ => panic!("unexpected fixture data type"),
                    })
                    .collect::<Vec<_>>())
            })
            .unwrap()
            .map(Result::unwrap)
            .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>()
    )
}

#[test]
fn wrong_or_missing_target_produces_no_receipt_or_writes() {
    let (_fixture, mut conn) = detached();
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/import_writer_oracle.json")).unwrap();
    let packet = fixture["input"].as_array().unwrap();
    let before = rows(&conn);
    assert_eq!(
        apply_detached_browser_packet(&mut conn, INSTANCE, packet),
        Err(DetachedImportError::RequiresReconciliation)
    );
    assert_eq!(rows(&conn), before);
    set_instance(&conn);
    let count = conn.total_changes();
    assert_eq!(
        apply_detached_browser_packet(&mut conn, WRONG, packet),
        Err(DetachedImportError::RequiresReconciliation)
    );
    assert_eq!(conn.total_changes(), count);
    assert_eq!(
        apply_detached_browser_packet(&mut conn, INSTANCE, packet)
            .unwrap()
            .created,
        2
    );
    assert_eq!(
        apply_detached_browser_packet(&mut conn, INSTANCE, packet)
            .unwrap()
            .unchanged,
        2
    );
}

#[test]
fn conflicting_later_browser_record_rolls_back_earlier_suffix_without_receipt() {
    let (fixture, mut conn) = detached();
    set_instance(&conn);
    let original: Value =
        serde_json::from_str(include_str!("fixtures/import_writer_oracle.json")).unwrap();
    let packet = original["input"].as_array().unwrap();
    apply_detached_browser_packet(&mut conn, INSTANCE, packet).unwrap();

    let before = std::fs::read(fixture.0.join("archive.sqlite")).unwrap();
    let changes = conn.total_changes();
    let mut revised = packet.clone();
    let messages = revised[0]["messages"].as_array_mut().unwrap();
    messages.push(json!({
        "native_id": "new-suffix", "sequence": messages.len() + 1,
        "role": "assistant", "text": "Synthetic suffix"
    }));
    revised[1]["messages"][0]["text"] = json!("Conflicting text");
    assert_eq!(
        apply_detached_browser_packet(&mut conn, INSTANCE, &revised),
        Err(DetachedImportError::RequiresReconciliation)
    );
    assert!(
        conn.total_changes() > changes,
        "earlier insert must have run"
    );
    assert_eq!(
        std::fs::read(fixture.0.join("archive.sqlite")).unwrap(),
        before
    );
}

#[test]
#[ignore = "requires Python with Memory runtime dependencies"]
fn browser_receipts_and_rows_match_python_save_packet() {
    use std::{path::Path, process::Command};

    let (_rust, mut conn) = detached();
    let (python, _python_conn) = detached();
    set_instance(&conn);
    set_instance(&_python_conn);
    drop(_python_conn);
    let core = Path::new(env!("CARGO_MANIFEST_DIR"));
    let interpreter = std::env::var_os("AI_MEMORY_IMPORT_RESUME_TEST_PYTHON")
        .expect("set AI_MEMORY_IMPORT_RESUME_TEST_PYTHON");
    let output = Command::new(interpreter)
        .arg("-c")
        .arg(
            r#"
import json, sys
from ai_memory.ingest import save_packet, _normalize_packet
from ai_memory.store import Store
from pathlib import Path
packet = {"adapter":"chatgpt-web", "source":"browser", "archive_instance_id":sys.argv[2],
          "conversations":[{"externalId":"receipt-fixture", "title":"Монгол 🦀",
                            "messages":[{"id":"one","role":"user","content":"Synthetic question"}]}]}
observations = []
with Store(Path(sys.argv[1]), existing=True) as store:
    for index in range(3):
        if index == 1:
            packet["conversations"][0]["messages"].append(
                {"id":"two","role":"assistant","content":"Synthetic answer"}
            )
        observations.append({
            "normalized": _normalize_packet(packet), "receipt": save_packet(store, packet),
            "rows": [
                [tuple(row) for row in store.connection.execute(q)]
                for q in ("SELECT * FROM conversations ORDER BY id",
                          "SELECT * FROM messages ORDER BY conversation_id, sequence",
                          "SELECT * FROM checkpoints ORDER BY key")
            ],
        })
print(json.dumps(observations))
"#,
        )
        .arg(python.0.join("archive.sqlite"))
        .arg(INSTANCE)
        .env("PYTHONPATH", core.parent().unwrap().join("src"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let evidence: Value = serde_json::from_slice(&output.stdout).unwrap();
    for case in evidence.as_array().unwrap() {
        let observed = &case["receipt"];
        let count = |key: &str| observed[key].as_u64().unwrap() as usize;
        assert_eq!(
            apply_detached_browser_packet(
                &mut conn,
                INSTANCE,
                case["normalized"].as_array().unwrap()
            ),
            Ok(DetachedBrowserReceipt {
                conversations: count("conversations"),
                created: count("created"),
                updated: count("updated"),
                unchanged: count("unchanged"),
            }),
        );
        assert_eq!(rows(&conn), case["rows"]);
    }
}
