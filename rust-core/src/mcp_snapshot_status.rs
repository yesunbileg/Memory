//! Exact ordinary memory_status only on provable offline prepublication backups.
//! The Python gateway remains authoritative for configured/mapped archives.

use memory_rust_catalog::{CatalogCounts, archive_status};
use rusqlite::Transaction;
use serde_json::{Value, json};

pub(super) const TOOL: &str = "memory_status";

pub(super) fn schema() -> Value {
    let integer = json!({"type":"integer"});
    let string = json!({"type":"string"});
    json!({
        "name":TOOL,
        "description":"Inspect ordinary Memory status for this unbound closed backup. No provider is contacted.",
        "annotations":{"readOnlyHint":true,"destructiveHint":false,"idempotentHint":true,"openWorldHint":false},
        "inputSchema":{"type":"object","properties":{},"required":[],"additionalProperties":false},
        "outputSchema":{
            "type":"object",
            "properties":{
                "notebook":{"type":"object"},
                "conversations":integer,
                "ready_conversations":integer,
                "pending_conversations":integer,
                "messages":integer,
                "sync_status":string,
                "pending_jobs":integer,
                "last_verified_remote":{"type":"object"},
                "next_actions":{"type":"array","items":string},
                "error":{
                    "type":"object","properties":{"code":string,"message":string},
                    "required":["code","message"]
                },
            },
            "required":[],
            "oneOf":[
                {"required":["notebook","messages","sync_status","last_verified_remote","next_actions"]},
                {"required":["error"]}
            ]
        },
    })
}

pub(super) fn snapshot(tx: &Transaction<'_>, counts: CatalogCounts) -> Option<Value> {
    local_status(archive_status::snapshot(tx, counts)?)
}

// Ordinary unbound status may include the importer's validated, opaque
// diagnostics. Reuse the stricter CLI diagnostic projection in the same
// pinned transaction, never a new archive or a compatibility replay.
#[cfg(target_os = "linux")]
pub(super) fn ordinary_snapshot(tx: &Transaction<'_>, counts: CatalogCounts) -> Option<Value> {
    if let Some(status) = snapshot(tx, counts) {
        return Some(status);
    }
    if counts.mapped_sources != 0 {
        return None;
    }
    let raw = archive_status::cli_pretty(tx, true).ok()?;
    let status: Value = serde_json::from_slice(&raw).ok()?;
    if status.get("notebook_configured") != Some(&Value::Bool(false))
        || status.get("google_docs").is_some()
        || status.get("import_failures")?.as_array()?.is_empty()
    {
        return None;
    }
    local_status(status)
}

pub(super) fn local_status(mut status: Value) -> Option<Value> {
    let status = status.as_object_mut()?;
    let mut actions = vec!["Configure the notebook with ai-memory init."];
    if status.get("pending_jobs")?.as_i64()? != 0
        || status.get("unassigned_messages")?.as_i64()? != 0
    {
        actions.push("Inspect local status and run sync.");
    }
    status.insert(
        "notebook".to_owned(),
        json!({"configured":false,"connected":false}),
    );
    status.insert("next_actions".to_owned(), json!(actions));
    Some(Value::Object(std::mem::take(status)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[test]
    fn all_local_history_does_not_scan_messages_for_publication_status() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(include_str!("../tests/fixtures/import_writer_v3.sql"))
            .unwrap();
        db.execute_batch(
            "INSERT INTO conversations(id,external_id,platform,account,models)
             VALUES('local','dot:fixture','chatgpt','synthetic','[]');
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<10000)
             INSERT INTO messages(id,conversation_id,native_id,sequence,role,kind,text,content_hash)
             SELECT 'm'||i,'local','n'||i,i,'user','text','fixture','digest' FROM n;",
        )
        .unwrap();
        let tx = db.transaction().unwrap();
        let counts = memory_rust_catalog::catalog_counts(&tx).unwrap();
        let callbacks = Arc::new(AtomicUsize::new(0));
        let observed = callbacks.clone();
        tx.progress_handler(
            100,
            Some(move || {
                observed.fetch_add(1, Ordering::Relaxed);
                false
            }),
        );
        let status = snapshot(&tx, counts).unwrap();
        assert_eq!(status["conversations"], 1);
        assert_eq!(status["messages"], 10000);
        assert_eq!(status["unassigned_messages"], 0);
        assert_eq!(status["pending_conversations"], 0);
        assert_eq!(status["sync_status"], "no_sources");
        let steps = callbacks.load(Ordering::Relaxed) * 100;
        assert!(
            steps < 2_000,
            "local-only status used at least {steps} VM steps"
        );
    }
}
