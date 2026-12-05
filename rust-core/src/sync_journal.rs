//! Detached rehearsal of the SQLite boundary around a single Markdown upload.
//! Not wired to a provider or command. The caller must hold the archive's
//! exclusive publisher fence, prove a fresh complete inventory for the same
//! account/binding, and approve the exact bytes under the current policy.
//! This slice never authorizes retries, publication or deletion.
use crate::sync_batch::Inventory;
use rusqlite::{
    Connection, DatabaseName, OptionalExtension, Transaction, TransactionBehavior, params,
};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

#[derive(Clone, Copy)]
pub struct Attempt<'a> {
    pub job_id: i64,
    pub now: f64,
    pub masking_policy: i64,
    pub approved_bytes: &'a [u8],
    pub prior_sources: &'a [&'a str],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Failure {
    Timeout,
    Disconnect,
    AckLost,
    InvalidRegistration,
}

impl Failure {
    fn code(self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::Disconnect => "network_error",
            Self::AckLost | Self::InvalidRegistration => "upload_uncertain",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Report {
    NotEligible,
    Registered,
    Held(Failure),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    InvalidInput,
    OwnerRequired,
    Storage,
    /// Claim may have persisted, but this invocation never calls transport.
    BoundaryUnconfirmed,
    /// Do not requeue. Re-read the durable stage and reconcile separately.
    OutcomeUnconfirmed,
}

fn safe_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 512 && !s.chars().any(char::is_control)
}

fn require_owner(db: &Connection) -> Result<(), Error> {
    let trusted: bool = db
        .pragma_query_value(None, "trusted_schema", |row| row.get(0))
        .map_err(|_| Error::Storage)?;
    let foreign_keys: bool = db
        .pragma_query_value(None, "foreign_keys", |row| row.get(0))
        .map_err(|_| Error::Storage)?;
    let synchronous: i64 = db
        .pragma_query_value(Some(DatabaseName::Main), "synchronous", |row| row.get(0))
        .map_err(|_| Error::Storage)?;
    let journal: String = db
        .pragma_query_value(Some(DatabaseName::Main), "journal_mode", |row| row.get(0))
        .map_err(|_| Error::Storage)?;
    if !db.is_autocommit()
        || db
            .is_readonly(DatabaseName::Main)
            .map_err(|_| Error::Storage)?
        || trusted
        || !foreign_keys
        || synchronous < 2
        || !matches!(journal.as_str(), "delete" | "wal")
    {
        return Err(Error::OwnerRequired);
    }
    Ok(())
}

fn require_archive(tx: &Transaction<'_>) -> Result<(), Error> {
    crate::valid_archive(tx).map_err(|_| Error::OwnerRequired)?;
    let custom: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='trigger')
             OR EXISTS(SELECT 1 FROM temp.sqlite_schema WHERE type='trigger')",
            [],
            |r| r.get(0),
        )
        .map_err(|_| Error::Storage)?;
    if custom {
        return Err(Error::OwnerRequired);
    }
    Ok(())
}

fn title_matches(title: &str, segment: &str, revision: i64, verified_hash: &str) -> bool {
    segment
        .strip_prefix("SEG-")
        .is_some_and(|number| number.len() >= 3 && number.bytes().all(|b| b.is_ascii_digit()))
        && revision > 0
        && safe_id(title)
        && title == format!("{segment}-r{revision}-{}.md", &verified_hash[..16])
}

fn known_source(tx: &Transaction<'_>, id: &str) -> rusqlite::Result<bool> {
    tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.registered_sources WHERE source_id=?1)
             OR EXISTS(SELECT 1 FROM main.source_map WHERE source_id=?1)
             OR EXISTS(SELECT 1 FROM main.source_receipts WHERE source_id=?1)
             OR EXISTS(SELECT 1 FROM main.sync_jobs WHERE new_source_id=?1)
             OR EXISTS(SELECT 1 FROM main.checkpoints WHERE key='source-adoption:'||?1)",
        [id],
        |r| r.get(0),
    )
}

fn local_only_membership(tx: &Transaction<'_>, segment: &str) -> rusqlite::Result<bool> {
    tx.query_row(
        "SELECT EXISTS (
             SELECT 1 FROM main.segment_messages sm
             JOIN main.messages m ON m.id=sm.message_id
             JOIN main.conversations c ON c.id=m.conversation_id
             WHERE sm.segment_id=?1 AND c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:'
         )",
        [segment],
        |row| row.get(0),
    )
}

// Preserve the ordinary worker's durable lineage fences. The detached
// path does not interpret an active cold-archive plan: its provisional
// parent edges are not yet present in segment_parents.
fn holds_new_claim(
    tx: &Transaction<'_>,
    segment: &str,
    masking_policy: i64,
) -> rusqlite::Result<bool> {
    tx.query_row(
        "WITH RECURSIVE ancestors(id) AS (
            SELECT parent_id FROM main.segment_parents WHERE segment_id=?1
            UNION
            SELECT p.parent_id FROM main.segment_parents p JOIN ancestors a ON p.segment_id=a.id
         )
         SELECT EXISTS (SELECT 1 FROM main.settings WHERE key='cold_archive_plan')
         OR EXISTS (
            SELECT 1 FROM ancestors a JOIN main.sync_jobs j ON j.segment_id=a.id
            WHERE j.stage IN ('uploading','uncertain')
               OR (j.stage='processing' AND j.failure_phase='finalize_uncertain')
               OR (j.stage='superseded' AND j.failure_phase='google_docs_cutover'
                   AND j.new_source_id IS NULL)
               OR (j.stage IN ('processing','registered','ready') AND (
                    EXISTS (SELECT 1 FROM main.checkpoints c
                            WHERE c.key='source-adoption:' || j.new_source_id)
                    OR NOT EXISTS (SELECT 1 FROM main.outbound_revisions o
                                   WHERE o.segment_id=j.segment_id AND o.revision=j.revision
                                         AND o.masking_policy=?2)
               ))
         )",
        params![segment, masking_policy],
        |row| row.get(0),
    )
}

/// Run at most one transfer. Reopening a previously claimed archive never
/// obtains another claim, even if the transport never returned or no ID exists.
/// This simple Markdown path does not model provider registration callbacks.
pub fn run(
    db: &mut Connection,
    attempt: Attempt<'_>,
    transfer: impl FnOnce(&str, &[u8]) -> Result<String, Failure>,
) -> Result<Report, Error> {
    let Attempt {
        job_id,
        now,
        masking_policy,
        approved_bytes,
        prior_sources,
    } = attempt;
    let distinct: HashSet<_> = prior_sources.iter().copied().collect();
    if job_id <= 0
        || masking_policy <= 0
        || !now.is_finite()
        || now < 0.0
        || approved_bytes.is_empty()
        || std::str::from_utf8(approved_bytes).is_err()
        || prior_sources.len() >= 49
        || distinct.len() != prior_sources.len()
        || prior_sources.iter().any(|id| !safe_id(id))
    {
        return Err(Error::InvalidInput);
    }
    let prior = serde_json::to_string(prior_sources).map_err(|_| Error::InvalidInput)?;
    let hash = format!("{:x}", Sha256::digest(approved_bytes));
    require_owner(db)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| Error::Storage)?;
    require_archive(&tx)?;
    let job: Option<(String, String, i64)> = tx.query_row(
        "SELECT j.title,j.segment_id,j.revision FROM main.sync_jobs j
         JOIN main.segments s ON s.id=j.segment_id AND s.revision=j.revision
         JOIN main.outbound_revisions o ON o.segment_id=j.segment_id AND o.revision=j.revision
         WHERE j.id=?1 AND j.stage='pending' AND j.next_attempt<=?2
         AND j.new_source_id IS NULL AND j.prior_source_ids IS NULL
         AND j.failure_phase IS NULL AND j.error IS NULL AND j.old_source_ids='[]' AND j.attempts=0
         AND s.state IN ('open','sealed') AND s.content_hash<>''
         AND o.masking_policy=?3 AND o.sha256=?4 AND o.snapshot=?5
         AND NOT EXISTS (SELECT 1 FROM main.sync_jobs a WHERE a.segment_id=j.segment_id AND a.id<>j.id)
         AND NOT EXISTS (SELECT 1 FROM main.source_map a WHERE a.segment_id=j.segment_id)
         AND NOT EXISTS (SELECT 1 FROM main.source_receipts a WHERE a.segment_id=j.segment_id)
         AND NOT EXISTS (SELECT 1 FROM main.legacy_job_snapshots a WHERE a.job_id=j.id)
         AND NOT EXISTS (SELECT 1 FROM main.checkpoints a WHERE a.key='markdown-upload-name:'||j.id)",
        params![job_id, now, masking_policy, hash, approved_bytes], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    ).optional().map_err(|_| Error::Storage)?;
    let Some((title, segment, revision)) = job else {
        return Ok(Report::NotEligible);
    };
    if !title_matches(&title, &segment, revision, &hash)
        || local_only_membership(&tx, &segment).map_err(|_| Error::Storage)?
        || holds_new_claim(&tx, &segment, masking_policy).map_err(|_| Error::Storage)?
    {
        return Ok(Report::NotEligible);
    }
    let claimed = tx
        .execute(
            "UPDATE main.sync_jobs SET stage='uploading',prior_source_ids=?2
         WHERE id=?1 AND stage='pending' AND new_source_id IS NULL AND prior_source_ids IS NULL",
            params![job_id, prior],
        )
        .map_err(|_| Error::Storage)?;
    if claimed != 1 {
        return Err(Error::Storage);
    }
    tx.commit().map_err(|_| Error::BoundaryUnconfirmed)?;

    let result = transfer(&title, approved_bytes);
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| Error::OutcomeUnconfirmed)?;
    let result = match result {
        Ok(id) if safe_id(&id) && !distinct.contains(id.as_str()) => {
            let exists = known_source(&tx, &id).map_err(|_| Error::OutcomeUnconfirmed)?;
            if exists {
                Err(Failure::InvalidRegistration)
            } else {
                Ok(id)
            }
        }
        Ok(_) => Err(Failure::InvalidRegistration),
        Err(error) => Err(error),
    };
    let (stage, source_id, reason, report) = match &result {
        Ok(id) => {
            tx.execute(
                "INSERT INTO main.registered_sources(source_id) VALUES(?1)",
                [id],
            )
            .map_err(|_| Error::OutcomeUnconfirmed)?;
            ("registered", Some(id.as_str()), None, Report::Registered)
        }
        Err(error) => ("uncertain", None, Some(error.code()), Report::Held(*error)),
    };
    let finalized = tx
        .execute(
            "UPDATE main.sync_jobs SET stage=?4,new_source_id=?5,error=?6
         WHERE id=?1 AND stage='uploading' AND new_source_id IS NULL
         AND prior_source_ids=?2 AND title=?3",
            params![job_id, prior, title, stage, source_id, reason],
        )
        .map_err(|_| Error::OutcomeUnconfirmed)?;
    if finalized != 1 {
        return Err(Error::OutcomeUnconfirmed);
    }
    tx.commit().map_err(|_| Error::OutcomeUnconfirmed)?;
    Ok(report)
}

pub struct Candidate<'a> {
    pub id: &'a str,
    pub title: &'a str,
    /// None means the caller could not read exact provider content.
    pub content: Option<&'a [u8]>,
}

pub struct Evidence<'a> {
    pub job_id: i64,
    pub masking_policy: i64,
    pub approved_bytes: &'a [u8],
    /// Must describe the same provider binding as the saved preflight list.
    /// Completeness and binding are independently checked by the caller.
    pub inventory: Inventory,
    pub candidates: &'a [Candidate<'a>],
}

#[derive(Debug, Eq, PartialEq)]
pub enum Reconciled {
    NotEligible,
    Held,
    Adopted,
}

/// Adopt exactly one newly observed, exact-content source after an ambiguous
/// send. No read or write to any provider, no cleanup or publication, and no
/// return value permits another transfer. Unknown candidate contents or
/// contradictory inventory hold the attempt unchanged.
pub fn reconcile(db: &mut Connection, evidence: Evidence<'_>) -> Result<Reconciled, Error> {
    let Evidence {
        job_id,
        masking_policy,
        approved_bytes,
        inventory,
        candidates,
    } = evidence;
    if job_id <= 0
        || masking_policy <= 0
        || approved_bytes.is_empty()
        || std::str::from_utf8(approved_bytes).is_err()
    {
        return Err(Error::InvalidInput);
    }
    let mut candidate_ids = HashSet::new();
    if inventory != Inventory::Complete
        || candidates.len() > 50
        || candidates
            .iter()
            .any(|candidate| !safe_id(candidate.id) || !candidate_ids.insert(candidate.id))
    {
        return Ok(Reconciled::Held);
    }
    require_owner(db)?;
    let hash = format!("{:x}", Sha256::digest(approved_bytes));
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| Error::Storage)?;
    require_archive(&tx)?;
    let row = tx.query_row(
        "SELECT j.title,j.segment_id,j.revision,j.prior_source_ids FROM main.sync_jobs j
          JOIN main.segments s ON s.id=j.segment_id AND s.revision=j.revision
          JOIN main.outbound_revisions o ON o.segment_id=j.segment_id AND o.revision=j.revision
         WHERE j.id=?1 AND j.stage IN ('uploading','uncertain') AND j.new_source_id IS NULL
           AND j.prior_source_ids IS NOT NULL AND length(j.prior_source_ids)<=100000
           AND j.old_source_ids='[]' AND s.state IN ('open','sealed') AND s.content_hash<>''
           AND o.masking_policy=?2 AND o.sha256=?3 AND o.snapshot=?4
           AND NOT EXISTS (SELECT 1 FROM main.source_map a WHERE a.segment_id=j.segment_id)
           AND NOT EXISTS (SELECT 1 FROM main.source_receipts a WHERE a.segment_id=j.segment_id)
           AND NOT EXISTS (SELECT 1 FROM main.legacy_job_snapshots a WHERE a.job_id=j.id)
           AND NOT EXISTS (SELECT 1 FROM main.checkpoints a WHERE a.key='markdown-upload-name:'||j.id)",
        params![job_id, masking_policy, hash, approved_bytes],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?,
                 row.get::<_, i64>(2)?, row.get::<_, String>(3)?)),
    ).optional().map_err(|_| Error::Storage)?;
    let Some((title, segment, revision, prior_json)) = row else {
        return Ok(Reconciled::NotEligible);
    };
    if !title_matches(&title, &segment, revision, &hash)
        || local_only_membership(&tx, &segment).map_err(|_| Error::Storage)?
    {
        return Ok(Reconciled::NotEligible);
    }
    let Ok(prior) = serde_json::from_str::<Vec<String>>(&prior_json) else {
        return Ok(Reconciled::Held);
    };
    let mut prior_ids = HashSet::new();
    if prior.len() >= 49
        || prior
            .iter()
            .any(|id| !safe_id(id) || !prior_ids.insert(id.as_str()))
    {
        return Ok(Reconciled::Held);
    }
    let mut found = None;
    for candidate in candidates {
        if candidate.title != title || prior_ids.contains(candidate.id) {
            continue;
        }
        let Some(content) = candidate.content else {
            return Ok(Reconciled::Held);
        };
        if content != approved_bytes {
            continue;
        }
        if found.is_some() || known_source(&tx, candidate.id).map_err(|_| Error::Storage)? {
            return Ok(Reconciled::Held);
        }
        found = Some(candidate.id);
    }
    let Some(id) = found else {
        return Ok(Reconciled::Held);
    };
    tx.execute(
        "INSERT INTO main.checkpoints(key,value) VALUES('source-adoption:'||?1,'discovered')",
        [id],
    )
    .map_err(|_| Error::Storage)?;
    let updated = tx
        .execute(
            "UPDATE main.sync_jobs SET stage='processing',new_source_id=?3,
                failure_phase='finalize_uncertain'
         WHERE id=?1 AND prior_source_ids=?2 AND stage IN ('uploading','uncertain')
           AND new_source_id IS NULL",
            params![job_id, prior_json, id],
        )
        .map_err(|_| Error::Storage)?;
    if updated != 1 {
        return Err(Error::Storage);
    }
    tx.commit().map_err(|_| Error::OutcomeUnconfirmed)?;
    Ok(Reconciled::Adopted)
}
