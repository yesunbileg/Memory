//! Read-only scheduling over the caller's coherent archive snapshot.
use rusqlite::Transaction;
use serde_json::Value;

#[doc(hidden)]
pub const QUERY: &str = include_str!("../../src/ai_memory/sync_schedule.sql");

fn setting(db: &Transaction<'_>, key: &str) -> Option<Value> {
    use rusqlite::OptionalExtension as _;
    db.query_row(
        "SELECT value FROM main.settings WHERE key=?",
        [key],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .ok()
    .and_then(|row| match row {
        Some(raw) => serde_json::from_str(&raw).ok(),
        None => Some(Value::Null),
    })
}

fn truth(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|n| n != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

/// None means the local rules cannot certify a decision.
/// Some(None) is idle; Some(Some(t)) is the first runnable instant.
pub fn deadline(db: &Transaction<'_>, policy: i64) -> Option<Option<f64>> {
    if setting(db, "tui_auto_sync")? != Value::Bool(true) {
        return Some(None);
    }
    deadline_when_enabled(db, policy)
}

/// Evaluate the same clock with the automatic-mode setting assumed enabled.
/// The caller must pin the snapshot through the subsequent configuration write.
pub fn deadline_when_enabled(db: &Transaction<'_>, policy: i64) -> Option<Option<f64>> {
    if !truth(&setting(db, "notebook_id")?) {
        return Some(None);
    }
    let hybrid =
        truth(&setting(db, "cold_archive_enabled")?) && truth(&setting(db, "docs_web_session")?);
    let saved = setting(db, "cold_archive_plan")?;
    // Before cleanup the authoritative clock also checks replacement readiness.
    // Once cleanup ownership has been journaled it only needs the shared queue
    // clock, with the exact ordered parent exclusions from the active plan.
    let cleanup_plan = hybrid && truth(&saved);
    let exclusions = if cleanup_plan {
        let parents = saved.get("parents")?.as_array()?;
        let children = saved.get("children")?.as_array()?;
        if parents.is_empty()
            || children.is_empty()
            || !parents.iter().chain(children).all(Value::is_string)
            || saved.get("cleanup")?.as_i64()? <= 0
        {
            return None;
        }
        saved.get("parents")?.to_string()
    } else {
        "[]".into()
    };
    let saved = if truth(&saved) {
        saved.to_string()
    } else {
        "{}".into()
    };
    let (immediate, retry): (bool, Option<f64>) = db
        .query_row(QUERY, rusqlite::params![policy, saved, exclusions], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .ok()?;
    if immediate {
        return Some(Some(0.0));
    }
    if !hybrid || cleanup_plan {
        return Some(retry);
    }
    let next = match setting(db, "cold_archive_next_check")? {
        Value::Null => 0.0,
        other => other.as_f64()?,
    };
    Some(Some(retry.map_or(next, |retry| retry.min(next))))
}
