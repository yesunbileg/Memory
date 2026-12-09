//! Detached rehearsal of the SQLite boundary around a single Markdown upload.
//! The scoped lifecycle below also drives readiness, publication and cleanup.
//! Neither path is wired to an installed command. The caller must hold the archive's
//! exclusive publisher fence, prove a fresh complete inventory for the same
//! account/binding, and approve the exact bytes under the current policy.
//! The detached API never authorizes retries, publication or deletion.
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
pub fn holds_new_claim(
    tx: &Transaction<'_>,
    segment: &str,
    masking_policy: i64,
) -> rusqlite::Result<bool> {
    tx.query_row(
        "WITH RECURSIVE ancestors(id) AS (
            SELECT ?1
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
    // A scoped archive is never resumed by the detached, unbound API.
    if checkpoint(&tx, BOUND_SCOPE)?.is_some() {
        return Ok(Report::NotEligible);
    }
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
    if checkpoint(&tx, BOUND_SCOPE)?.is_some() {
        return Ok(Reconciled::NotEligible);
    }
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

// Narrow authenticated Markdown lifecycle. Unlike the detached journal APIs
// above, all new claims retain a durable binding and only this executor resumes
// them. The caller owns the exclusive publisher lease for the entire call.
use crate::sync_cleanup::{self, Predecessor, Step};
use crate::sync_engine::{
    BoundProgress, DeleteOutcome, DurableError, GoogleAuthScope, NotebookLmAdapter,
    NotebookLmTransport, RemoteMarkdown, SyncProvider, UploadOutcome, verify_approved_snapshot,
};
use crate::sync_queue::{self, Dispatch, Stage};

const BOUND_SCOPE: &str = "phase5-bound-scope";
const MAX_BOUND_BYTES: usize = 16 * 1024 * 1024;
const MAX_BOUND_INVENTORY: usize = 50;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Prior {
    id: String,
    revision: i64,
    title: String,
    hash: String,
    bytes: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq)]
struct BoundJob {
    id: i64,
    segment: String,
    revision: i64,
    title: String,
    stage: String,
    source: Option<String>,
    old: Option<Prior>,
    prior: Vec<String>,
    attempts: i64,
    deadline: f64,
    hash: String,
    bytes: Vec<u8>,
    binding: String,
    delete_claim: Option<String>,
    phase: Option<String>,
}

fn sql_error(_: rusqlite::Error) -> Error {
    Error::Storage
}

fn checkpoint(db: &Connection, key: &str) -> Result<Option<String>, Error> {
    db.query_row(
        "SELECT value FROM main.checkpoints WHERE key=?1",
        [key],
        |r| r.get(0),
    )
    .optional()
    .map_err(sql_error)
}

fn setting(db: &Connection, key: &str) -> Result<Option<String>, Error> {
    db.query_row("SELECT value FROM main.settings WHERE key=?1", [key], |r| {
        r.get(0)
    })
    .optional()
    .map_err(sql_error)
}

fn scope_fingerprint(db: &Connection, scope: &GoogleAuthScope) -> Result<Option<String>, Error> {
    let notebook = setting(db, "notebook_id")?;
    let instance = setting(db, "archive_instance_id")?;
    let parsed = |raw: Option<&String>| raw.and_then(|v| serde_json::from_str::<String>(v).ok());
    let Some(instance_id) = parsed(instance.as_ref()) else {
        return Ok(None);
    };
    if parsed(notebook.as_ref()).as_deref() != Some(scope.notebook_id.as_str())
        || !safe_id(&instance_id)
    {
        return Ok(None);
    }
    let unsupported: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.settings WHERE key IN
            ('docs_web_session','cold_archive_plan','cold_archive_enabled','notebook_source_names'))",
        [], |r| r.get(0),
    ).map_err(sql_error)?;
    if unsupported {
        return Ok(None);
    }
    let binding = serde_json::to_vec(&(
        "phase5-markdown-v1",
        &scope.account_subject,
        &scope.notebook_id,
        instance_id,
        setting(db, "receipt_key")?,
        setting(db, "storage_path")?,
        setting(db, "notebook_identity")?,
    ))
    .map_err(|_| Error::InvalidInput)?;
    Ok(Some(format!("{:x}", Sha256::digest(binding))))
}

fn bound_job_key(id: i64) -> String {
    format!("phase5-bound-job:{id}")
}
fn attempt_key(id: i64) -> String {
    format!("phase5-attempt:{id}")
}

fn claim_digest(job: &BoundJob, prior: &[String]) -> Result<String, Error> {
    let identity = serde_json::to_vec(&(
        "phase5-policy4-raw",
        &job.binding,
        job.id,
        &job.segment,
        job.revision,
        &job.title,
        &job.hash,
        job.old
            .as_ref()
            .map(|old| (&old.id, old.revision, &old.hash)),
        prior,
    ))
    .map_err(|_| Error::InvalidInput)?;
    Ok(format!("{:x}", Sha256::digest(identity)))
}

fn source_key(id: i64) -> String {
    format!("phase5-source:{id}")
}

fn source_digest(
    binding: &str,
    id: i64,
    segment: &str,
    revision: i64,
    title: &str,
    hash: &str,
    source: &str,
    attempt: &str,
) -> Result<String, Error> {
    let identity = serde_json::to_vec(&(
        "phase5-policy4-raw",
        binding,
        id,
        segment,
        revision,
        title,
        hash,
        source,
        attempt,
    ))
    .map_err(|_| Error::InvalidInput)?;
    Ok(format!("{:x}", Sha256::digest(identity)))
}

fn registered_digest(job: &BoundJob, source: &str) -> Result<String, Error> {
    source_digest(
        &job.binding,
        job.id,
        &job.segment,
        job.revision,
        &job.title,
        &job.hash,
        source,
        &claim_digest(job, &job.prior)?,
    )
}

fn delete_key(id: i64) -> String {
    format!("phase5-delete-intent:{id}")
}

fn checked_ids(raw: &str) -> Option<Vec<String>> {
    if raw.len() > 100_000 {
        return None;
    }
    let ids: Vec<String> = serde_json::from_str(raw).ok()?;
    let mut unique = HashSet::new();
    (ids.len() <= MAX_BOUND_INVENTORY && ids.iter().all(|id| safe_id(id) && unique.insert(id)))
        .then_some(ids)
}

fn prior_witness(
    db: &Connection,
    segment: &str,
    revision: i64,
    id: &str,
    binding: &str,
) -> Result<Option<Prior>, DurableError> {
    let prior = db.query_row(
        "SELECT j.revision,j.title,o.sha256,o.snapshot,j.id,a.value,w.value
         FROM main.sync_jobs j
         JOIN main.registered_sources g ON g.source_id=j.new_source_id
         JOIN main.source_receipts r ON r.source_id=j.new_source_id
              AND r.segment_id=j.segment_id AND r.revision=j.revision
         JOIN main.outbound_revisions o ON o.segment_id=j.segment_id AND o.revision=j.revision
         JOIN main.checkpoints c ON c.key='phase5-bound-job:'||j.id AND c.value=?4
         JOIN main.checkpoints a ON a.key='phase5-attempt:'||j.id
         JOIN main.checkpoints w ON w.key='phase5-source:'||j.id
         WHERE j.segment_id=?1 AND j.revision<?2 AND j.new_source_id=?3
         AND j.stage='done' AND o.masking_policy=4 AND r.masking_policy=4
         AND NOT EXISTS(SELECT 1 FROM main.sync_jobs newer
            WHERE newer.segment_id=j.segment_id AND newer.stage='done'
              AND newer.revision>j.revision AND newer.revision<?2)
         AND r.sha256=o.sha256 AND length(o.snapshot) BETWEEN 1 AND ?5
         AND NOT EXISTS(SELECT 1 FROM main.source_map m WHERE m.source_id=?3 AND m.segment_id<>?1)
         AND NOT EXISTS(SELECT 1 FROM main.sync_jobs other WHERE other.new_source_id=?3 AND other.id<>j.id)
         AND NOT EXISTS(SELECT 1 FROM main.checkpoints x WHERE x.key='docs-link-ownership:'||?3)",
        params![segment, revision, id, binding, MAX_BOUND_BYTES],
        |r| Ok((Prior { id: id.to_owned(), revision: r.get(0)?, title: r.get(1)?, hash: r.get(2)?, bytes: r.get(3)? },
            r.get::<_,i64>(4)?, r.get::<_,String>(5)?, r.get::<_,String>(6)?)),
    ).optional().map_err(sql_error)?;
    let Some((prior, prior_job, attempt, witness)) = prior else {
        return Ok(None);
    };
    verify_approved_snapshot(4, &prior.bytes)?;
    if format!("{:x}", Sha256::digest(&prior.bytes)) != prior.hash
        || !title_matches(&prior.title, segment, prior.revision, &prior.hash)
        || witness
            != source_digest(
                binding,
                prior_job,
                segment,
                prior.revision,
                &prior.title,
                &prior.hash,
                id,
                &attempt,
            )?
    {
        return Ok(None);
    }
    Ok(Some(prior))
}

fn stage_of(stage: &str) -> Option<Stage> {
    Some(match stage {
        "pending" => Stage::Pending,
        "uploading" => Stage::Uploading,
        "uncertain" => Stage::Uncertain,
        "registered" => Stage::Registered,
        "processing" => Stage::Processing,
        "ready" => Stage::Ready,
        "cleanup" => Stage::Cleanup,
        _ => return None,
    })
}

fn mapped_source(db: &Connection, segment: &str) -> Result<Option<(String, i64)>, Error> {
    db.query_row(
        "SELECT source_id,revision FROM main.source_map WHERE segment_id=?1",
        [segment],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
    .map_err(sql_error)
}

fn receipt_matches(db: &Connection, job: &BoundJob, id: &str) -> Result<bool, Error> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.source_receipts r JOIN main.registered_sources g USING(source_id)
         WHERE r.source_id=?1 AND r.segment_id=?2 AND r.revision=?3 AND r.masking_policy=4
           AND r.sha256=?4 AND r.remote_state='ready')",
        params![id,job.segment,job.revision,job.hash], |r|r.get(0)).map_err(sql_error)
}

fn load_bound(
    tx: &Transaction<'_>,
    id: i64,
    scope: &GoogleAuthScope,
) -> Result<Option<BoundJob>, DurableError> {
    require_archive(tx)?;
    let Some(binding) = scope_fingerprint(tx, scope)? else {
        return Ok(None);
    };
    let row = tx.query_row(
        "SELECT j.segment_id,j.revision,j.title,j.stage,j.new_source_id,j.old_source_ids,
                j.prior_source_ids,j.attempts,j.next_attempt,j.failure_phase,o.masking_policy,o.sha256,o.snapshot
         FROM main.sync_jobs j
         JOIN main.segments s ON s.id=j.segment_id AND s.revision=j.revision
         JOIN main.outbound_revisions o ON o.segment_id=j.segment_id AND o.revision=j.revision
         WHERE j.id=?1 AND s.state IN ('open','sealed') AND s.content_hash<>''
         AND length(o.snapshot) BETWEEN 1 AND ?2
         AND NOT EXISTS(SELECT 1 FROM main.legacy_job_snapshots x WHERE x.job_id=j.id)
         AND NOT EXISTS(SELECT 1 FROM main.segment_parents p WHERE p.segment_id=j.segment_id OR p.parent_id=j.segment_id)
         AND NOT EXISTS(SELECT 1 FROM main.checkpoints x WHERE x.key IN
             ('markdown-attempt-binding:'||j.id,'markdown-upload-name:'||j.id))
         AND NOT EXISTS(SELECT 1 FROM main.sync_jobs x WHERE x.segment_id=j.segment_id
             AND x.id<>j.id AND x.stage NOT IN ('done','superseded'))",
        params![id,MAX_BOUND_BYTES],
        |r| Ok((r.get::<_,String>(0)?,r.get::<_,i64>(1)?,r.get::<_,String>(2)?,
            r.get::<_,String>(3)?,r.get::<_,Option<String>>(4)?,r.get::<_,String>(5)?,
            r.get::<_,Option<String>>(6)?,r.get::<_,i64>(7)?,r.get::<_,f64>(8)?,
            r.get::<_,Option<String>>(9)?,r.get::<_,i64>(10)?,r.get::<_,String>(11)?,
            r.get::<_,Vec<u8>>(12)?)),
    ).optional().map_err(sql_error)?;
    let Some((
        segment,
        revision,
        title,
        stage,
        source,
        old_raw,
        prior_raw,
        attempts,
        deadline,
        phase,
        policy,
        hash,
        bytes,
    )) = row
    else {
        return Ok(None);
    };
    let Some(parsed_stage) = stage_of(&stage) else {
        return Ok(None);
    };
    verify_approved_snapshot(policy, &bytes)?;
    if format!("{:x}", Sha256::digest(&bytes)) != hash
        || !title_matches(&title, &segment, revision, &hash)
        || local_only_membership(tx, &segment).map_err(sql_error)?
        || attempts < 0
        || !deadline.is_finite()
        || deadline < 0.0
    {
        return Ok(None);
    }
    let global = checkpoint(tx, BOUND_SCOPE)?;
    let saved = checkpoint(tx, &bound_job_key(id))?;
    let delete_claim = checkpoint(tx, &delete_key(id))?;
    let attempt_digest = checkpoint(tx, &attempt_key(id))?;
    let source_witness = checkpoint(tx, &source_key(id))?;
    let pending = parsed_stage == Stage::Pending;
    if global.as_ref().is_some_and(|value| value != &binding)
        || (pending && (saved.is_some() || attempt_digest.is_some()))
        || (!pending && (global.as_ref() != Some(&binding) || saved.as_ref() != Some(&binding)))
    {
        return Ok(None);
    }
    if global.is_none() {
        let legacy: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM main.registered_sources)
             OR EXISTS(SELECT 1 FROM main.source_map)
             OR EXISTS(SELECT 1 FROM main.source_receipts)
             OR EXISTS(SELECT 1 FROM main.sync_jobs WHERE stage NOT IN ('pending','blocked'))",
                [],
                |r| r.get(0),
            )
            .map_err(sql_error)?;
        if legacy {
            return Ok(None);
        }
    }
    let Some(old_ids) = checked_ids(&old_raw) else {
        return Ok(None);
    };
    if old_ids.len() > 1 {
        return Ok(None);
    }
    let map = mapped_source(tx, &segment)?;
    let prior = if pending {
        if prior_raw.is_some()
            || source.is_some()
            || !old_ids.is_empty()
            || phase.is_some()
            || delete_claim.is_some()
            || attempts != 0
            || holds_new_claim(tx, &segment, 4).map_err(sql_error)?
        {
            return Ok(None);
        }
        Vec::new()
    } else {
        let Some(prior) = prior_raw.as_deref().and_then(checked_ids) else {
            return Ok(None);
        };
        if prior.len() >= 49 || old_ids.iter().any(|old| !prior.contains(old)) {
            return Ok(None);
        }
        prior
    };
    let old_id = if pending {
        map.as_ref().map(|(id, _)| id)
    } else {
        old_ids.first()
    };
    let old = if let Some(old_id) = old_id {
        if !safe_id(old_id) {
            return Ok(None);
        }
        let Some(old) = prior_witness(tx, &segment, revision, old_id, &binding)? else {
            return Ok(None);
        };
        Some(old)
    } else {
        None
    };
    if pending && old.is_none() {
        let history: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM main.sync_jobs WHERE segment_id=?1 AND id<>?2)
             OR EXISTS(SELECT 1 FROM main.source_receipts WHERE segment_id=?1)",
                params![segment, id],
                |r| r.get(0),
            )
            .map_err(sql_error)?;
        if history {
            return Ok(None);
        }
    }
    let expected_map = if parsed_stage == Stage::Cleanup {
        source.as_ref().map(|id| (id.clone(), revision))
    } else {
        old.as_ref().map(|old| (old.id.clone(), old.revision))
    };
    if map != expected_map {
        return Ok(None);
    }
    if delete_claim.as_ref().is_some_and(|claim| {
        parsed_stage != Stage::Cleanup || old.as_ref().map(|old| &old.id) != Some(claim)
    }) {
        return Ok(None);
    }
    if matches!(parsed_stage, Stage::Uploading | Stage::Uncertain)
        && (source.is_some() || phase.is_some())
    {
        return Ok(None);
    }
    if matches!(
        parsed_stage,
        Stage::Registered | Stage::Processing | Stage::Ready | Stage::Cleanup
    ) {
        let Some(source_id) = source.as_ref() else {
            return Ok(None);
        };
        if !safe_id(source_id)
            || prior.contains(source_id)
            || old.as_ref().is_some_and(|old| &old.id == source_id)
        {
            return Ok(None);
        }
        let conflict: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM main.sync_jobs WHERE new_source_id=?1 AND id<>?2)
             OR EXISTS(SELECT 1 FROM main.source_map WHERE source_id=?1 AND segment_id<>?3)
             OR EXISTS(SELECT 1 FROM main.checkpoints WHERE key='docs-link-ownership:'||?1)",
                params![source_id, id, segment],
                |r| r.get(0),
            )
            .map_err(sql_error)?;
        let registered: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM main.registered_sources WHERE source_id=?1)",
                [source_id],
                |r| r.get(0),
            )
            .map_err(sql_error)?;
        let adoption = checkpoint(tx, &format!("source-adoption:{source_id}"))?;
        let adopted = parsed_stage == Stage::Processing
            && phase.as_deref() == Some("finalize_uncertain")
            && adoption.as_deref() == Some("discovered")
            && !registered;
        if conflict || (!registered && !adopted) || (registered && adoption.is_some()) {
            return Ok(None);
        }
        let receipt: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM main.source_receipts WHERE source_id=?1)",
                [source_id],
                |r| r.get(0),
            )
            .map_err(sql_error)?;
        if receipt != (parsed_stage == Stage::Cleanup) {
            return Ok(None);
        }
    }
    let job = BoundJob {
        id,
        segment,
        revision,
        title,
        stage,
        source,
        old,
        prior,
        attempts,
        deadline,
        hash,
        bytes,
        binding,
        delete_claim,
        phase,
    };
    if !pending && attempt_digest.as_deref() != Some(claim_digest(&job, &job.prior)?.as_str()) {
        return Ok(None);
    }
    let expected_source = job
        .source
        .as_deref()
        .map(|source| registered_digest(&job, source))
        .transpose()?;
    if source_witness != expected_source {
        return Ok(None);
    }
    if parsed_stage == Stage::Cleanup {
        let Some(id) = job.source.as_deref() else {
            return Ok(None);
        };
        if !receipt_matches(tx, &job, id)? {
            return Ok(None);
        }
    }
    Ok(Some(job))
}

fn generation(db: &Connection) -> Result<i64, Error> {
    db.pragma_query_value(None, "data_version", |r| r.get(0))
        .map_err(sql_error)
}

fn checked_inventory(rows: Option<Vec<RemoteMarkdown>>) -> Option<Vec<RemoteMarkdown>> {
    let rows = rows?;
    let mut ids = HashSet::new();
    let mut total = 0usize;
    if rows.len() > MAX_BOUND_INVENTORY
        || rows.iter().any(|row| {
            total = total.saturating_add(row.content.as_ref().map_or(0, String::len));
            !safe_id(&row.id)
                || !ids.insert(&row.id)
                || row.title.len() > 4096
                || row
                    .content
                    .as_ref()
                    .is_some_and(|s| s.len() > MAX_BOUND_BYTES)
        })
        || total > MAX_BOUND_BYTES.saturating_mul(4)
    {
        return None;
    }
    Some(rows)
}

fn remote_row<'a>(rows: &'a [RemoteMarkdown], id: &str) -> Option<&'a RemoteMarkdown> {
    rows.iter().find(|row| row.id == id)
}
fn exact_ready(row: &RemoteMarkdown, title: &str, bytes: &[u8]) -> bool {
    row.markdown
        && row.ready
        && row.title == title
        && row.content.as_ref().is_some_and(|s| s.as_bytes() == bytes)
}

fn update_one(tx: &Transaction<'_>, sql: &str, args: impl rusqlite::Params) -> Result<(), Error> {
    if tx.execute(sql, args).map_err(sql_error)? != 1 {
        return Err(Error::OutcomeUnconfirmed);
    }
    Ok(())
}

fn hold(
    tx: Transaction<'_>,
    job: &BoundJob,
    now: f64,
    reason: &str,
) -> Result<BoundProgress, DurableError> {
    // Read failures in a never-started job do not create a send claim.
    if job.stage != "pending" {
        let retry = sync_queue::retry(now, job.attempts).map_err(|_| Error::InvalidInput)?;
        update_one(
            &tx,
            "UPDATE main.sync_jobs SET attempts=?2,next_attempt=?3,error=?4
             WHERE id=?1",
            params![job.id, retry.attempts, retry.next_attempt, reason],
        )?;
    }
    tx.commit().map_err(|_| Error::OutcomeUnconfirmed)?;
    Ok(BoundProgress::Held)
}

fn current_bound<'a>(
    db: &'a mut Connection,
    expected: &BoundJob,
    scope: &GoogleAuthScope,
    version: i64,
) -> Result<Transaction<'a>, DurableError> {
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql_error)?;
    if generation(&tx)? != version
        || load_bound(&tx, expected.id, scope)?.as_ref() != Some(expected)
    {
        return Err(Error::OutcomeUnconfirmed.into());
    }
    Ok(tx)
}

fn finish_bound(tx: Transaction<'_>, job: &BoundJob) -> Result<BoundProgress, DurableError> {
    if job.delete_claim.is_some() {
        update_one(
            &tx,
            "DELETE FROM main.checkpoints WHERE key=?1",
            [delete_key(job.id)],
        )?;
    }
    update_one(
        &tx,
        "UPDATE main.sync_jobs SET stage='done',error=NULL,failure_phase=NULL,next_attempt=0 WHERE id=?1",
        [job.id],
    )?;
    tx.commit().map_err(|_| Error::OutcomeUnconfirmed)?;
    Ok(BoundProgress::Done)
}

/// Materialize portable queue ordering in one coherent SQLite transaction.
/// Missing rows fence all revisions of their segment, even outside a scope.
/// Bound execution revalidates each job; the plan is not upload authorization.
pub(crate) fn advance_bound_queue<T: NotebookLmTransport>(
    db: &mut Connection,
    adapter: &mut NotebookLmAdapter<T>,
    segment_scope: Option<&[&str]>,
    now: f64,
) -> Result<Vec<(i64, BoundProgress)>, DurableError> {
    const MAX_QUEUE_ROWS: usize = 4096;
    if !now.is_finite() || now < 0.0 {
        return Err(Error::InvalidInput.into());
    }
    require_owner(db)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql_error)?;
    require_archive(&tx)?;
    let version = generation(&tx)?;
    let rows = {
        let mut stmt = tx
            .prepare(
                "SELECT j.id,j.segment_id,j.stage,
                    EXISTS(SELECT 1 FROM main.segment_parents p WHERE p.segment_id=j.segment_id)
             FROM main.sync_jobs j WHERE j.stage NOT IN ('done','superseded')
             ORDER BY j.id LIMIT ?1",
            )
            .map_err(sql_error)?;
        let rows = stmt
            .query_map([MAX_QUEUE_ROWS + 1], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, bool>(3)?,
                ))
            })
            .map_err(sql_error)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(sql_error)?
    };
    if rows.len() > MAX_QUEUE_ROWS {
        return Err(Error::InvalidInput.into());
    }
    let jobs = rows
        .iter()
        .map(|(id, segment, stage, has_parent)| {
            let stage = match stage.as_str() {
                "missing" => Stage::Missing,
                "blocked" => Stage::Blocked,
                other => stage_of(other).ok_or(Error::InvalidInput)?,
            };
            if *id <= 0 {
                return Err(Error::InvalidInput);
            }
            Ok(sync_queue::Job {
                id: *id,
                segment,
                stage,
                has_parent: *has_parent,
            })
        })
        .collect::<Result<Vec<_>, Error>>()?;
    let ordered = sync_queue::order(&jobs, segment_scope);
    tx.commit().map_err(sql_error)?;
    let mut results = Vec::with_capacity(ordered.len());
    for id in ordered {
        // Check the original generation inside the next job transaction.
        // Our own writes do not change data_version; external commits do.
        let progress = advance_bound(db, adapter, id, now, Some(version))?;
        results.push((id, progress));
    }
    Ok(results)
}

pub(crate) fn advance_bound<T: NotebookLmTransport>(
    db: &mut Connection,
    adapter: &mut NotebookLmAdapter<T>,
    id: i64,
    now: f64,
    expected_generation: Option<i64>,
) -> Result<BoundProgress, DurableError> {
    if id <= 0 || !now.is_finite() || now < 0.0 {
        return Err(Error::InvalidInput.into());
    }
    require_owner(db)?;
    let scope = adapter.scope().clone();
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql_error)?;
    let version = generation(&tx)?;
    if expected_generation.is_some_and(|expected| expected != version) {
        return Err(Error::OutcomeUnconfirmed.into());
    }
    let Some(job) = load_bound(&tx, id, &scope)? else {
        return Ok(BoundProgress::NotEligible);
    };
    let Some(stage) = stage_of(&job.stage) else {
        return Ok(BoundProgress::NotEligible);
    };
    let dispatch =
        sync_queue::dispatch(stage, now, job.deadline, job.source.is_some(), false, false)
            .map_err(|_| Error::InvalidInput)?;
    if dispatch == Dispatch::Deferred {
        return Ok(BoundProgress::Deferred);
    }
    if dispatch == Dispatch::Skip {
        return Ok(BoundProgress::NotEligible);
    }
    tx.commit().map_err(sql_error)?;

    let rows = checked_inventory(adapter.inventory());
    let tx = current_bound(db, &job, &scope, version)?;
    let Some(rows) = rows else {
        return hold(tx, &job, now, "inventory_unconfirmed");
    };
    match dispatch {
        Dispatch::ReviewPending if stage == Stage::Pending => {
            if rows.len() >= 49
                || job.old.as_ref().is_some_and(|old| {
                    !remote_row(&rows, &old.id)
                        .is_some_and(|row| exact_ready(row, &old.title, &old.bytes))
                })
            {
                return hold(tx, &job, now, "preflight_unconfirmed");
            }
            let prior: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
            let old: Vec<&str> = job.old.iter().map(|r| r.id.as_str()).collect();
            let prior_json = serde_json::to_string(&prior).map_err(|_| Error::InvalidInput)?;
            let old_json = serde_json::to_string(&old).map_err(|_| Error::InvalidInput)?;
            if checkpoint(&tx, BOUND_SCOPE)?.is_none() {
                update_one(
                    &tx,
                    "INSERT INTO main.checkpoints(key,value) VALUES(?1,?2)",
                    params![BOUND_SCOPE, job.binding],
                )?;
            }
            update_one(
                &tx,
                "INSERT INTO main.checkpoints(key,value) VALUES(?1,?2)",
                params![bound_job_key(id), job.binding],
            )?;
            update_one(
                &tx,
                "INSERT INTO main.checkpoints(key,value) VALUES(?1,?2)",
                params![attempt_key(id), claim_digest(&job, &prior)?],
            )?;
            update_one(
                &tx,
                "UPDATE main.sync_jobs SET stage='uploading',prior_source_ids=?2,old_source_ids=?3
                WHERE id=?1 AND stage='pending' AND prior_source_ids IS NULL",
                params![id, prior_json, old_json],
            )?;
            tx.commit().map_err(|_| Error::BoundaryUnconfirmed)?;

            let text = verify_approved_snapshot(4, &job.bytes)?;
            let payload = crate::sync_engine::prepare_outbound_payload(id, &job.segment, text);
            let outcome = adapter.upload_named_segment(&job.title, &payload);
            let mut claimed = job;
            claimed.stage = "uploading".into();
            claimed.prior = prior;
            let tx = current_bound(db, &claimed, &scope, version)?;
            if let UploadOutcome::Confirmed { remote_id } = outcome {
                if safe_id(&remote_id)
                    && !claimed.prior.contains(&remote_id)
                    && !known_source(&tx, &remote_id).map_err(sql_error)?
                {
                    update_one(
                        &tx,
                        "INSERT INTO main.registered_sources(source_id) VALUES(?1)",
                        [&remote_id],
                    )?;
                    update_one(
                        &tx,
                        "INSERT INTO main.checkpoints(key,value) VALUES(?1,?2)",
                        params![source_key(id), registered_digest(&claimed, &remote_id)?],
                    )?;
                    update_one(&tx,"UPDATE main.sync_jobs SET stage='registered',new_source_id=?2,error=NULL,next_attempt=0
                        WHERE id=?1 AND stage='uploading'",params![id,remote_id])?;
                    tx.commit().map_err(|_| Error::OutcomeUnconfirmed)?;
                    return Ok(BoundProgress::Registered);
                }
            }
            // A failed or ambiguous ACK is never authorization for a new send.
            // Only later exact inventory/content reconciliation can advance it.
            update_one(
                &tx,
                "UPDATE main.sync_jobs SET stage='uncertain' WHERE id=?1 AND stage='uploading'",
                [id],
            )?;
            hold(tx, &claimed, now, "upload_uncertain")
        }
        Dispatch::ReconcileUncertain => {
            let mut candidate = None;
            for row in &rows {
                if row.title != job.title || job.prior.contains(&row.id) {
                    continue;
                }
                if !row.markdown || row.content.is_none() {
                    return hold(tx, &job, now, "upload_uncertain");
                }
                if row
                    .content
                    .as_ref()
                    .is_some_and(|s| s.as_bytes() == job.bytes)
                {
                    if candidate.is_some() || known_source(&tx, &row.id).map_err(sql_error)? {
                        return hold(tx, &job, now, "upload_uncertain");
                    }
                    candidate = Some(&row.id);
                }
            }
            let Some(source) = candidate else {
                return hold(tx, &job, now, "upload_uncertain");
            };
            update_one(
                &tx,
                "INSERT INTO main.checkpoints(key,value) VALUES(?1,?2)",
                params![source_key(id), registered_digest(&job, source)?],
            )?;
            update_one(
                &tx,
                "INSERT INTO main.checkpoints(key,value) VALUES(?1,'discovered')",
                [format!("source-adoption:{source}")],
            )?;
            update_one(
                &tx,
                "UPDATE main.sync_jobs SET stage='processing',new_source_id=?2,
                failure_phase='finalize_uncertain',error=NULL,next_attempt=0 WHERE id=?1",
                params![id, source],
            )?;
            tx.commit().map_err(|_| Error::OutcomeUnconfirmed)?;
            Ok(BoundProgress::Adopted)
        }
        Dispatch::ResumeExisting
            if matches!(stage, Stage::Registered | Stage::Processing | Stage::Ready) =>
        {
            let Some(source) = job.source.as_deref() else {
                return Ok(BoundProgress::NotEligible);
            };
            if !remote_row(&rows, source)
                .is_some_and(|row| exact_ready(row, &job.title, &job.bytes))
            {
                if stage == Stage::Registered {
                    update_one(
                        &tx,
                        "UPDATE main.sync_jobs SET stage='processing',failure_phase='readiness' WHERE id=?1",
                        [id],
                    )?;
                }
                return hold(tx, &job, now, "readiness_unconfirmed");
            }
            let adoption_key = format!("source-adoption:{source}");
            if checkpoint(&tx, &adoption_key)?.as_deref() == Some("discovered") {
                update_one(
                    &tx,
                    "INSERT INTO main.registered_sources(source_id) VALUES(?1)",
                    [source],
                )?;
                update_one(
                    &tx,
                    "DELETE FROM main.checkpoints WHERE key=?1",
                    [adoption_key],
                )?;
            }
            update_one(&tx,"INSERT INTO main.source_receipts(source_id,segment_id,revision,masking_policy,sha256,verified_at,remote_state)
                VALUES(?1,?2,?3,4,?4,?5,'ready')",params![source,job.segment,job.revision,job.hash,now])?;
            if let Some(old) = job.old.as_ref() {
                update_one(
                    &tx,
                    "UPDATE main.source_map SET source_id=?2,revision=?3
                    WHERE segment_id=?1 AND source_id=?4 AND revision=?5",
                    params![job.segment, source, job.revision, old.id, old.revision],
                )?;
            } else {
                update_one(
                    &tx,
                    "INSERT INTO main.source_map(segment_id,source_id,revision) VALUES(?1,?2,?3)",
                    params![job.segment, source, job.revision],
                )?;
            }
            update_one(
                &tx,
                "UPDATE main.sync_jobs SET stage='cleanup',failure_phase=NULL,error=NULL,next_attempt=0 WHERE id=?1",
                [id],
            )?;
            tx.commit().map_err(|_| Error::OutcomeUnconfirmed)?;
            Ok(BoundProgress::Linked)
        }
        Dispatch::ResumeExisting if stage == Stage::Cleanup => {
            let Some(source) = job.source.as_deref() else {
                return Ok(BoundProgress::NotEligible);
            };
            if !remote_row(&rows, source)
                .is_some_and(|row| exact_ready(row, &job.title, &job.bytes))
            {
                return hold(tx, &job, now, "replacement_unconfirmed");
            }
            let Some(old) = job.old.as_ref() else {
                return finish_bound(tx, &job);
            };
            let observed = remote_row(&rows, &old.id);
            if observed.is_some_and(|row| !exact_ready(row, &old.title, &old.bytes)) {
                return hold(tx, &job, now, "predecessor_unconfirmed");
            }
            let steps = sync_cleanup::plan(
                &[Predecessor {
                    id: &old.id,
                    owned: true,
                    present: observed.is_some(),
                    replacement: false,
                }],
                &[],
            )
            .map_err(|_| Error::InvalidInput)?;
            match steps.as_slice() {
                [Step::DetachAbsent(_)] => finish_bound(tx, &job),
                [Step::VerifyDeleteThenDetach(_)] => {
                    if job.delete_claim.is_some() {
                        return hold(tx, &job, now, "delete_uncertain");
                    }
                    let old_id = old.id.clone();
                    update_one(
                        &tx,
                        "INSERT INTO main.checkpoints(key,value) VALUES(?1,?2)",
                        params![delete_key(id), old_id],
                    )?;
                    tx.commit().map_err(|_| Error::BoundaryUnconfirmed)?;
                    // A durable delete intent survives a crash or lost reply.
                    // A restart observes absence; it never blindly repeats it.
                    let outcome = adapter.remove(&old_id);
                    let mut claimed = job;
                    claimed.delete_claim = Some(old_id.clone());
                    match outcome {
                        DeleteOutcome::DefinitiveFailure => {
                            let tx = current_bound(db, &claimed, &scope, version)?;
                            // Transport's typed definite failure promises no
                            // delete was submitted. Only that permits retry.
                            update_one(
                                &tx,
                                "DELETE FROM main.checkpoints WHERE key=?1",
                                [delete_key(id)],
                            )?;
                            hold(tx, &claimed, now, "delete_not_sent")
                        }
                        DeleteOutcome::Uncertain => {
                            let tx = current_bound(db, &claimed, &scope, version)?;
                            hold(tx, &claimed, now, "delete_uncertain")
                        }
                        DeleteOutcome::Confirmed => {
                            let after = checked_inventory(adapter.inventory());
                            let tx = current_bound(db, &claimed, &scope, version)?;
                            let Some(rows) = after else {
                                return hold(tx, &claimed, now, "delete_uncertain");
                            };
                            let Some(source) = claimed.source.as_deref() else {
                                return Err(Error::OutcomeUnconfirmed.into());
                            };
                            if remote_row(&rows, &old_id).is_none()
                                && remote_row(&rows, source).is_some_and(|row| {
                                    exact_ready(row, &claimed.title, &claimed.bytes)
                                })
                            {
                                finish_bound(tx, &claimed)
                            } else {
                                hold(tx, &claimed, now, "delete_uncertain")
                            }
                        }
                    }
                }
                _ => Err(Error::OutcomeUnconfirmed.into()),
            }
        }
        _ => Ok(BoundProgress::NotEligible),
    }
}
