//! Bounded local status for validated unmapped and attested Markdown archives.
//! The caller owns the pinned read-only snapshot and any admission checks.

use crate::{CatalogCounts, CatalogResult, catalog_counts};
use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::{Value, json};
use std::fmt::Write as _;
#[path = "catalog_views/stale_markdown.rs"]
mod stale_markdown;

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
    snapshot_with_diagnostics(tx, counts, false)
}

fn snapshot_with_diagnostics(
    tx: &Transaction<'_>,
    counts: CatalogCounts,
    cli: bool,
) -> Option<Value> {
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
    local_projection(tx, counts, false, cli)
}

// Accept only diagnostics emitted by the importer: an opaque source id
// and finite public categories, never legacy raw paths or exception text.
// Non-CLI consumers retain their stricter preexisting admission.
fn import_failures(tx: &Transaction<'_>, cli: bool) -> Option<Vec<Value>> {
    let Some(value) = optional_setting(tx, "import_failures")? else {
        return Some(Vec::new());
    };
    let rows = value.as_array()?;
    if !cli && !rows.is_empty() {
        return None;
    }
    let mut ids = std::collections::HashSet::new();
    for item in rows {
        let row = item.as_object()?;
        let id = row.get("source_id")?.as_str()?;
        if row.len() != 3
            || id.len() != 16
            || !id
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
            || !ids.insert(id)
        {
            return None;
        }
        let categories = row.get("categories")?.as_array()?;
        if categories.is_empty() || categories.len() > 4 {
            return None;
        }
        if let Some(count) = row.get("failed_files") {
            if count.as_u64()? < categories.len() as u64
                || !categories.iter().all(|c| {
                    matches!(
                        c.as_str(),
                        Some("parse" | "read" | "source_changed" | "timeout")
                    )
                })
                || categories
                    .windows(2)
                    .any(|pair| pair[0].as_str() >= pair[1].as_str())
            {
                return None;
            }
        } else if row.get("scope")?.as_str()? != "source"
            || categories.len() != 1
            || !matches!(
                categories[0].as_str(),
                Some("source_missing" | "source_permission" | "source_read")
            )
        {
            return None;
        }
    }
    Some(rows.clone())
}

// Unlike MCP memory_status and CLI check, ordinary CLI status calls
// Store.status directly. It never opens the NotebookLM client or examines
// its login storage. For an unmapped archive the binding affects only this
// projection's notebook_configured field.
fn local_projection(
    tx: &Transaction<'_>,
    counts: CatalogCounts,
    notebook_bound: bool,
    cli: bool,
) -> Option<Value> {
    let import_failures = import_failures(tx, cli)?;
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
        "import_failures":import_failures,
        "sync_status":if pending {"pending"} else {"no_sources"},
        "notebook_configured":notebook_bound,
    }))
}

// Mirror the Python publication policy. Ineligible mappings are observations,
// not coverage; stale eligible mappings require a local section comparison.
const MARKDOWN_MASKING_POLICY: i64 = 3;
const MAX_CURRENT_MAPPINGS: i64 = 1024;

// Recognize only the plan shape written by cold_archive.stage_replacement
// and the cleanup promotion. Before promotion, child mappings are visible
// as managed inventory but must not count as published message coverage.
fn staged_markdown_segments(plan: Option<&Value>) -> CatalogResult<Vec<&str>> {
    let Some(plan) = plan.filter(|plan| truthy(plan)) else {
        return Ok(Vec::new());
    };
    let plan = plan.as_object().ok_or(SCOPE_UNPORTED)?;
    let segment_ids = |key| -> CatalogResult<Vec<&str>> {
        let values = plan
            .get(key)
            .and_then(Value::as_array)
            .ok_or(SCOPE_UNPORTED)?;
        if !(1..=50).contains(&values.len()) {
            return Err(SCOPE_UNPORTED);
        }
        let mut seen = std::collections::HashSet::new();
        values
            .iter()
            .map(|value| {
                let id = value.as_str().ok_or(SCOPE_UNPORTED)?;
                if !id.strip_prefix("SEG-").is_some_and(|s| {
                    (3..=32).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
                }) || !seen.insert(id)
                {
                    return Err(SCOPE_UNPORTED);
                }
                Ok(id)
            })
            .collect()
    };
    let parents = segment_ids("parents")?;
    let children = segment_ids("children")?;
    if parents.iter().any(|parent| children.contains(parent)) {
        return Err(SCOPE_UNPORTED);
    }
    match plan.get("cleanup") {
        None if plan.len() == 2 => Ok(children),
        Some(job) if plan.len() == 3 && job.as_i64().is_some_and(|id| id > 0) => Ok(Vec::new()),
        _ => Err(SCOPE_UNPORTED),
    }
}

fn current_markdown(
    tx: &Transaction<'_>,
    counts: CatalogCounts,
    notebook_bound: bool,
    staged_segments: &[&str],
) -> CatalogResult<Value> {
    if !(1..=MAX_CURRENT_MAPPINGS).contains(&counts.mapped_sources)
        || tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema
                           WHERE name IN ('google_docs_parts','google_docs_publications'))",
                [],
                |row| row.get::<_, bool>(0),
            )
            .map_err(|_| UNAVAILABLE)?
    {
        return Err(SCOPE_UNPORTED);
    }

    // publication_status displays every mapping by source_id, even if its
    // receipt is missing or cannot authorize coverage. allowed_sources, in
    // contrast, requires exact segment/revision/policy/hash linkage, readiness,
    // a non-retired segment and no missing job. Keep the two predicates apart.
    // cli_pretty excludes Docs and admits only canonical cold plans.
    let mut query = tx
        .prepare(
            "WITH mapped AS (
                 SELECT m.segment_id,m.revision,m.source_id,
                        EXISTS(SELECT 1 FROM main.sync_jobs h
                               WHERE h.segment_id=m.segment_id AND h.stage='missing') AS missing_job
                 FROM main.source_map m
             )
             SELECT CASE WHEN length(CAST(m.segment_id AS BLOB)) <= 36 THEN m.segment_id END,
                    m.revision,
                    CASE WHEN m.missing_job THEN 'missing'
                         WHEN r.source_id IS NULL THEN 'unverified'
                         WHEN r.remote_state IN ('ready','unready','missing','unverified')
                         THEN r.remote_state END,
                    r.verified_at,
                    EXISTS(SELECT 1 FROM main.outbound_revisions o
                           WHERE s.state!='retired' AND NOT m.missing_job
                             AND r.segment_id=m.segment_id AND r.revision=m.revision
                             AND r.masking_policy IN (?1,?2) AND r.remote_state='ready'
                             AND o.segment_id=m.segment_id AND o.revision=m.revision
                             AND o.masking_policy=r.masking_policy AND o.sha256=r.sha256),
                    s.revision=m.revision AND typeof(s.content_hash)='text' AND s.content_hash!='',
                    s.revision,s.content_hash,r.sha256
             FROM mapped m
             JOIN main.segments s ON s.id=m.segment_id
             LEFT JOIN main.source_receipts r ON r.source_id=m.source_id
             ORDER BY m.segment_id",
        )
        .map_err(|_| UNAVAILABLE)?;
    let mut inventory = Vec::new();
    let mut eligible_segments = Vec::new();
    let mut current_segments = Vec::new();
    let mut stale = std::collections::BTreeMap::new();
    let mut cursor = query
        .query([
            MARKDOWN_MASKING_POLICY,
            crate::outbound_receipts::RAW_POLICY,
        ])
        .map_err(|_| UNAVAILABLE)?;
    while let Some(row) = cursor.next().map_err(|_| UNAVAILABLE)? {
        let segment: String = row.get(0).map_err(|_| UNAVAILABLE)?;
        let revision: i64 = row.get(1).map_err(|_| UNAVAILABLE)?;
        let state: String = row.get(2).map_err(|_| UNAVAILABLE)?;
        let verified_at: Option<f64> = row.get(3).map_err(|_| UNAVAILABLE)?;
        let eligible: bool = row.get(4).map_err(|_| UNAVAILABLE)?;
        let current: bool = row.get(5).map_err(|_| UNAVAILABLE)?;
        if !segment.strip_prefix("SEG-").is_some_and(|digits| {
            (3..=32).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())
        }) || revision < 1
            || verified_at.is_some_and(|value| !value.is_finite() || value < 0.0)
        {
            return Err(UNAVAILABLE);
        }
        if eligible && !staged_segments.contains(&segment.as_str()) {
            if current {
                current_segments.push(segment.clone());
            } else {
                let current_revision: i64 = row.get(6).map_err(|_| UNAVAILABLE)?;
                let content_hash: String = row.get(7).map_err(|_| UNAVAILABLE)?;
                let sha: String = row.get(8).map_err(|_| UNAVAILABLE)?;
                let unchanged = stale_markdown::unchanged_chats(
                    tx,
                    &segment,
                    revision,
                    current_revision,
                    &content_hash,
                    &sha,
                )?;
                stale.insert(segment.clone(), unchanged);
            }
            eligible_segments.push(segment.clone());
        }
        inventory.push(json!({
            "segment_id":segment, "revision":revision, "state":state, "verified_at":verified_at,
        }));
    }
    if inventory.len() as i64 != counts.mapped_sources {
        // Never project a partial inventory (e.g. broken segment ownership).
        return Err(SCOPE_UNPORTED);
    }

    let mut status = local_projection(tx, counts, notebook_bound, true).ok_or(UNAVAILABLE)?;
    // Union current membership and unchanged historical chat membership.
    // The selected segments and comparisons share this pinned transaction;
    // raw transcript text never enters the status payload.
    let selection = serde_json::to_string(&current_segments).map_err(|_| UNAVAILABLE)?;
    let historical = serde_json::to_string(&stale).map_err(|_| UNAVAILABLE)?;
    let ready: i64 = tx
        .query_row(
            "WITH published AS (
                 SELECT DISTINCT sm.message_id FROM main.segment_messages sm
                 JOIN json_each(?1) eligible ON eligible.value=sm.segment_id
                 UNION
                 SELECT sm.message_id FROM json_each(?2) stale JOIN json_each(stale.value) chat
                 JOIN main.messages m ON m.conversation_id=chat.value
                 JOIN main.segment_messages sm ON sm.segment_id=stale.key AND sm.message_id=m.id
             )

             SELECT count(*) FROM main.conversations c
             WHERE NOT (c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:')
                 AND EXISTS (SELECT 1 FROM main.messages msg WHERE msg.conversation_id=c.id)
                 AND NOT EXISTS (
                     SELECT 1 FROM main.messages msg
                     WHERE msg.conversation_id=c.id
                     AND NOT EXISTS (SELECT 1 FROM published p WHERE p.message_id=msg.id)
                 )",
            [selection, historical],
            |row| row.get(0),
        )
        .map_err(|_| UNAVAILABLE)?;
    let pending_conversations = status["pending_conversations"]
        .as_i64()
        .and_then(|total| total.checked_sub(ready))
        .filter(|total| *total >= 0)
        .ok_or(UNAVAILABLE)?;
    // Store._status measures revision/membership work independently of
    // remote eligibility. A current unready mapping is not a stale segment.
    let pending_segments: i64 = tx
        .query_row(
            "SELECT count(*) FROM main.segments s
             LEFT JOIN main.source_map sm ON s.id=sm.segment_id
             WHERE s.state!='retired'
               AND (sm.source_id IS NULL OR sm.revision!=s.revision OR s.content_hash='')",
            [],
            |row| row.get(0),
        )
        .map_err(|_| UNAVAILABLE)?;
    status["sources"] = json!(counts.mapped_sources);
    status["last_verified_remote"] = json!({
        "managed_sources": inventory, "eligible_sources": eligible_segments.len(),
    });
    status["ready_conversations"] = json!(ready);
    status["pending_conversations"] = json!(pending_conversations);
    status["pending_segments"] = json!(pending_segments);
    status["sync_status"] = json!(if pending_conversations != 0
        || pending_segments != 0
        || counts.pending_jobs != 0
    {
        "pending"
    } else if eligible_segments.is_empty() {
        "no_sources"
    } else {
        "up_to_date"
    });
    Ok(status)
}

// Ordinary CLI status reports these five local counters. It does not
// inspect provider documents or use journal payloads, and without any source
// map rows neither the primary nor the secondary Docs CTE can be eligible.
fn unmapped_docs(tx: &Transaction<'_>, counts: CatalogCounts) -> CatalogResult<Value> {
    let journal_tables: i64 = tx
        .query_row(
            "SELECT count(*) FROM main.sqlite_schema WHERE type='table'
               AND name IN ('google_docs_parts','google_docs_publications')",
            [],
            |row| row.get(0),
        )
        .map_err(|_| UNAVAILABLE)?;
    if journal_tables != 2 {
        return Err(SCOPE_UNPORTED);
    }

    let mut status = local_projection(tx, counts, true, true).ok_or(UNAVAILABLE)?;
    let (documents, written, indexed, updating, held): (i64, i64, i64, i64, i64) = tx
        .query_row(
            "SELECT count(p.document_id),count(p.written_hash),
                    count(CASE WHEN p.written_hash=p.indexed_hash THEN 1 END),
                    (SELECT count(*) FROM main.google_docs_publications WHERE updating=1),
                    (SELECT count(*) FROM main.sync_jobs WHERE failure_phase='google_docs_cutover')
             FROM main.google_docs_parts p
             JOIN main.segments s ON s.id=p.segment_id WHERE s.state!='retired'",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .map_err(|_| UNAVAILABLE)?;
    status["google_docs"] = json!({
        "documents": documents,
        "written_parts": written,
        "indexed_parts": indexed,
        "updating_segments": updating,
        "unconfirmed_legacy_uploads": held,
    });
    Ok(status)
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
    "google_docs",
];
const DOCS_FIELDS: &[&str] = &[
    "documents",
    "written_parts",
    "indexed_parts",
    "updating_segments",
    "unconfirmed_legacy_uploads",
];
const REMOTE_FIELDS: &[&str] = &["managed_sources", "eligible_sources"];
const MANAGED_FIELDS: &[&str] = &["segment_id", "revision", "state", "verified_at"];
const JOB_FIELDS: &[&str] = &["segment_id", "reason", "attempts", "next_attempt", "stage"];
const IMPORT_FILE_FIELDS: &[&str] = &["source_id", "failed_files", "categories"];
const IMPORT_SOURCE_FIELDS: &[&str] = &["source_id", "scope", "categories"];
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
    let order = if order == IMPORT_FILE_FIELDS && value.get("scope").is_some() {
        IMPORT_SOURCE_FIELDS
    } else {
        order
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
                    "managed_sources" => MANAGED_FIELDS,
                    "sync_errors" => JOB_FIELDS,
                    "sync_preflight_errors" => PREFLIGHT_FIELDS,
                    "import_failures" => IMPORT_FILE_FIELDS,
                    "google_docs" => DOCS_FIELDS,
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
    if docs_bound && (counts.mapped_sources != 0 || !notebook_bound) {
        return Err(SCOPE_UNPORTED);
    }
    // The ordinary allowed_sources query reads this setting even when there
    // are no mapped sources. Avoid accepting malformed plan state solely
    // because the rest of the visible payload is indistinguishable.
    let cold_plan = optional_setting(tx, "cold_archive_plan").ok_or(UNAVAILABLE)?;
    let cold_bound = cold_plan.as_ref().is_some_and(truthy);
    if cold_bound && (docs_bound || counts.mapped_sources == 0) {
        return Err(if docs_bound {
            SCOPE_UNPORTED
        } else {
            UNAVAILABLE
        });
    }
    let staged_segments = staged_markdown_segments(cold_plan.as_ref())?;
    let status = if docs_bound {
        unmapped_docs(tx, counts)?
    } else if counts.mapped_sources != 0 {
        current_markdown(tx, counts, notebook_bound, &staged_segments)?
    } else if notebook_bound {
        local_projection(tx, counts, true, true).ok_or(UNAVAILABLE)?
    } else {
        snapshot_with_diagnostics(tx, counts, true).ok_or(UNAVAILABLE)?
    };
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
    let fields = &STATUS_FIELDS[..STATUS_FIELDS.len() - usize::from(!docs_bound)];
    pretty(&mut out, &status, fields, 0)?;
    out.push('\n');
    Ok(out.into_bytes())
}
