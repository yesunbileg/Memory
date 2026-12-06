//! Exact ordinary memory_status only on provable offline prepublication backups.
//! The Python gateway remains authoritative for configured/mapped archives.

use crate::source_eligibility::{optional_setting, truthy};
use memory_rust_catalog::CatalogCounts;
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

// This intentionally mirrors diagnostics.SAFE_FAILURES. The official SDK
// differential fixture exercises every Python code and an unknown value.
const SAFE_FAILURES: &[&str] = &[
    "auth_required",
    "rate_limited",
    "processing_failed",
    "not_ready",
    "timeout",
    "network_error",
    "upload_registration_unavailable",
    "upload_registration_failed",
    "notebooklm_error",
    "failed_source_cleanup",
    "SensitiveData",
    "SnapshotError",
    "outbound_snapshot_conflict",
    "UploadUncertain",
    "remote_missing",
    "SourceQuota",
    "ConnectionError",
    "TimeoutError",
    "CapacityError",
    "docs_web_unavailable",
    "docs_web_brave_required",
    "docs_web_auth_required",
    "docs_web_uncertain",
    "docs_web_reconciliation_required",
    "docs_web_not_sent",
    "docs_web_conflict",
    "docs_web_create_uncertain",
    "docs_web_title_unconfirmed",
    "docs_web_link_uncertain",
];
const MAX_SYNC_ERRORS: usize = 128;

fn safe_failure(reason: Option<&str>) -> &'static str {
    SAFE_FAILURES
        .iter()
        .copied()
        .find(|code| Some(*code) == reason)
        .unwrap_or("operation_failed")
}

fn sync_preflight_errors(tx: &Transaction<'_>) -> Option<Vec<Value>> {
    let Some(setting) = optional_setting(tx, "sync_preflight_errors")? else {
        return Some(Vec::new());
    };
    let items = setting.as_array()?;
    if items.len() > MAX_SYNC_ERRORS {
        return None;
    }
    let mut output = Vec::new();
    for item in items.iter().filter_map(Value::as_object) {
        let reason = item.get("reason");
        if reason.is_some_and(|v| v.is_array() || v.is_object()) {
            // These are unhashable in Python's allowlist check. Do not turn an
            // unsupported legacy archive error into apparently complete status.
            return None;
        }
        output.push(json!({"reason":safe_failure(reason.and_then(Value::as_str))}));
    }
    Some(output)
}

fn sync_errors(tx: &Transaction<'_>) -> Option<Vec<Value>> {
    let mut stmt = tx
        .prepare(
            "SELECT CASE WHEN length(CAST(segment_id AS BLOB)) <= 36 THEN segment_id END,
                    CASE WHEN length(CAST(error AS BLOB)) <= 64 THEN error END,
                    attempts, next_attempt,
                    CASE WHEN length(CAST(stage AS BLOB)) <= 16 THEN stage END
             FROM main.sync_jobs WHERE error IS NOT NULL AND stage NOT IN ('done','superseded')
             ORDER BY next_attempt,segment_id LIMIT ?1",
        )
        .ok()?;
    let mut rows = stmt.query([MAX_SYNC_ERRORS + 1]).ok()?;
    let mut output = Vec::new();
    while let Some(row) = rows.next().ok()? {
        if output.len() == MAX_SYNC_ERRORS {
            return None; // Do not report an apparently complete, truncated status.
        }
        let segment: String = row.get(0).ok()?;
        let reason = row.get::<_, Option<String>>(1).ok()?;
        let attempts: i64 = row.get(2).ok()?;
        let next_attempt: f64 = row.get(3).ok()?;
        let stage: String = row.get(4).ok()?;
        if !segment.strip_prefix("SEG-").is_some_and(|digits| {
            (3..=32).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())
        }) || !matches!(
            stage.as_str(),
            "pending"
                | "blocked"
                | "uploading"
                | "uncertain"
                | "registered"
                | "processing"
                | "ready"
                | "cleanup"
                | "missing"
        ) || attempts < 0
            || !next_attempt.is_finite()
            || next_attempt < 0.0
        {
            return None;
        }
        let reason = safe_failure(reason.as_deref());
        output.push(json!({
            "segment_id":segment, "reason":reason, "attempts":attempts,
            "next_attempt":next_attempt, "stage":stage,
        }));
    }
    Some(output)
}

pub(super) fn snapshot(tx: &Transaction<'_>, counts: CatalogCounts) -> Option<Value> {
    if counts.mapped_sources != 0
        || ["notebook_id", "docs_web_session"]
            .iter()
            .any(|key| match optional_setting(tx, key) {
                Some(setting) => setting.as_ref().is_some_and(truthy),
                None => true,
            })
    {
        return None;
    }
    // Python computes the connection key even with no notebook. An explicit
    // storage path can fail during expansion/resolution; do not inspect the
    // filesystem or advertise successful ordinary status based on its syntax.
    if optional_setting(tx, "storage_path")?
        .as_ref()
        .is_some_and(truthy)
        || optional_setting(tx, "notebook_identity")?
            .is_some_and(|value| truthy(&value) && !value.is_object())
    {
        return None;
    }
    // The Python binding loads this setting even on an unbound archive.
    optional_setting(tx, "notebook_login_profile")?;
    // Import diagnostics may carry raw fields; do not echo or silently
    // discard them. Sync preflight diagnostics expose only safe codes.
    if optional_setting(tx, "import_failures")?
        .is_some_and(|value| !value.as_array().is_some_and(Vec::is_empty))
    {
        return None;
    }
    let preflight_errors = sync_preflight_errors(tx)?;
    // Store's LOCAL_ONLY_DOT_SQL excludes Dot history from publication work,
    // but overall archive totals still count every local message and chat.
    // A conversation-level index probe counts publishable chats without a
    // message sweep. When none has messages, CASE also skips membership work.
    let (pending_conversations, unassigned, conflicts): (i64, i64, i64) = tx
        .query_row(
            "WITH pending(total) AS MATERIALIZED (
                 SELECT count(*) FROM main.conversations c
                 WHERE NOT (c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:')
                     AND EXISTS (SELECT 1 FROM main.messages m WHERE m.conversation_id=c.id)
             )
             SELECT pending.total,
             CASE WHEN pending.total = 0 THEN 0 ELSE (
                 SELECT count(*) FROM main.messages m
                 JOIN main.conversations c ON c.id=m.conversation_id
                 WHERE NOT (c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:')
                     AND NOT EXISTS (
                         SELECT 1 FROM main.segment_messages sm
                         JOIN main.segments s ON s.id=sm.segment_id
                         WHERE sm.message_id=m.id AND s.state!='retired'
                     )
             ) END,
             (SELECT count(*) FROM main.checkpoints WHERE key GLOB 'capture-conflict:*')
             FROM pending",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .ok()?;
    let errors = sync_errors(tx)?;
    let pending =
        counts.active_segments != 0 || pending_conversations != 0 || counts.pending_jobs != 0;
    let mut actions = vec!["Configure the notebook with ai-memory init."];
    if counts.pending_jobs != 0 || unassigned != 0 {
        actions.push("Inspect local status and run sync.");
    }
    Some(json!({
        "conversations":counts.conversations,
        "messages":counts.messages,
        "capture_conflicts":conflicts,
        "segments":counts.active_segments,
        "sources":0,
        "last_verified_remote":{"managed_sources":[],"eligible_sources":0},
        "ready_conversations":0,
        "pending_conversations":pending_conversations,
        "pending_segments":counts.active_segments,
        "unassigned_messages":unassigned,
        "pending_jobs":counts.pending_jobs,
        "sync_errors":errors,
        "sync_preflight_errors":preflight_errors,
        "import_failures":[],
        "sync_status":if pending {"pending"} else {"no_sources"},
        "notebook_configured":false,
        "notebook":{"configured":false,"connected":false},
        "next_actions":actions,
    }))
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
