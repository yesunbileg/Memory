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
    // Python reads this setting even when unbound. Validate the representation
    // without using the path, reading credentials, or returning the value.
    optional_setting(tx, "storage_path")?;
    // Refuse rather than echo or elide unsupported archived diagnostics.
    for key in ["import_failures", "sync_preflight_errors"] {
        if optional_setting(tx, key)?
            .is_some_and(|value| !value.as_array().is_some_and(Vec::is_empty))
        {
            return None;
        }
    }
    let (pending_conversations, unassigned, conflicts, errors): (i64, i64, i64, bool) = tx
        .query_row(
            "SELECT
             (SELECT count(*) FROM (SELECT conversation_id FROM main.messages GROUP BY conversation_id)),
             (SELECT count(*) FROM main.messages m WHERE NOT EXISTS(
                 SELECT 1 FROM main.segment_messages sm JOIN main.segments s ON s.id=sm.segment_id
                 WHERE sm.message_id=m.id AND s.state!='retired')),
             (SELECT count(*) FROM main.checkpoints WHERE key GLOB 'capture-conflict:*'),
             EXISTS(SELECT 1 FROM main.sync_jobs WHERE error IS NOT NULL AND stage NOT IN ('done','superseded'))",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .ok()?;
    if errors {
        return None;
    }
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
        "sync_errors":[],
        "sync_preflight_errors":[],
        "import_failures":[],
        "sync_status":if pending {"pending"} else {"no_sources"},
        "notebook_configured":false,
        "notebook":{"configured":false,"connected":false},
        "next_actions":actions,
    }))
}
