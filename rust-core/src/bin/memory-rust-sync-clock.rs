#![forbid(unsafe_code)]

//! Read-only scheduling decision for an existing SQLite WAL archive.

use std::{env, process::ExitCode, time::Duration};

use memory_rust_catalog::valid_archive;
use rusqlite::{Connection, OpenFlags, Transaction};
use serde_json::Value;

const QUERY: &str = include_str!("../../../src/ai_memory/sync_schedule.sql");

// Same dirty/unassigned conditions as SegmentBuilder. Recovery and remote
// inventory are separate from local rendering and must still run. As in the
// automatic clock, CASE skips the message scan when every chat is local-only.
const PREPARE: &str = "
SELECT EXISTS(SELECT 1 FROM main.segments WHERE state!='retired' AND content_hash='')
    OR CASE WHEN EXISTS(SELECT 1 FROM main.conversations c
        WHERE NOT (c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:'))
    THEN EXISTS(SELECT 1 FROM main.messages m
        WHERE NOT EXISTS(SELECT 1 FROM main.segment_messages sm
            WHERE sm.message_id=m.id AND sm.segment_id IN (
                SELECT s.id FROM main.segments s WHERE s.state!='retired'))
          AND EXISTS(SELECT 1 FROM main.conversations c WHERE c.id=m.conversation_id
            AND NOT (c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:')))
    ELSE 0 END
";

enum Answer {
    Idle,
    Due(f64),
    Prepare(bool),
}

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

fn deadline(db: &Transaction<'_>, policy: i64) -> Option<Option<f64>> {
    if setting(db, "tui_auto_sync")? != Value::Bool(true) || !truth(&setting(db, "notebook_id")?) {
        return Some(None);
    }
    let hybrid =
        truth(&setting(db, "cold_archive_enabled")?) && truth(&setting(db, "docs_web_session")?);
    let saved = setting(db, "cold_archive_plan")?;
    // Active hybrid replacement eligibility checks remote receipts and
    // archive provenance. Until ported, retain the existing authoritative path.
    if hybrid && truth(&saved) {
        return None;
    }
    let saved = if truth(&saved) {
        saved.to_string()
    } else {
        "{}".into()
    };
    let (immediate, retry): (bool, Option<f64>) = db
        .query_row(QUERY, rusqlite::params![policy, saved, "[]"], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .ok()?;
    if immediate {
        return Some(Some(0.0));
    }
    if !hybrid {
        return Some(retry);
    }
    let next = match setting(db, "cold_archive_next_check")? {
        Value::Null => 0.0,
        other => other.as_f64()?,
    };
    Some(Some(retry.map_or(next, |retry| retry.min(next))))
}

fn run() -> Option<Answer> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [path, policy, mode] = args.as_slice() else {
        return None;
    };
    let policy: i64 = policy.to_str()?.parse().ok()?;
    if policy < 1 || !std::path::Path::new(path).is_absolute() {
        return None;
    }
    let mut conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    conn.busy_timeout(Duration::from_millis(150)).ok()?;
    conn.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON;")
        .ok()?;
    let db = conn.transaction().ok()?;
    valid_archive(&db).ok()?;
    let mode_db: String = db
        .pragma_query_value(None, "journal_mode", |r| r.get(0))
        .ok()?;
    if mode_db != "wal" {
        return None;
    }
    match mode.to_str()? {
        "auto" => Some(deadline(&db, policy)?.map_or(Answer::Idle, Answer::Due)),
        "prepare" => db
            .query_row(PREPARE, [], |row| row.get(0))
            .map(Answer::Prepare)
            .ok(),
        _ => None,
    }
}

fn main() -> ExitCode {
    match run() {
        Some(Answer::Idle) => println!("idle"),
        Some(Answer::Due(value)) if value.is_finite() && value >= 0.0 => println!("due {value:?}"),
        Some(Answer::Prepare(true)) => println!("prepare"),
        Some(Answer::Prepare(false)) => println!("unchanged"),
        _ => return ExitCode::FAILURE,
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::PREPARE;
    use rusqlite::Connection;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[test]
    fn prepare_does_not_sweep_local_only_message_history() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(include_str!("../../tests/fixtures/import_writer_v3.sql"))
            .unwrap();
        db.execute_batch(
            "INSERT INTO conversations(id,external_id,platform,account,models)
               VALUES('local','dot:fixture','chatgpt','synthetic','[]');
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<10000)
               INSERT INTO messages(id,conversation_id,native_id,sequence,role,kind,text,content_hash)
               SELECT 'm'||i,'local','n'||i,i,'user','text','fixture','digest' FROM n;",
        )
        .unwrap();
        let callbacks = Arc::new(AtomicUsize::new(0));
        let observed = callbacks.clone();
        db.progress_handler(
            100,
            Some(move || {
                observed.fetch_add(1, Ordering::Relaxed);
                false
            }),
        );
        assert!(
            !db.query_row(PREPARE, [], |row| row.get::<_, bool>(0))
                .unwrap()
        );
        let steps = callbacks.load(Ordering::Relaxed) * 100;
        assert!(
            steps < 2_000,
            "local-only preparation used at least {steps} VM steps"
        );
    }
}
