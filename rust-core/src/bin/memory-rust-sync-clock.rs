#![forbid(unsafe_code)]

//! Read-only scheduling and replacement cleanup decisions.

use std::{env, io, process::ExitCode, time::Duration};

use memory_rust_catalog::valid_archive;
use rusqlite::{Connection, OpenFlags, Transaction};
use serde_json::Value;

const QUERY: &str = include_str!("../../../src/ai_memory/sync_schedule.sql");

// Same dirty/unassigned conditions and bounded sample as the automatic clock.
// The full fallback remains authoritative when the sample may omit messages.
// Recovery and remote inventory are separate from local rendering.
const PREPARE: &str = "
WITH candidate_sample(id) AS (
        SELECT m.id FROM main.conversations c
        CROSS JOIN main.messages m ON m.conversation_id=c.id
        WHERE NOT (c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:')
        LIMIT 33
    )
SELECT EXISTS(SELECT 1 FROM main.segments WHERE state!='retired' AND content_hash='')
    OR CASE WHEN (SELECT count(*) FROM candidate_sample)<33
    THEN EXISTS(SELECT 1 FROM candidate_sample m
        WHERE NOT EXISTS(SELECT 1 FROM main.segment_messages sm
            WHERE sm.message_id=m.id AND sm.segment_id IN (
                SELECT s.id FROM main.segments s WHERE s.state!='retired')))
    ELSE EXISTS(SELECT 1 FROM main.messages m
        WHERE NOT EXISTS(SELECT 1 FROM main.segment_messages sm
            WHERE sm.message_id=m.id AND sm.segment_id IN (
                SELECT s.id FROM main.segments s WHERE s.state!='retired'))
          AND EXISTS(SELECT 1 FROM main.conversations c WHERE c.id=m.conversation_id
            AND NOT (c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:')))
    END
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

// This mode reads observations only. The caller retains ownership checks,
// journal transitions, and all network and archive effects.
mod cleanup_wire {
    use std::{
        fmt,
        io::{Read, Write},
        marker::PhantomData,
    };

    use memory_rust_catalog::sync_cleanup::{DriveLink, Hold, Predecessor, Step, plan};
    use serde::{
        Deserialize, Deserializer,
        de::{MapAccess, Visitor, value::MapAccessDeserializer},
    };
    use serde_json::json;

    const MAX_BYTES: usize = 1024 * 1024;
    const MAX_ITEMS: usize = 1024;
    const MAX_ID_BYTES: usize = 256;

    // Derived structs can otherwise also decode positional JSON arrays. Keep
    // this protocol objects-only while retaining unknown/duplicate field checks.
    fn object<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<T, D::Error> {
        struct Object<T>(PhantomData<T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for Object<T> {
            type Value = T;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<T, M::Error> {
                T::deserialize(MapAccessDeserializer::new(map))
            }
        }
        d.deserialize_map(Object(PhantomData))
    }

    #[derive(Deserialize)]
    struct Request(#[serde(deserialize_with = "object")] Input);
    #[derive(Deserialize)]
    struct Old(#[serde(deserialize_with = "object")] Candidate);
    #[derive(Deserialize)]
    struct Link(#[serde(deserialize_with = "object")] Document);

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Input {
        predecessors: Vec<Old>,
        drive_links: Vec<Link>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Candidate {
        id: String,
        owned: bool,
        present: bool,
        replacement: bool,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Document {
        source_id: String,
        expected_document_id: Option<String>,
        observed_document_id: Option<String>,
    }

    fn valid_id(id: &str) -> bool {
        id.len() <= MAX_ID_BYTES && !id.chars().any(char::is_control)
    }

    pub fn run(input: impl Read, mut output: impl Write) -> Option<()> {
        let mut data = Vec::new();
        input
            .take(MAX_BYTES as u64 + 1)
            .read_to_end(&mut data)
            .ok()?;
        if data.len() > MAX_BYTES {
            return None;
        }
        let Request(input) = serde_json::from_slice(&data).ok()?;
        if input.predecessors.len() > MAX_ITEMS || input.drive_links.len() > MAX_ITEMS {
            return None;
        }
        let mut predecessors = Vec::with_capacity(input.predecessors.len());
        for Old(source) in &input.predecessors {
            if source.id.is_empty() || !valid_id(&source.id) {
                return None;
            }
            predecessors.push(Predecessor {
                id: &source.id,
                owned: source.owned,
                present: source.present,
                replacement: source.replacement,
            });
        }
        let mut drive_links = Vec::with_capacity(input.drive_links.len());
        for Link(link) in &input.drive_links {
            let expected = link.expected_document_id.as_deref();
            let observed = link.observed_document_id.as_deref();
            if link.source_id.is_empty()
                || !valid_id(&link.source_id)
                || !expected.into_iter().chain(observed).all(valid_id)
            {
                return None;
            }
            drive_links.push(DriveLink {
                source_id: &link.source_id,
                expected_document_id: expected,
                observed_document_id: observed,
            });
        }
        let answer = match plan(&predecessors, &drive_links) {
            Ok(steps) => {
                let steps: Vec<_> = steps
                    .into_iter()
                    .map(|step| {
                        let (kind, id) = match step {
                            Step::VerifyDeleteThenDetach(id) => ("verify_delete_then_detach", id),
                            Step::DetachAbsent(id) => ("detach_absent", id),
                        };
                        json!({"kind": kind, "id": id})
                    })
                    .collect();
                json!({"status": "ok", "steps": steps})
            }
            Err(reason) => {
                let reason = match reason {
                    Hold::InvalidObservation => "invalid_observation",
                    Hold::UnverifiedReplacementLink => "unverified_replacement_link",
                };
                json!({"status": "hold", "reason": reason})
            }
        };
        serde_json::to_writer(&mut output, &answer).ok()?;
        output.write_all(b"\n").ok()?;
        output.flush().ok()
    }
}

fn main() -> ExitCode {
    let mut args = env::args_os().skip(1);
    if args.next().is_some_and(|arg| arg == "--plan-cleanup") {
        if args.next().is_some()
            || cleanup_wire::run(io::stdin().lock(), io::stdout().lock()).is_none()
        {
            return ExitCode::FAILURE;
        }
        return ExitCode::SUCCESS;
    }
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
    use super::{PREPARE, QUERY};
    use rusqlite::Connection;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[test]
    fn cleanup_plan_clock_preserves_parent_fence_and_retry() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(include_str!("../../tests/fixtures/import_writer_v3.sql"))
            .unwrap();
        db.execute_batch(
            r#"INSERT INTO settings VALUES
                ('tui_auto_sync','true'),('notebook_id','"fixture"'),
                ('cold_archive_enabled','true'),('docs_web_session','{}'),
                ('cold_archive_plan','{"parents":["P"],"children":["C"],"cleanup":1}');
               UPDATE settings SET value='{"fixture":true}' WHERE key='docs_web_session';
               INSERT INTO segments(id,state,revision,created_at,content_hash)
                 VALUES('P','sealed',1,'2026',''),('C','sealed',1,'2026','digest');
               INSERT INTO sync_jobs(id,segment_id,revision,title,stage,next_attempt)
                 VALUES(1,'C',1,'fixture','cleanup',123);"#,
        )
        .unwrap();
        let tx = db.transaction().unwrap();
        assert_eq!(super::deadline(&tx, 3), Some(Some(123.0)));
        tx.execute("UPDATE sync_jobs SET stage='done'", []).unwrap();
        assert_eq!(super::deadline(&tx, 3), Some(None));
        tx.execute(
            "UPDATE settings SET value=? WHERE key='cold_archive_plan'",
            [r#"{"parents":["P"],"children":["C"]}"#],
        )
        .unwrap();
        assert_eq!(
            super::deadline(&tx, 3),
            None,
            "pre-cleanup readiness still needs the authoritative clock"
        );
        tx.execute(
            "UPDATE settings SET value=? WHERE key='cold_archive_plan'",
            [r#"{"parents":[1],"children":["C"],"cleanup":1}"#],
        )
        .unwrap();
        assert_eq!(
            super::deadline(&tx, 3),
            None,
            "malformed ownership information must fall back"
        );
    }

    #[test]
    fn sparse_publishable_history_skips_private_message_sweep() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(include_str!("../../tests/fixtures/import_writer_v3.sql"))
            .unwrap();
        db.execute_batch(
            "INSERT INTO conversations(id,external_id,platform,account,models)
               VALUES('local','dot:fixture','chatgpt','synthetic','[]'),
                     ('ordinary','fixture','chatgpt','synthetic','[]');
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<10000)
               INSERT INTO messages(id,conversation_id,native_id,sequence,role,kind,text,content_hash)
               SELECT 'm'||i,'local','n'||i,i,'user','text','fixture','digest' FROM n;
             INSERT INTO messages(id,conversation_id,native_id,sequence,role,kind,text,content_hash)
               VALUES('ordinary-message','ordinary','ordinary',1,'user','text','fixture','digest');",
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
        for assigned in [false, true] {
            if assigned {
                db.execute_batch(
                    "INSERT INTO segments(id,state,revision,created_at,content_hash)
                       VALUES('S','sealed',1,'2026','digest');
                     INSERT INTO segment_messages VALUES('S','ordinary-message',0);
                     INSERT INTO source_map VALUES('S','source',1);
                     INSERT INTO source_receipts VALUES('source','S',1,3,'sha','2026','ready');",
                )
                .unwrap();
            }
            callbacks.store(0, Ordering::Relaxed);
            assert_eq!(
                db.query_row(PREPARE, [], |row| row.get::<_, bool>(0))
                    .unwrap(),
                !assigned
            );
            let steps = callbacks.load(Ordering::Relaxed) * 100;
            assert!(
                steps < 2_000,
                "sparse prepare used at least {steps} VM steps"
            );

            callbacks.store(0, Ordering::Relaxed);
            let checked: (bool, Option<f64>, bool) = db
                .query_row(QUERY, rusqlite::params![3, "{}", "[]"], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
                .unwrap();
            assert_eq!(checked, (!assigned, None, false));
            let steps = callbacks.load(Ordering::Relaxed) * 100;
            // The queued legacy-ownership check may still inspect old Dot rows.
            assert!(
                steps < 100_000,
                "sparse automatic check used at least {steps} VM steps"
            );
        }
    }

    #[test]
    fn full_candidate_sample_cannot_hide_work_after_the_sample() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(include_str!("../../tests/fixtures/import_writer_v3.sql"))
            .unwrap();
        db.execute_batch(
            "INSERT INTO conversations(id,external_id,platform,account,models)
               VALUES('ordinary','fixture','chatgpt','synthetic','[]');
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<33)
               INSERT INTO messages(id,conversation_id,native_id,sequence,role,kind,text,content_hash)
               SELECT printf('m%03d',i),'ordinary','n'||i,i,'user','text','fixture','digest' FROM n;
             INSERT INTO segments(id,state,revision,created_at,content_hash)
                 VALUES('S','sealed',1,'2026','digest');
             INSERT INTO segment_messages SELECT 'S',id,sequence FROM messages;
             INSERT INTO source_map VALUES('S','source',1);
             INSERT INTO source_receipts VALUES('source','S',1,3,'sha','2026','ready');",
        ).unwrap();
        assert!(
            !db.query_row(PREPARE, [], |row| row.get::<_, bool>(0))
                .unwrap()
        );
        db.execute(
            "INSERT INTO messages(id,conversation_id,native_id,sequence,role,kind,text,content_hash)
             VALUES('z-tail','ordinary','tail',34,'user','text','fixture','digest')",
            [],
        ).unwrap();
        assert!(
            db.query_row(PREPARE, [], |row| row.get::<_, bool>(0))
                .unwrap()
        );
        let checked: bool = db
            .query_row(QUERY, rusqlite::params![3, "{}", "[]"], |row| row.get(0))
            .unwrap();
        assert!(checked);
    }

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
