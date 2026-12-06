//! Bounded local status for a validated and unmapped archive.
//! The caller owns the pinned read-only snapshot and any admission checks.

use crate::{CatalogCounts, CatalogResult, catalog_counts};
use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::{Value, json};
use std::fmt::Write as _;

const MAX_SETTING_BYTES: i64 = 64 * 1024;

#[doc(hidden)]
pub fn optional_setting(tx: &Transaction<'_>, key: &str) -> Option<Option<Value>> {
    let row: Option<Option<String>> = tx
        .query_row(
            "SELECT CASE WHEN typeof(value)='text' AND length(CAST(value AS BLOB))<=?2
                         THEN value END
             FROM main.settings WHERE key=?1",
            params![key, MAX_SETTING_BYTES],
            |row| row.get(0),
        )
        .optional()
        .ok()?;
    match row {
        None => Some(None),
        Some(Some(text)) => Some(Some(serde_json::from_str(&text).ok()?)),
        Some(None) => None,
    }
}

#[doc(hidden)]
pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|number| number != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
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

pub fn snapshot(tx: &Transaction<'_>, counts: CatalogCounts) -> Option<Value> {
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
    local_projection(tx, counts, false)
}

// Unlike MCP memory_status and CLI check, ordinary CLI status calls
// Store.status directly. It never opens the NotebookLM client or examines
// its login storage. For an unmapped archive the binding affects only this
// projection's notebook_configured field.
fn local_projection(
    tx: &Transaction<'_>,
    counts: CatalogCounts,
    notebook_bound: bool,
) -> Option<Value> {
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
        "notebook_configured":notebook_bound,
    }))
}

const UNAVAILABLE: &str = "native_status_unavailable";
pub const SCOPE_UNPORTED: &str = "native_status_scope_unported";
const STATUS_FIELDS: &[&str] = &[
    "conversations",
    "messages",
    "capture_conflicts",
    "segments",
    "sources",
    "last_verified_remote",
    "ready_conversations",
    "pending_conversations",
    "pending_segments",
    "unassigned_messages",
    "pending_jobs",
    "sync_errors",
    "sync_preflight_errors",
    "import_failures",
    "sync_status",
    "notebook_configured",
];
const REMOTE_FIELDS: &[&str] = &["managed_sources", "eligible_sources"];
const JOB_FIELDS: &[&str] = &["segment_id", "reason", "attempts", "next_attempt", "stage"];
const PREFLIGHT_FIELDS: &[&str] = &["reason"];

fn pretty(out: &mut String, value: &Value, order: &[&str], depth: usize) -> CatalogResult<()> {
    let indent = |out: &mut String, level: usize| {
        out.push_str(&"  ".repeat(level));
    };
    let separator = |out: &mut String, i, level| {
        if i != 0 {
            out.push(',');
        }
        out.push('\n');
        indent(out, level);
    };
    match value {
        Value::Object(map) if map.len() == order.len() => {
            out.push('{');
            for (i, key) in order.iter().enumerate() {
                separator(out, i, depth + 1);
                out.push_str(&Value::from(*key).to_string());
                out.push_str(": ");
                let child_order = match *key {
                    "last_verified_remote" => REMOTE_FIELDS,
                    "sync_errors" => JOB_FIELDS,
                    "sync_preflight_errors" => PREFLIGHT_FIELDS,
                    _ => &[],
                };
                pretty(
                    out,
                    map.get(*key).ok_or(UNAVAILABLE)?,
                    child_order,
                    depth + 1,
                )?;
            }
            if !map.is_empty() {
                out.push('\n');
                indent(out, depth);
            }
            out.push('}');
        }
        Value::Object(_) => return Err(UNAVAILABLE),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                separator(out, i, depth + 1);
                pretty(out, item, order, depth + 1)?;
            }
            if !items.is_empty() {
                out.push('\n');
                indent(out, depth);
            }
            out.push(']');
        }
        Value::Number(n) if n.is_f64() => {
            let text = format!("{:?}", n.as_f64().ok_or(UNAVAILABLE)?);
            if let Some((mantissa, exponent)) = text.split_once('e') {
                let exponent: i16 = exponent.parse().map_err(|_| UNAVAILABLE)?;
                write!(out, "{mantissa}e{exponent:+03}").map_err(|_| UNAVAILABLE)?;
            } else {
                out.push_str(&text);
            }
        }
        _ => out.push_str(&value.to_string()),
    }
    Ok(())
}

/// Python CLI's ordinary status payload, with no MCP-only fields.
///
/// Projection errors denote a declined native route, not a complete result.
pub fn cli_pretty(tx: &Transaction<'_>, live: bool) -> CatalogResult<Vec<u8>> {
    let counts = if live {
        crate::live_counts(tx)?
    } else {
        catalog_counts(tx)?
    };
    // Distinguish installed, known configurations from malformed settings.
    // Only an authenticated, completed read of this scope decision may grant
    // the managed frontend permission to use its existing legacy route.
    let notebook = optional_setting(tx, "notebook_id").ok_or(UNAVAILABLE)?;
    let docs = optional_setting(tx, "docs_web_session").ok_or(UNAVAILABLE)?;
    let notebook_bound = match notebook.as_ref() {
        None | Some(Value::Null) => false,
        Some(Value::String(id)) if id.is_empty() => false,
        Some(Value::String(id))
            if (1..=128).contains(&id.len())
                && id.as_bytes()[0].is_ascii_alphanumeric()
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') =>
        {
            true
        }
        Some(_) => return Err(UNAVAILABLE),
    };
    let docs_bound = match docs.as_ref() {
        None | Some(Value::Null | Value::Bool(false)) => false,
        Some(Value::String(session)) if session.is_empty() => false,
        Some(Value::String(session)) if session == "background" => true,
        Some(Value::Number(session)) if session.as_u64().is_some_and(|number| number > 0) => true,
        Some(_) => return Err(UNAVAILABLE),
    };
    if counts.mapped_sources != 0 || docs_bound {
        return Err(SCOPE_UNPORTED);
    }
    // The ordinary allowed_sources query reads this setting even when there
    // are no mapped sources. Avoid accepting malformed plan state solely
    // because the rest of the visible payload is indistinguishable.
    if optional_setting(tx, "cold_archive_plan")
        .ok_or(UNAVAILABLE)?
        .as_ref()
        .is_some_and(truthy)
    {
        return Err(UNAVAILABLE);
    }
    let status = if notebook_bound {
        local_projection(tx, counts, true)
    } else {
        snapshot(tx, counts)
    }
    .ok_or(UNAVAILABLE)?;
    let rows = status["sync_errors"].as_array().ok_or(UNAVAILABLE)?;
    if rows.windows(2).any(|pair| {
        pair[0]["segment_id"] == pair[1]["segment_id"]
            && pair[0]["next_attempt"] == pair[1]["next_attempt"]
    }) {
        // Legacy order has no tie-breaker for identical keys. SQLite's sort
        // version is not a reliable tie-breaking policy for different rows.
        return Err(UNAVAILABLE);
    }
    let mut out = String::new();
    pretty(&mut out, &status, STATUS_FIELDS, 0)?;
    out.push('\n');
    Ok(out.into_bytes())
}
