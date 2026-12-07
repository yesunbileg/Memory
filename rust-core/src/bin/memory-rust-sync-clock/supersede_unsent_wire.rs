// Retire a stale unsent job and atomically retain predecessor obligations.
use std::{collections::HashSet, io::Write, path::PathBuf};

use rusqlite::{OptionalExtension, Transaction, params};
use serde::Deserialize;

use super::finish_cleanup_wire::{owner_transaction, read_request};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    archive: PathBuf,
    device: u64,
    inode: u64,
    id: i64,
    segment: String,
    revision: i64,
    title: String,
    stage: String,
    attempts: i64,
    retry_bits: u64,
    error: Option<String>,
    current_revision: i64,
    current_state: String,
    #[serde(default)]
    old_source_ids: Option<String>,
}

pub(super) fn run(fd: &str, mut out: impl Write) -> Option<()> {
    let r: Request = read_request(fd, "/memfd:memory-supersede-unsent (deleted)")?;
    let retry = f64::from_bits(r.retry_bits);
    if r.version != 1
        || r.id < 1
        || r.revision < 1
        || r.current_revision < 1
        || r.attempts < 0
        || !retry.is_finite()
        || retry < 0.0
        || r.segment.is_empty()
        || r.title.is_empty()
        || !matches!(r.stage.as_str(), "pending" | "blocked")
        || !matches!(r.current_state.as_str(), "open" | "sealed" | "retired")
        || (r.current_revision == r.revision && r.current_state != "retired")
    {
        return None;
    }
    let old = r.old_source_ids.as_deref().unwrap_or("[]");
    let obligations = ids(old)?;
    let status = owner_transaction(&r.archive, r.device, r.inode, |tx| {
        transition(tx, &r, retry, old, obligations)
    })?;
    writeln!(out, "{{\"version\":1,\"status\":\"{status}\"}}").ok()?;
    out.flush().ok()
}

fn ids(raw: &str) -> Option<Vec<String>> {
    let values: Vec<String> = serde_json::from_str(raw).ok()?;
    (values.len() <= 1024
        && values.iter().all(|id| {
            !id.is_empty() && id.len() <= 512 && id.bytes().all(|b| matches!(b, b' '..=b'~'))
        }))
    .then_some(values)
}

fn transition(
    tx: &Transaction<'_>,
    r: &Request,
    retry: f64,
    old: &str,
    obligations: Vec<String>,
) -> Option<bool> {
    let docs_parts: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema
                        WHERE type='table' AND name='google_docs_parts')",
            [],
            |row| row.get(0),
        )
        .ok()?;
    if docs_parts
        && tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM main.google_docs_parts WHERE segment_id=?)",
                [&r.segment],
                |row| row.get::<_, bool>(0),
            )
            .ok()?
    {
        return Some(false);
    }
    let changed = tx
        .execute(
            "UPDATE main.sync_jobs AS j SET stage='superseded'
             WHERE j.id=?1 AND j.segment_id=?2 AND j.revision=?3 AND j.title=?4
               AND j.stage=?5 AND j.attempts=?6 AND j.next_attempt=?7 AND j.error IS ?8
               AND j.new_source_id IS NULL AND j.prior_source_ids IS NULL
               AND j.old_source_ids=?11 AND j.failure_phase IS NULL
               AND NOT EXISTS (SELECT 1 FROM main.settings
                               WHERE key IN ('docs_web_session','cold_archive_plan'))
               AND NOT EXISTS (SELECT 1 FROM main.sync_jobs h
                               WHERE h.segment_id=j.segment_id AND h.stage='missing')
               AND EXISTS (SELECT 1 FROM main.segments s WHERE s.id=j.segment_id
                           AND s.revision=?9 AND s.state=?10)",
            params![
                r.id,
                r.segment,
                r.revision,
                r.title,
                r.stage,
                r.attempts,
                retry,
                r.error,
                r.current_revision,
                r.current_state,
                old,
            ],
        )
        .ok()?;
    if changed != 1 {
        return Some(false);
    }
    if obligations.is_empty() {
        return Some(true);
    }

    // UNION deduplicates paths at the same depth. A graph that exceeds the
    // bounded closure (including cycles) is not safe to partially rank.
    let successor = tx
        .query_row(
            "WITH RECURSIVE descendants(id,depth) AS (
            SELECT ?1,0
            UNION
            SELECT sp.segment_id,d.depth+1 FROM main.segment_parents sp
              JOIN descendants d ON sp.parent_id=d.id WHERE d.depth<64
         )
         SELECT j.id,j.old_source_ids FROM main.sync_jobs j
         JOIN main.segments s ON s.id=j.segment_id
         JOIN descendants d ON d.id=j.segment_id
         WHERE s.state!='retired' AND j.revision=s.revision
           AND j.stage NOT IN ('missing','superseded')
           AND (j.stage!='done' OR EXISTS (
             SELECT 1 FROM main.source_map sm JOIN main.source_receipts r USING(source_id)
             WHERE sm.segment_id=j.segment_id AND sm.revision=j.revision
               AND sm.source_id=j.new_source_id AND r.remote_state='ready'
               AND r.segment_id=j.segment_id AND r.revision=j.revision))
           AND NOT EXISTS (
             SELECT 1 FROM descendants tail JOIN main.segment_parents sp ON sp.parent_id=tail.id
             WHERE tail.depth=64)
         ORDER BY (j.stage='done'),d.depth,j.id DESC LIMIT 1",
            [&r.segment],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()
        .ok()?;
    let Some((target, prior)) = successor else {
        return Some(false);
    };
    // Keep Python's established JSON serialization so portable reopen and
    // exact witness checks see the same ordered, de-duplicated sequence.
    let mut seen = HashSet::new();
    let encoded = ids(&prior)?
        .into_iter()
        .chain(obligations)
        .filter(|id| seen.insert(id.clone()))
        .map(|id| serde_json::to_string(&id).ok())
        .collect::<Option<Vec<_>>>()?;
    let retained = format!("[{}]", encoded.join(", "));
    let transferred = tx
        .execute(
            "UPDATE main.sync_jobs SET old_source_ids=?1,
         stage=CASE WHEN stage='done' THEN 'cleanup' ELSE stage END
         WHERE id=?2 AND old_source_ids=?3",
            params![retained, target, prior],
        )
        .ok()?;
    Some(transferred == 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::{Connection, TransactionBehavior};
    use std::{
        fs,
        time::{SystemTime, UNIX_EPOCH},
    };

    #[test]
    fn transfer_and_supersession_roll_back_together_and_can_retry() {
        let folder = std::env::temp_dir().join(format!(
            "memory-transfer-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&folder).unwrap();
        let path = folder.join("test.sqlite");
        let retire = Request {
            version: 1,
            archive: path.clone(),
            device: 0,
            inode: 0,
            id: 1,
            segment: "old".into(),
            revision: 1,
            title: "old-title".into(),
            stage: "pending".into(),
            attempts: 0,
            retry_bits: 0,
            error: None,
            current_revision: 2,
            current_state: "sealed".into(),
            old_source_ids: Some(r#"["carry"]"#.into()),
        };
        let old = retire.old_source_ids.as_deref().unwrap();
        let facts = |db: &Connection| -> (String, String) {
            db.query_row(
                "SELECT (SELECT stage FROM sync_jobs WHERE id=1),
                        (SELECT old_source_ids FROM sync_jobs WHERE id=2)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
        };

        {
            let mut db = Connection::open(&path).unwrap();
            db.execute_batch(include_str!(
                "../../../../src/ai_memory/archive-schema-v1.sql"
            ))
            .unwrap();
            db.execute_batch(include_str!(
                "../../../../src/ai_memory/archive-schema-revisions.sql"
            ))
            .unwrap();
            db.execute_batch(
                "PRAGMA journal_mode=WAL;
                 INSERT INTO segments(id,state,revision,created_at) VALUES('old','sealed',2,'t');
                 INSERT INTO sync_jobs(id,segment_id,revision,title,old_source_ids)
                 VALUES(1,'old',1,'old-title','[\"carry\"]'),(2,'old',2,'new-title','[\"keep\"]');",
            )
            .unwrap();
            let tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            assert_eq!(
                transition(&tx, &retire, 0.0, old, ids(old).unwrap()),
                Some(true)
            );
            assert_eq!(
                facts(&tx),
                ("superseded".into(), r#"["keep", "carry"]"#.into())
            );
            // Pre-commit interruption: drop the actual SQLite write owner.
        }

        {
            let mut db = Connection::open(&path).unwrap();
            assert_eq!(facts(&db), ("pending".into(), r#"["keep"]"#.into()));
            let tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            assert_eq!(
                transition(&tx, &retire, 0.0, old, ids(old).unwrap()),
                Some(true)
            );
            tx.commit().unwrap();
        }
        {
            let mut db = Connection::open(&path).unwrap();
            let tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            assert_eq!(
                transition(&tx, &retire, 0.0, old, ids(old).unwrap()),
                Some(false)
            );
            assert_eq!(
                facts(&tx),
                ("superseded".into(), r#"["keep", "carry"]"#.into())
            );
        }
        fs::remove_dir_all(folder).unwrap();
    }
}
