//! Local owner for an exact mapped terminal-processing failure. No provider access.

use std::{collections::HashSet, io::Write, path::PathBuf};

use rusqlite::{OptionalExtension, Transaction, params};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::finish_cleanup_wire::{owner_transaction, read_request};

const WITNESS: &str = include_str!("../../../../src/ai_memory/mapped-failure-witness.sql");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    archive: PathBuf,
    device: u64,
    inode: u64,
    archive_instance: String,
    observed: Observed,
    retained: String,
}

#[derive(Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Observed {
    id: i64,
    segment: String,
    revision: i64,
    title: String,
    stage: String,
    new_source: Option<String>,
    old_sources: String,
    prior_sources: Option<String>,
    attempts: i64,
    next_attempt_bits: u64,
    error: Option<String>,
    phase: Option<String>,
    active_revision: i64,
    active_state: String,
    mapped_source: Option<String>,
    mapped_revision: Option<i64>,
    source_owner: Option<String>,
    policy: i64,
    digest: String,
    verified_at_bits: u64,
    remote_state: String,
    notebook: Option<String>,
    identity: Option<String>,
    storage: Option<String>,
    registered: i64,
    adopted: i64,
    held: i64,
}

impl Observed {
    pub(super) fn supports_cleanup_detach(&self, source: &str, policy: i64) -> bool {
        self.stage == "cleanup"
            && self.new_source.as_deref() == Some(source)
            && self.active_revision == self.revision
            && matches!(self.active_state.as_str(), "open" | "sealed")
            && self.mapped_source.as_deref() == Some(source)
            && self.mapped_revision == Some(self.revision)
            && self.source_owner.as_ref() == Some(&self.segment)
            && self.notebook.is_some()
            && self.policy == policy
            && self.remote_state == "ready"
            && self.held == 0
            && f64::from_bits(self.verified_at_bits).is_finite()
    }
}

fn scope_hash(row: &rusqlite::Row<'_>, key: &str) -> rusqlite::Result<Option<String>> {
    Ok(row
        .get::<_, Option<String>>(key)?
        .map(|raw| format!("{:x}", Sha256::digest(raw.as_bytes()))))
}

pub(super) fn read(
    tx: &Transaction<'_>,
    id: i64,
    source: &str,
) -> rusqlite::Result<Option<Observed>> {
    tx.query_row(WITNESS, params![id, source], |row| {
        Ok(Observed {
            id: row.get("id")?,
            segment: row.get("segment")?,
            revision: row.get("revision")?,
            title: row.get("title")?,
            stage: row.get("stage")?,
            new_source: row.get("new_source")?,
            old_sources: row.get("old_sources")?,
            prior_sources: row.get("prior_sources")?,
            attempts: row.get("attempts")?,
            next_attempt_bits: row.get::<_, f64>("next_attempt")?.to_bits(),
            error: row.get("error")?,
            phase: row.get("phase")?,
            active_revision: row.get("active_revision")?,
            active_state: row.get("active_state")?,
            mapped_source: row.get("mapped_source")?,
            mapped_revision: row.get("mapped_revision")?,
            source_owner: row.get("source_owner")?,
            policy: row.get("policy")?,
            digest: row.get("digest")?,
            verified_at_bits: row.get::<_, f64>("verified_at")?.to_bits(),
            remote_state: row.get("remote_state")?,
            notebook: scope_hash(row, "notebook")?,
            identity: scope_hash(row, "identity")?,
            storage: scope_hash(row, "storage")?,
            registered: row.get("registered")?,
            adopted: row.get("adopted")?,
            held: row.get("held")?,
        })
    })
    .optional()
}

fn bounded_ids(raw: &str) -> Option<Vec<String>> {
    let values = serde_json::from_str::<Vec<String>>(raw).ok()?;
    (values.len() <= 1025 && values.iter().all(|v| !v.is_empty() && v.len() <= 2048))
        .then_some(values)
}

fn transition(tx: &Transaction<'_>, v: &Observed, retained: &str, source: &str) -> Option<bool> {
    if read(tx, v.id, source).ok()?.as_ref() != Some(v) {
        return Some(false);
    }
    let remove = tx
        .execute(
            "DELETE FROM main.source_map WHERE segment_id=?1 AND source_id=?2 AND revision=?3",
            params![v.segment, source, v.revision],
        )
        .ok()?;
    if remove != 1 {
        return Some(false);
    }
    let update = tx
        .execute(
            "UPDATE main.sync_jobs SET stage='pending',new_source_id=NULL,
         old_source_ids=?1,error=NULL,next_attempt=0,attempts=0
         WHERE id=?2 AND new_source_id=?3 AND stage='cleanup'",
            params![retained, v.id, source],
        )
        .ok()?;
    Some(update == 1)
}

pub(super) fn run(fd: &str, mut output: impl Write) -> Option<()> {
    let request: Request = read_request(fd, "/memfd:memory-requeue-mapped-failure (deleted)")?;
    let v = &request.observed;
    let source = v.new_source.as_deref()?;
    if request.version != 2
        || v.id < 1
        || v.revision < 1
        || v.attempts < 0
        || v.segment.is_empty()
        || v.title.is_empty()
        || source.is_empty()
        || v.stage != "cleanup"
        || v.mapped_source.as_deref() != Some(source)
        || v.mapped_revision != Some(v.revision)
        || v.source_owner.as_deref() != Some(&v.segment)
        || v.active_revision != v.revision
        || !matches!(v.active_state.as_str(), "open" | "sealed")
        || v.phase.is_some()
        || v.notebook.is_none()
        || v.policy != 3
        || !matches!(v.remote_state.as_str(), "ready" | "unready")
        || v.registered != 1
        || v.adopted != 0
        || v.held != 0
        || !f64::from_bits(v.next_attempt_bits).is_finite()
        || !f64::from_bits(v.verified_at_bits).is_finite()
    {
        return None;
    }
    let mut seen = HashSet::new();
    let wanted: Vec<String> = bounded_ids(&v.old_sources)?
        .into_iter()
        .chain(std::iter::once(source.to_owned()))
        .filter(|id| seen.insert(id.clone()))
        .collect();
    if bounded_ids(&request.retained)? != wanted {
        return None;
    }
    let status = owner_transaction(&request.archive, request.device, request.inode, |tx| {
        let instance = tx
            .query_row(
                "SELECT value FROM main.settings WHERE key='archive_instance_id'",
                [],
                |row| row.get::<_, String>(0),
            )
            .ok()?;
        if format!("{:x}", Sha256::digest(instance.as_bytes())) != request.archive_instance {
            return Some(false);
        }
        transition(tx, v, &request.retained, source)
    })?;
    writeln!(output, "{{\"version\":2,\"status\":\"{status}\"}}").ok()?;
    output.flush().ok()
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
    fn mapped_failure_mutation_rolls_back_both_rows_and_rejects_replay() {
        let folder = std::env::temp_dir().join(format!(
            "memory-mapped-failure-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&folder).unwrap();
        let path = folder.join("test.sqlite");
        let read_facts = |db: &Connection| -> (bool, String, String) {
            db.query_row(
                "SELECT EXISTS(SELECT 1 FROM source_map),stage,old_source_ids FROM sync_jobs",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap()
        };
        let observed = {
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
                 INSERT INTO settings VALUES ('notebook_id','fixture');
                 INSERT INTO segments(id,state,revision,created_at) VALUES('SEG-001','sealed',1,'t');
                 INSERT INTO sync_jobs(id,segment_id,revision,title,stage,new_source_id,old_source_ids)
                 VALUES(1,'SEG-001',1,'old-title','cleanup','failed','[\"previous\"]');
                 INSERT INTO source_map VALUES('SEG-001','failed',1);
                 INSERT INTO source_receipts VALUES('failed','SEG-001',1,3,'hash',1.1,'unready');
                 INSERT INTO outbound_revisions VALUES('SEG-001',1,3,'hash',X'00');
                 INSERT INTO registered_sources VALUES('failed');",
            ).unwrap();
            let tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            let initial = read(&tx, 1, "failed").unwrap().unwrap();
            assert_eq!(
                transition(&tx, &initial, r#"["previous", "failed"]"#, "failed"),
                Some(true)
            );
            assert_eq!(
                read_facts(&tx),
                (false, "pending".into(), r#"["previous", "failed"]"#.into())
            );
            initial // drop the actual mutated WAL transaction before commit
        };
        {
            let mut db = Connection::open(&path).unwrap();
            assert_eq!(
                read_facts(&db),
                (true, "cleanup".into(), r#"["previous"]"#.into())
            );
            let tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            assert_eq!(
                transition(&tx, &observed, r#"["previous", "failed"]"#, "failed"),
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
                transition(&tx, &observed, r#"["previous", "failed"]"#, "failed"),
                Some(false)
            );
            assert_eq!(
                read_facts(&tx),
                (false, "pending".into(), r#"["previous", "failed"]"#.into())
            );
        }
        fs::remove_dir_all(folder).unwrap();
    }
}
