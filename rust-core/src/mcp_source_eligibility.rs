//! Aggregate the same local source scope as Python publication.allowed_sources.
//! No provider/session identifiers, revision hashes, or source text leave SQLite.

use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::{Value, json};

// Versioned alongside the Python publication policy. SDK parity fixtures use
// the Python constant and include both current and previous policy receipts.
const MASKING_POLICY: i64 = 3;
const MAX_SETTING_BYTES: i64 = 64 * 1024;

const BASIC_MAPPINGS: &str =
    "mappings AS (SELECT segment_id,source_id,revision FROM main.source_map)";

const DOCS_MAPPINGS: &str = "complete_docs AS (
    SELECT d.segment_id,d.ready_revision,d.part_count FROM main.google_docs_publications d
    WHERE d.updating=0 AND d.part_count>0 AND d.part_count=(
        SELECT count(*) FROM main.google_docs_parts p JOIN main.source_receipts r USING(source_id)
        WHERE p.segment_id=d.segment_id AND p.part<d.part_count
          AND r.segment_id=d.segment_id AND r.revision=d.ready_revision AND r.remote_state='ready')
    ), mappings AS (
    SELECT m.segment_id,m.source_id,m.revision FROM main.source_map m
    WHERE NOT EXISTS (SELECT 1 FROM main.google_docs_parts p WHERE p.source_id=m.source_id)
      OR EXISTS (SELECT 1 FROM complete_docs d
                 WHERE d.segment_id=m.segment_id AND d.ready_revision=m.revision)
    UNION ALL
    SELECT p.segment_id,p.source_id,m.revision FROM main.google_docs_parts p
    JOIN complete_docs d ON d.segment_id=p.segment_id
    JOIN main.source_map m ON m.segment_id=p.segment_id AND m.revision=d.ready_revision
    WHERE p.part>0 AND p.part<d.part_count AND p.source_id IS NOT NULL
    )";

pub(super) fn optional_setting(tx: &Transaction<'_>, key: &str) -> Option<Option<Value>> {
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

pub(super) fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|number| number != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

pub(super) fn counts(tx: &Transaction<'_>, schema_version: i64) -> Option<Value> {
    let plan = optional_setting(tx, "cold_archive_plan")?.unwrap_or(Value::Null);
    let staged = if truthy(&plan) {
        let obj = plan.as_object()?;
        if obj.contains_key("cleanup") {
            "[]".to_owned()
        } else {
            let children = obj.get("children")?.as_array()?;
            if children.iter().any(|id| !id.is_string()) {
                return None;
            }
            obj.get("children")?.to_string()
        }
    } else {
        "[]".to_owned()
    };
    let mappings = if optional_setting(tx, "docs_web_session")?
        .as_ref()
        .is_some_and(truthy)
    {
        DOCS_MAPPINGS
    } else {
        BASIC_MAPPINGS
    };
    let sql = format!(
        "WITH {mappings}
         SELECT count(DISTINCT m.source_id),
            count(DISTINCT CASE WHEN s.content_hash<>'' AND m.revision=s.revision
                                THEN m.source_id END)
         FROM mappings m JOIN main.segments s ON s.id=m.segment_id
         JOIN main.source_receipts r ON r.source_id=m.source_id
             AND r.segment_id=m.segment_id AND r.revision=m.revision
         JOIN main.outbound_revisions o ON o.segment_id=m.segment_id AND o.revision=m.revision
             AND o.masking_policy=r.masking_policy AND o.sha256=r.sha256
         WHERE s.state!='retired' AND r.masking_policy=?1 AND r.remote_state='ready'
           AND s.id NOT IN (SELECT value FROM json_each(?2))
           AND NOT EXISTS (SELECT 1 FROM main.sync_jobs h WHERE h.segment_id=s.id AND h.stage='missing')"
    );
    let (eligible, current): (u64, u64) = tx
        .query_row(&sql, params![MASKING_POLICY, staged], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .ok()?;
    Some(json!({
        "schema_version": schema_version,
        "eligible_sources": eligible,
        "current_sources": current,
        "stale_sources": eligible.checked_sub(current)?,
    }))
}
