//! Pinned ordinary publication inventory semantics. No provider or transaction owner.
use rusqlite::{
    Connection, DatabaseName, OptionalExtension, Transaction, TransactionState, params,
};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};

pub type InventoryResult<T> = Result<T, &'static str>;
use crate::outbound_receipts::{HISTORICAL_POLICY, RAW_POLICY};
const UNAVAILABLE: &str = "inventory_unavailable";
const INVALID: &str = "invalid_inventory";

#[derive(Debug)]
struct Mapping {
    segment: String,
    source: String,
    revision: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Observation {
    Missing,
    Unready,
    Ready,
}

fn validated(sources: &Value) -> InventoryResult<HashMap<&str, &Value>> {
    let mut inventory = HashMap::new();
    for source in sources.as_array().ok_or(INVALID)? {
        let id = source
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or(INVALID)?;
        if inventory.insert(id, source).is_some() {
            return Err(INVALID);
        }
    }
    Ok(inventory)
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|n| n != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn docs_enabled(db: &Connection) -> InventoryResult<bool> {
    let raw: Option<String> = db
        .query_row(
            "SELECT value FROM main.settings WHERE key='docs_web_session'",
            [],
            |r| r.get(0),
        )
        .optional()
        .map_err(|_| UNAVAILABLE)?;
    match raw {
        None => Ok(false),
        Some(raw) => serde_json::from_str::<Value>(&raw)
            .map(|v| truthy(&v))
            .map_err(|_| UNAVAILABLE),
    }
}

fn absence_key(segment: &str, revision: i64) -> String {
    format!("remote-absence:{segment}:{revision}")
}

fn fact(source: Option<&&Value>, expected: Option<&Option<String>>) -> (Observation, bool) {
    let Some(source) = source else {
        return (Observation::Missing, false);
    };
    let ready = source.get("ready") == Some(&Value::Bool(true));
    let mut exact = true;
    if let Some(expected) = expected {
        match source.get("drive_document_id") {
            None => exact = expected.is_none(),
            Some(actual) => {
                let matches = match expected {
                    None => actual.is_null(),
                    Some(id) => actual.as_str() == Some(id.as_str()),
                };
                if !matches {
                    return (Observation::Missing, false);
                }
            }
        }
    }
    (
        if ready {
            Observation::Ready
        } else {
            Observation::Unready
        },
        ready && exact,
    )
}

fn mark_missing(db: &Connection, m: &Mapping) -> rusqlite::Result<()> {
    let prior: Option<String> = db
        .query_row(
            "SELECT stage FROM main.sync_jobs WHERE segment_id=?1 AND revision=?2",
            params![m.segment, m.revision],
            |r| r.get(0),
        )
        .optional()?;
    let saved = match prior.as_deref() {
        None => Some("null"),
        Some("done") => Some("\"done\""),
        Some("cleanup") => Some("\"cleanup\""),
        _ => None,
    };
    if let Some(saved) = saved {
        db.execute(
            "INSERT OR IGNORE INTO main.checkpoints(key,value) VALUES(?1,?2)",
            params![absence_key(&m.segment, m.revision), saved],
        )?;
    }
    db.execute(
        "INSERT INTO main.sync_jobs(segment_id,revision,title,stage,new_source_id,error)
         VALUES(?1,?2,?3,'missing',?4,'remote_missing') ON CONFLICT(segment_id,revision)
         DO UPDATE SET stage='missing',error='remote_missing',next_attempt=0",
        params![
            m.segment,
            m.revision,
            format!("{}-r{}-missing.md", m.segment, m.revision),
            m.source
        ],
    )?;
    db.execute(
        "UPDATE main.segments SET state='sealed' WHERE id=?1 AND state='open'",
        [&m.segment],
    )?;
    Ok(())
}

fn recover(
    db: &Connection,
    segment: &str,
    revision: i64,
    sources: &BTreeSet<&str>,
) -> InventoryResult<()> {
    let key = absence_key(segment, revision);
    let saved: Option<String> = db
        .query_row(
            "SELECT value FROM main.checkpoints WHERE key=?1",
            [&key],
            |r| r.get(0),
        )
        .optional()
        .map_err(|_| UNAVAILABLE)?;
    let Some(saved) = saved else {
        return Ok(());
    };
    let ids = serde_json::to_string(sources).map_err(|_| UNAVAILABLE)?;
    let count: i64 = db.query_row(
        "SELECT count(*) FROM main.source_receipts r JOIN main.outbound_revisions o USING(segment_id,revision)
         WHERE r.segment_id=?1 AND r.revision=?2 AND r.source_id IN (SELECT value FROM json_each(?3))
         AND r.masking_policy IN (?4,?5) AND o.masking_policy=r.masking_policy
         AND o.sha256=r.sha256 AND r.remote_state='ready'",
        params![segment,revision,ids,HISTORICAL_POLICY,RAW_POLICY], |r| r.get(0),
    ).map_err(|_| UNAVAILABLE)?;
    if sources.is_empty() || usize::try_from(count).ok() != Some(sources.len()) {
        return Ok(());
    }
    let prior: Value = serde_json::from_str(&saved).map_err(|_| UNAVAILABLE)?;
    let changed = match &prior {
        Value::Null => db.execute(
            "DELETE FROM main.sync_jobs WHERE segment_id=?1 AND revision=?2 AND stage='missing' AND error='remote_missing'",
            params![segment,revision]),
        Value::String(stage) if stage == "done" || stage == "cleanup" => db.execute(
            "UPDATE main.sync_jobs SET stage=?1,error=NULL,next_attempt=0 WHERE segment_id=?2 AND revision=?3
             AND stage='missing' AND error='remote_missing'", params![stage,segment,revision]),
        // Python's membership test rejects unhashable checkpoint values.
        Value::Array(_) | Value::Object(_) => return Err(UNAVAILABLE),
        _ => return Ok(()),
    }.map_err(|_| UNAVAILABLE)?;
    if changed != 0 {
        db.execute("DELETE FROM main.checkpoints WHERE key=?1", [&key])
            .map_err(|_| UNAVAILABLE)?;
    }
    Ok(())
}

/// Apply exactly one inventory inside an existing IMMEDIATE/write transaction.
/// The caller must retain the generation/identity fence and roll back the whole
/// transaction on ANY error. Never commit, retry or fall back after calling this
/// function. No provider I/O, connection opening or transaction control here.
/// The caller's authorizer must permit only inventory table mutations.
/// `now` is the single captured epoch timestamp for this observation.
/// Returns the ordinary set of segments observed present but unready.
pub fn observe_inventory(
    tx: &Transaction<'_>,
    sources: &Value,
    now: f64,
) -> InventoryResult<BTreeSet<String>> {
    let inventory = validated(sources)?;
    if !now.is_finite()
        || now < 0.0
        || tx.is_autocommit()
        || tx
            .transaction_state(Some(DatabaseName::Main))
            .map_err(|_| UNAVAILABLE)?
            != TransactionState::Write
    {
        return Err(UNAVAILABLE);
    }
    // Native configured ownership does not run untrusted custom triggers.
    // Reject before writes rather than emulating arbitrary trigger side effects.
    let triggers: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='trigger')
             OR EXISTS(SELECT 1 FROM temp.sqlite_schema WHERE type='trigger')",
            [],
            |r| r.get(0),
        )
        .map_err(|_| UNAVAILABLE)?;
    if triggers {
        return Err(UNAVAILABLE);
    }
    let docs = docs_enabled(tx)?;
    let mut expected = HashMap::<String, Option<String>>::new();
    let mut sql = String::from(
        "SELECT sm.segment_id,sm.source_id,sm.revision FROM main.source_map sm JOIN main.segments s ON s.id=sm.segment_id WHERE s.state!='retired'",
    );
    if docs {
        let mut stmt = tx.prepare("SELECT source_id,document_id FROM main.google_docs_parts WHERE source_id IS NOT NULL").map_err(|_| UNAVAILABLE)?;
        let rows = stmt
            .query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
            })
            .map_err(|_| UNAVAILABLE)?;
        for row in rows {
            let (id, doc) = row.map_err(|_| UNAVAILABLE)?;
            expected.insert(id, doc);
        }
        sql.push_str(" UNION ALL SELECT p.segment_id,p.source_id,m.revision FROM main.google_docs_parts p
            JOIN main.google_docs_publications d ON d.segment_id=p.segment_id
            JOIN main.source_map m ON m.segment_id=p.segment_id AND m.revision=d.ready_revision
            JOIN main.segments s ON s.id=p.segment_id WHERE s.state!='retired' AND p.part>0 AND p.part<d.part_count AND p.source_id IS NOT NULL");
    }
    // Do not sort: preserve the baseline mapping scan and first-absent-part order.
    let mappings = {
        let mut stmt = tx.prepare(&sql).map_err(|_| UNAVAILABLE)?;
        let rows = stmt
            .query_map([], |r| {
                Ok(Mapping {
                    segment: r.get(0)?,
                    source: r.get(1)?,
                    revision: r.get(2)?,
                })
            })
            .map_err(|_| UNAVAILABLE)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|_| UNAVAILABLE)?
    };
    let facts: Vec<_> = mappings
        .iter()
        .map(|m| fact(inventory.get(m.source.as_str()), expected.get(&m.source)))
        .collect();
    // Insertion ordered groups, as in Python's dict. Recovery requires every
    // member to have positive exact evidence, even when source IDs repeat.
    let mut slots = HashMap::<(&str, i64), usize>::new();
    let mut groups: Vec<((&str, i64), BTreeSet<&str>, bool)> = Vec::new();
    for (m, (_, exact)) in mappings.iter().zip(&facts) {
        let key = (m.segment.as_str(), m.revision);
        let slot = *slots.entry(key).or_insert_with(|| {
            let i = groups.len();
            groups.push((key, BTreeSet::new(), true));
            i
        });
        groups[slot].1.insert(m.source.as_str());
        groups[slot].2 &= *exact;
    }
    let mut unready = BTreeSet::new();
    // Match the ordinary native journal path: refresh all observed receipt
    // rows first, then journal missing mappings in their original order.
    for (m, (state, _)) in mappings.iter().zip(&facts) {
        let label = match state {
            Observation::Missing => "missing",
            Observation::Unready => "unready",
            Observation::Ready => "ready",
        };
        tx.execute(
            "UPDATE main.source_receipts SET remote_state=?1,verified_at=?2 WHERE source_id=?3",
            params![label, now, m.source],
        )
        .map_err(|_| UNAVAILABLE)?;
        if *state == Observation::Unready {
            unready.insert(m.segment.clone());
        }
    }
    // Repeated missing mappings observe the same effective prior action:
    // the first insert wins and subsequent mappings preserve its checkpoint.
    for (m, (state, _)) in mappings.iter().zip(&facts) {
        if *state == Observation::Missing {
            mark_missing(tx, m).map_err(|_| UNAVAILABLE)?;
        }
    }
    for ((segment, revision), sources, exact) in groups {
        if exact {
            recover(tx, segment, revision, &sources)?;
        }
    }
    Ok(unready)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::TransactionBehavior;
    use serde_json::json;

    fn fixture() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE settings(key TEXT PRIMARY KEY,value TEXT NOT NULL);
            CREATE TABLE segments(id TEXT PRIMARY KEY,state TEXT NOT NULL);
            CREATE TABLE source_map(segment_id TEXT PRIMARY KEY,source_id TEXT,revision INTEGER);
            CREATE TABLE source_receipts(source_id TEXT PRIMARY KEY,segment_id TEXT,revision INTEGER,
                masking_policy INTEGER,sha256 TEXT,remote_state TEXT,verified_at REAL);
            CREATE TABLE outbound_revisions(segment_id TEXT,revision INTEGER,masking_policy INTEGER,sha256 TEXT);
            CREATE TABLE checkpoints(key TEXT PRIMARY KEY,value TEXT);
            CREATE TABLE sync_jobs(segment_id TEXT,revision INTEGER,title TEXT,stage TEXT,new_source_id TEXT,
                error TEXT,next_attempt REAL DEFAULT 0,attempts INTEGER DEFAULT 0,
                UNIQUE(segment_id,revision));
            CREATE TABLE google_docs_parts(segment_id TEXT,part INTEGER,source_id TEXT UNIQUE,document_id TEXT);
            CREATE TABLE google_docs_publications(segment_id TEXT,ready_revision INTEGER,part_count INTEGER);
            INSERT INTO segments VALUES('SEG-001','open'),('SEG-002','retired');
            INSERT INTO source_map VALUES('SEG-001','a',1),('SEG-002','retired',1);
            INSERT INTO source_receipts VALUES('a','SEG-001',1,3,'hash','ready',1),
                ('retired','SEG-002',1,3,'hash','ready',1),('foreign','SEG-001',1,3,'hash','ready',1);
            INSERT INTO outbound_revisions VALUES('SEG-001',1,3,'hash');").unwrap();
        db
    }
    fn apply(db: &mut Connection, v: Value) -> BTreeSet<String> {
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        let result = observe_inventory(&tx, &v, 42.5).unwrap();
        tx.commit().unwrap();
        result
    }
    fn stage(db: &Connection) -> Option<String> {
        db.query_row(
            "SELECT stage FROM sync_jobs WHERE segment_id='SEG-001'",
            [],
            |r| r.get(0),
        )
        .optional()
        .unwrap()
    }
    fn checkpoint(db: &Connection) -> Option<String> {
        db.query_row(
            "SELECT value FROM checkpoints WHERE key='remote-absence:SEG-001:1'",
            [],
            |r| r.get(0),
        )
        .optional()
        .unwrap()
    }
    #[test]
    fn absence_reappearance_preserves_original_stage_and_unrelated_rows() {
        for prior in [None, Some("done"), Some("cleanup"), Some("upload")] {
            let mut db = fixture();
            if let Some(prior) = prior {
                db.execute(
                    "INSERT INTO sync_jobs VALUES('SEG-001',1,'old',?1,'old-id','old-error',9,7)",
                    [prior],
                )
                .unwrap();
            }
            apply(&mut db, json!([]));
            assert_eq!(stage(&db).as_deref(), Some("missing"));
            let expected = match prior {
                None => Some("null"),
                Some("done") => Some("\"done\""),
                Some("cleanup") => Some("\"cleanup\""),
                _ => None,
            };
            assert_eq!(checkpoint(&db).as_deref(), expected);
            apply(&mut db, json!([]));
            assert_eq!(checkpoint(&db).as_deref(), expected);
            assert_eq!(
                apply(&mut db, json!([{"id":"a","ready":1}])),
                BTreeSet::from(["SEG-001".to_owned()])
            );
            assert_eq!(stage(&db).as_deref(), Some("missing"));
            apply(
                &mut db,
                json!([{"id":"a","ready":true},{"id":"foreign","ready":false}]),
            );
            assert_eq!(
                stage(&db).as_deref(),
                if prior == Some("upload") {
                    Some("missing")
                } else {
                    prior
                }
            );
            assert_eq!(checkpoint(&db), None);
            let unchanged:i64=db.query_row("SELECT count(*) FROM source_receipts WHERE source_id IN ('retired','foreign') AND verified_at=1 AND remote_state='ready'",[],|r|r.get(0)).unwrap();
            assert_eq!(unchanged, 2);
            let state: String = db
                .query_row("SELECT state FROM segments WHERE id='SEG-001'", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(state, "sealed");
            if prior.is_some() {
                let pair: (String, i64) = db
                    .query_row("SELECT new_source_id,attempts FROM sync_jobs", [], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })
                    .unwrap();
                assert_eq!(pair, ("old-id".into(), 7));
            }
        }
    }
    #[test]
    fn docs_multipart_requires_exact_complete_evidence() {
        let mut db = fixture();
        db.execute_batch(
            "INSERT INTO settings VALUES('docs_web_session','1');
            INSERT INTO google_docs_parts VALUES('SEG-001',0,'a','doc-a'),('SEG-001',1,'b','doc-b');
            INSERT INTO google_docs_publications VALUES('SEG-001',1,2);
            INSERT INTO source_receipts VALUES('b','SEG-001',1,3,'hash','ready',1);",
        )
        .unwrap();
        apply(
            &mut db,
            json!([{"id":"a","ready":true,"drive_document_id":"wrong"}]),
        );
        let owner: String = db
            .query_row("SELECT new_source_id FROM sync_jobs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(owner, "a");
        apply(
            &mut db,
            json!([{"id":"a","ready":true,"drive_document_id":"doc-a"},{"id":"b","ready":true}]),
        );
        assert_eq!(stage(&db).as_deref(), Some("missing"));
        db.execute(
            "UPDATE source_receipts SET sha256='wrong' WHERE source_id='b'",
            [],
        )
        .unwrap();
        let full = json!([{"id":"a","ready":true,"drive_document_id":"doc-a"},{"id":"b","ready":true,"drive_document_id":"doc-b"}]);
        apply(&mut db, full.clone());
        assert_eq!(stage(&db).as_deref(), Some("missing"));
        db.execute(
            "UPDATE source_receipts SET sha256='hash' WHERE source_id='b'",
            [],
        )
        .unwrap();
        apply(&mut db, full);
        assert_eq!(stage(&db), None);
        assert_eq!(checkpoint(&db), None);
    }
    #[test]
    fn invalid_observation_and_trigger_refuse_before_mutation() {
        let mut db = fixture();
        for input in [
            json!({}),
            json!([{"id":"a"},{"id":"a"}]),
            json!([{"id":""}]),
            json!([1]),
        ] {
            let tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            assert_eq!(observe_inventory(&tx, &input, 42.5), Err(INVALID));
            tx.rollback().unwrap();
        }
        db.execute_batch(
            "CREATE TRIGGER test_trigger AFTER UPDATE ON source_receipts BEGIN SELECT 1; END;",
        )
        .unwrap();
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        assert_eq!(observe_inventory(&tx, &json!([]), 42.5), Err(UNAVAILABLE));
        let time: f64 = tx
            .query_row(
                "SELECT verified_at FROM source_receipts WHERE source_id='a'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(time, 1.0);
        tx.rollback().unwrap();
    }
    #[test]
    fn owner_rolls_back_late_write_failure_without_retry() {
        let mut db = fixture();
        db.execute(
            "ALTER TABLE sync_jobs ADD COLUMN rejected INTEGER CHECK(stage <> 'missing')",
            [],
        )
        .unwrap();
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        assert_eq!(observe_inventory(&tx, &json!([]), 42.5), Err(UNAVAILABLE));
        tx.rollback().unwrap();
        assert_eq!(checkpoint(&db), None);
        assert_eq!(stage(&db), None);
        let pair: (String, f64) = db
            .query_row(
                "SELECT remote_state,verified_at FROM source_receipts WHERE source_id='a'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(pair, ("ready".into(), 1.0));
    }
}
