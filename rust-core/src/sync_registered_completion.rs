//! Receipt and job completion of one already acknowledged first Markdown body.
//! Transport is a resident authenticated child, and this owner never requests
//! claims, registration, another upload, or deletion.
use crate::{
    first_publication_baseline::{MappedPrior, ReplacementPrior, read_baseline},
    mcp_configured_inventory::observe_inventory,
    tracked_sdk_upload::{ResidentUpload, Source},
    valid_archive,
};
use rusqlite::{
    Connection, DatabaseName, OptionalExtension, Transaction, TransactionBehavior, params,
};
use rustix::fs::{FlockOperation, flock};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::{File, Metadata},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

const POLICY: i64 = crate::outbound_receipts::RAW_POLICY;
const MAX_SNAPSHOT: usize = 16 * 1024 * 1024;
const BASE: &str = include_str!("../../src/ai_memory/archive-schema-v1.sql");
const REVISIONS: &str = include_str!("../../src/ai_memory/archive-schema-revisions.sql");

/// This is caller evidence from the checked upload SDK receipt, never a
/// substitute for observing readiness. Do not assemble it from a restart row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BodyAcknowledgement {
    pub job_id: i64,
    pub segment: String,
    pub revision: i64,
    pub title: String,
    pub source_id: String,
    pub snapshot_sha256: String,
    pub notebook_id: String,
    pub archive_instance_id: String,
    pub storage_path: Option<String>,
    /// data_version of the same connection, captured before SDK work.
    pub owner_generation: i64,
    pub session_nonce: String,
}

/// The same SDK context has confirmed indexing and the exact retained content.
/// This type carries its proof, not arbitrary text to be sent anywhere.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Readiness {
    pub source_id: String,
    pub indexed_sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InventorySource {
    pub source_id: String,
    pub ready: bool,
}

/// Implement only for the still-resident child owning the checked body result.
/// No method here may reconnect or transfer a body.
pub(crate) mod sealed {
    pub trait Sealed {}
}

pub trait ResidentSession: sealed::Sealed {
    fn session_nonce(&self) -> &str;
    fn body_acknowledgement(&self) -> &BodyAcknowledgement;
    fn wait_for_registered(&mut self) -> std::result::Result<Readiness, CompletionError>;
    fn cleanup_inventory(&mut self) -> std::result::Result<Vec<InventorySource>, CompletionError>;
    fn close_after_inventory(&mut self) -> std::result::Result<(), CompletionError>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Completion {
    Done,
    HeldMissing,
    HeldUnready,
    CleanupPending,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompletionError {
    /// Unavailable exact stage, lease or archive binding. Do not retry here.
    NotAdmitted,
    /// No positive readiness or fresh complete inventory. Never synthesize it.
    ProviderUnconfirmed,
    /// An attempted local transition or changed scope may have committed.
    Unconfirmed,
}

type Result<T> = std::result::Result<T, CompletionError>;
type Schema = Vec<(String, String, String, Option<String>)>;

fn identifier(s: &str) -> bool {
    (1..=128).contains(&s.len())
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn sha(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

impl BodyAcknowledgement {
    fn valid(&self) -> bool {
        self.session_nonce.len() == 32
            && self
                .session_nonce
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
            && self.owner_generation > 0
            && self.job_id > 0
            && self.revision > 0
            && self.segment.strip_prefix("SEG-").is_some_and(|s| {
                (3..=18).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
            })
            && sha(&self.snapshot_sha256)
            && self.title
                == format!(
                    "{}-r{}-{}.md",
                    self.segment,
                    self.revision,
                    &self.snapshot_sha256[..16]
                )
            && identifier(&self.source_id)
            && identifier(&self.notebook_id)
            && identifier(&self.archive_instance_id)
            && self.storage_path.as_ref().is_none_or(|s| {
                !s.is_empty() && s.len() <= 4096 && !s.contains('\0') && Path::new(s).is_absolute()
            })
    }
}

fn schema(db: &Connection) -> rusqlite::Result<Schema> {
    let mut statement = db.prepare(
        "SELECT type,name,tbl_name,CASE WHEN length(sql)<=16384 THEN sql END
         FROM main.sqlite_schema ORDER BY type COLLATE BINARY,name COLLATE BINARY LIMIT 100",
    )?;
    statement
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect()
}

fn canonical(db: &Connection) -> bool {
    (|| {
        valid_archive(db).ok()?;
        let canonical = Connection::open_in_memory().ok()?;
        canonical.execute_batch(BASE).ok()?;
        canonical.execute_batch(REVISIONS).ok()?;
        Some(schema(&canonical).ok()? == schema(db).ok()?)
    })() == Some(true)
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Inode(u64, u64);
fn owned(meta: Metadata, uid: u32) -> Option<Inode> {
    (meta.is_file() && meta.uid() == uid && meta.nlink() == 1 && meta.mode() & 0o7777 == 0o600)
        .then_some(Inode(meta.dev(), meta.ino()))
}

struct Lease<'a> {
    archive: &'a Path,
    lock: &'a File,
    lock_path: PathBuf,
    parent_id: Inode,
    archive_id: Inode,
    lock_id: Inode,
    sidecars: [Inode; 2],
    uid: u32,
}

fn suffixed(path: &Path, tail: &str) -> PathBuf {
    let mut path = path.as_os_str().to_owned();
    path.push(tail);
    path.into()
}

impl<'a> Lease<'a> {
    fn open(archive: &'a Path, lock: &'a File, db: &Connection) -> Option<Self> {
        let uid = rustix::process::geteuid().as_raw();
        if uid == 0
            || !archive.is_absolute()
            || archive.canonicalize().ok()? != archive
            || db.path().map(Path::new) != Some(archive)
            || !db.is_autocommit()
            || !db
                .pragma_query_value(None, "foreign_keys", |r| r.get::<_, bool>(0))
                .ok()?
            || db
                .pragma_query_value(None, "trusted_schema", |r| r.get::<_, bool>(0))
                .ok()?
            || db
                .pragma_query_value(Some(DatabaseName::Main), "journal_mode", |r| {
                    r.get::<_, String>(0)
                })
                .ok()?
                != "wal"
            || db
                .pragma_query_value(Some(DatabaseName::Main), "synchronous", |r| {
                    r.get::<_, i64>(0)
                })
                .ok()?
                < 2
        {
            return None;
        }
        let directory = archive.parent()?.symlink_metadata().ok()?;
        if !directory.is_dir() || directory.uid() != uid || directory.mode() & 0o022 != 0 {
            return None;
        }
        let lock_path = suffixed(archive, ".sync.lock");
        let archive_id = owned(archive.symlink_metadata().ok()?, uid)?;
        let lock_id = owned(lock.metadata().ok()?, uid)?;
        let sidecars = ["-wal", "-shm"]
            .map(|part| owned(suffixed(archive, part).symlink_metadata().ok()?, uid));
        let sidecars = [sidecars[0]?, sidecars[1]?];
        let lease = Self {
            archive,
            lock,
            lock_path,
            parent_id: Inode(directory.dev(), directory.ino()),
            archive_id,
            lock_id,
            sidecars,
            uid,
        };
        lease.current().then_some(lease)
    }

    fn current(&self) -> bool {
        (|| {
            let parent = self.archive.parent()?.symlink_metadata().ok()?;
            if !parent.is_dir()
                || parent.uid() != self.uid
                || parent.mode() & 0o022 != 0
                || Inode(parent.dev(), parent.ino()) != self.parent_id
                || owned(self.archive.symlink_metadata().ok()?, self.uid)? != self.archive_id
                || owned(self.lock_path.symlink_metadata().ok()?, self.uid)? != self.lock_id
                || owned(self.lock.metadata().ok()?, self.uid)? != self.lock_id
                || flock(self.lock, FlockOperation::NonBlockingLockExclusive).is_err()
                || !suffixed(self.archive, "-journal")
                    .symlink_metadata()
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            {
                return None;
            }
            for (part, id) in ["-wal", "-shm"].into_iter().zip(self.sidecars) {
                if owned(
                    suffixed(self.archive, part).symlink_metadata().ok()?,
                    self.uid,
                )? != id
                {
                    return None;
                }
            }
            Some(())
        })()
        .is_some()
    }
}

fn generation(db: &Connection) -> Option<i64> {
    db.pragma_query_value(None, "data_version", |r| r.get(0))
        .ok()
}

fn now() -> Option<f64> {
    Some(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_secs_f64(),
    )
}

fn settings(tx: &Transaction<'_>, body: &BodyAcknowledgement) -> Option<bool> {
    let value = |key| {
        tx.query_row("SELECT value FROM main.settings WHERE key=?1", [key], |r| {
            r.get::<_, String>(0)
        })
        .optional()
        .ok()?
        .map(|raw| serde_json::from_str::<Value>(&raw).ok())
        .unwrap_or(Some(Value::Null))
    };
    let notebook = value("notebook_id")?;
    let instance = value("archive_instance_id")?;
    let storage = value("storage_path")?;
    Some(
        notebook.as_str() == Some(&body.notebook_id)
            && instance.as_str() == Some(&body.archive_instance_id)
            && match (&body.storage_path, storage) {
                (None, Value::Null) => true,
                (Some(a), Value::String(b)) => a == &b,
                _ => false,
            },
    )
}

/// The independently validated local history, captured before SDK work.
pub struct ReadyPredecessor {
    prior: MappedPrior,
    generation: i64,
}

impl ReadyPredecessor {
    pub fn read(db: &Connection, fresh_job_id: i64, fresh_segment: &str) -> Option<Self> {
        let expected = generation(db)?;
        let prior = read_baseline(db, fresh_segment, fresh_job_id)??;
        (expected > 0 && generation(db) == Some(expected)).then_some(Self {
            prior,
            generation: expected,
        })
    }

    pub fn source_id(&self) -> &str {
        &self.prior.source_id
    }

    pub fn with_resident(self, session: &ResidentUpload) -> Option<ObservedReadyPredecessor> {
        let (sources, _) = session.inventory();
        self.matches(sources).then(|| ObservedReadyPredecessor {
            witness: self,
            nonce: session.session_nonce().to_owned(),
        })
    }

    fn matches(&self, sources: &[Source]) -> bool {
        sources.iter().any(|s| {
            s.id == self.prior.source_id
                && s.ready
                && s.title.as_deref() == Some(self.prior.title.as_str())
                && s.drive_document_id.is_none()
        })
    }
}

/// Exact current predecessor in the bound resident's strict initial inventory.
pub struct ObservedReadyPredecessor {
    witness: ReadyPredecessor,
    nonce: String,
}

fn history_matches(
    tx: &Transaction<'_>,
    body: &BodyAcknowledgement,
    prior: Option<&MappedPrior>,
    linked: bool,
) -> Option<bool> {
    let old = i64::from(prior.is_some());
    let mapped = old + i64::from(linked);
    let counts: (i64, i64, i64, i64) = tx
        .query_row(
            "SELECT (SELECT count(*) FROM main.sync_jobs),
                (SELECT count(*) FROM main.registered_sources WHERE source_id IS NOT ?1),
                (SELECT count(*) FROM main.source_map),
                (SELECT count(*) FROM main.source_receipts)",
            [prior.map(|p| &p.source_id)],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .ok()?;
    Some(
        counts == (old + 1, 1, mapped, mapped)
            && prior.is_none_or(|p| {
                p.source_id != body.source_id
                    && p.segment != body.segment
                    && p.job_id != body.job_id
                    && p.verify_unchanged(tx)
            }),
    )
}

fn exact(
    tx: &Transaction<'_>,
    body: &BodyAcknowledgement,
    stage: &str,
    phase: Option<&str>,
    prior_ready: Option<&MappedPrior>,
) -> Option<bool> {
    if !settings(tx, body)? || !history_matches(tx, body, prior_ready, false)? {
        return Some(false);
    }
    let witness = tx.query_row(
        "SELECT o.snapshot,j.prior_source_ids FROM main.sync_jobs j
         JOIN main.segments s ON s.id=j.segment_id AND s.revision=j.revision
         JOIN main.outbound_revisions o ON o.segment_id=s.id AND o.revision=s.revision
         JOIN main.registered_sources reg ON reg.source_id=j.new_source_id
         WHERE j.id=?1 AND j.segment_id=?2 AND j.revision=?3 AND j.title=?4 AND j.new_source_id=?5
           AND j.stage=?6 AND j.failure_phase IS ?7 AND j.old_source_ids='[]'
           AND j.attempts=0 AND j.next_attempt=0 AND j.error IS NULL
           AND o.masking_policy=4 AND o.sha256=?8 AND length(o.snapshot) BETWEEN 1 AND ?9
           AND s.state IN ('open','sealed') AND s.content_hash<>''
           AND NOT EXISTS(SELECT 1 FROM main.segment_parents)
           AND NOT EXISTS(SELECT 1 FROM main.legacy_job_snapshots)
           AND NOT EXISTS(SELECT 1 FROM main.checkpoints c WHERE c.key IN
                ('source-adoption:'||j.new_source_id,'docs-link-ownership:'||j.new_source_id,
                 'markdown-attempt-binding:'||j.id,'markdown-upload-name:'||j.id))
           AND NOT EXISTS(SELECT 1 FROM main.settings WHERE key IN
                ('docs_web_session','cold_archive_plan','cold_archive_enabled','notebook_source_names'))
           AND NOT EXISTS(SELECT 1 FROM main.segment_messages sm JOIN main.messages m ON m.id=sm.message_id
                JOIN main.conversations c ON c.id=m.conversation_id WHERE sm.segment_id=j.segment_id
                  AND c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:')",
        params![body.job_id,body.segment,body.revision,body.title,body.source_id,stage,phase,body.snapshot_sha256,MAX_SNAPSHOT],
        |r|Ok((r.get::<_,Vec<u8>>(0)?,r.get::<_,String>(1)?)),
    ).optional().ok()?;
    let Some((bytes, prior)) = witness else {
        return Some(false);
    };
    let prior: Vec<String> = serde_json::from_str(&prior).ok()?;
    let unique: HashSet<_> = prior.iter().collect();
    Some(
        prior.len() <= 50
            && prior.len() == unique.len()
            && prior_ready.is_none_or(|p| unique.contains(&p.source_id))
            && !unique.contains(&body.source_id)
            && prior.iter().all(|s| identifier(s))
            && std::str::from_utf8(&bytes).is_ok()
            && format!("{:x}", Sha256::digest(&bytes)) == body.snapshot_sha256,
    )
}

fn update_one(tx: &Transaction<'_>, sql: &str, args: impl rusqlite::Params) -> Result<()> {
    if tx.execute(sql, args).ok() == Some(1) {
        Ok(())
    } else {
        Err(CompletionError::Unconfirmed)
    }
}

fn scoped<T>(
    db: &mut Connection,
    lease: &Lease<'_>,
    expected: i64,
    apply: impl FnOnce(&Transaction<'_>) -> Result<T>,
) -> Result<T> {
    if !lease.current() || generation(db) != Some(expected) {
        return Err(CompletionError::Unconfirmed);
    }
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| CompletionError::Unconfirmed)?;
    if !lease.current() || generation(&tx) != Some(expected) {
        return Err(CompletionError::Unconfirmed);
    }
    let result = apply(&tx)?;
    if !lease.current() || generation(&tx) != Some(expected) {
        return Err(CompletionError::Unconfirmed);
    }
    tx.commit().map_err(|_| CompletionError::Unconfirmed)?;
    if !lease.current() || generation(db) != Some(expected) {
        return Err(CompletionError::Unconfirmed);
    }
    Ok(result)
}

fn linked(tx: &Transaction<'_>, body: &BodyAcknowledgement) -> Option<bool> {
    if !settings(tx, body)? {
        return Some(false);
    }
    tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.sync_jobs j
             JOIN main.registered_sources reg ON reg.source_id=j.new_source_id
             JOIN main.source_map m ON m.source_id=j.new_source_id AND m.segment_id=j.segment_id AND m.revision=j.revision
             JOIN main.source_receipts r USING(source_id,segment_id,revision)
             JOIN main.outbound_revisions o USING(segment_id,revision)
             JOIN main.segments s ON s.id=j.segment_id AND s.revision=j.revision
             WHERE j.id=?1 AND j.segment_id=?2 AND j.revision=?3 AND j.title=?4 AND j.new_source_id=?5
               AND j.stage='cleanup' AND j.old_source_ids='[]' AND r.masking_policy=4 AND r.remote_state='ready'
               AND o.masking_policy=r.masking_policy AND o.sha256=r.sha256 AND r.sha256=?6
               AND s.state IN ('open','sealed') AND s.content_hash<>'')",
        params![body.job_id,body.segment,body.revision,body.title,body.source_id,body.snapshot_sha256],
        |r|r.get(0),
    ).ok()
}

/// Complete a known resident body over the caller's single pinned connection.
/// A failure is a terminal result for this invocation, never a permission to
/// reconnect or enter a second writer. Files remain for normal exact pruning.
pub fn complete(
    db: &mut Connection,
    archive: &Path,
    lock: &File,
    resident: &mut impl ResidentSession,
) -> Result<Completion> {
    complete_in_scope(db, archive, lock, resident, None)
}

fn complete_in_scope(
    db: &mut Connection,
    archive: &Path,
    lock: &File,
    resident: &mut impl ResidentSession,
    prior: Option<&MappedPrior>,
) -> Result<Completion> {
    let body = resident.body_acknowledgement().clone();
    if !body.valid() || resident.session_nonce() != body.session_nonce || !canonical(db) {
        return Err(CompletionError::NotAdmitted);
    }
    let lease = Lease::open(archive, lock, db).ok_or(CompletionError::NotAdmitted)?;
    let expected = body.owner_generation;
    if generation(db) != Some(expected) {
        return Err(CompletionError::NotAdmitted);
    }
    scoped(db, &lease, expected, |tx| {
        if exact(tx, &body, "registered", None, prior) != Some(true) {
            return Err(CompletionError::NotAdmitted);
        }
        update_one(
            tx,
            "UPDATE main.sync_jobs SET stage='processing',failure_phase='readiness'
            WHERE id=?1 AND stage='registered'",
            [body.job_id],
        )
    })?;

    let ready = resident.wait_for_registered()?;
    if ready.source_id != body.source_id
        || ready.indexed_sha256 != body.snapshot_sha256
        || resident.body_acknowledgement() != &body
        || resident.session_nonce() != body.session_nonce
    {
        return Err(CompletionError::ProviderUnconfirmed);
    }
    scoped(db, &lease, expected, |tx| {
        if exact(tx, &body, "processing", Some("readiness"), prior) != Some(true) {
            return Err(CompletionError::Unconfirmed);
        }
        update_one(
            tx,
            "UPDATE main.sync_jobs SET stage='ready',failure_phase=NULL,error=NULL
            WHERE id=?1 AND stage='processing'",
            [body.job_id],
        )
    })?;

    scoped(db, &lease, expected, |tx| {
        if exact(tx, &body, "ready", None, prior) != Some(true) {
            return Err(CompletionError::Unconfirmed);
        }
        update_one(tx,"INSERT INTO main.source_receipts(source_id,segment_id,revision,masking_policy,sha256,verified_at,remote_state)
            VALUES(?1,?2,?3,?4,?5,?6,'ready')",
            params![body.source_id,body.segment,body.revision,POLICY,body.snapshot_sha256,now().ok_or(CompletionError::Unconfirmed)?])?;
        update_one(
            tx,
            "INSERT INTO main.source_map(segment_id,source_id,revision) VALUES(?1,?2,?3)",
            params![body.segment, body.source_id, body.revision],
        )?;
        update_one(
            tx,
            "UPDATE main.sync_jobs SET stage='cleanup',error=NULL,failure_phase=NULL
            WHERE id=?1 AND stage='ready'",
            [body.job_id],
        )
    })?;

    let inventory = resident.cleanup_inventory()?;
    if resident.body_acknowledgement() != &body
        || resident.session_nonce() != body.session_nonce
        || inventory.len() > 1024
    {
        return Err(CompletionError::ProviderUnconfirmed);
    }
    let mut seen = HashSet::new();
    if inventory
        .iter()
        .any(|row| !identifier(&row.source_id) || !seen.insert(&row.source_id))
    {
        return Err(CompletionError::ProviderUnconfirmed);
    }
    let evidence = inventory
        .iter()
        .find(|row| row.source_id == body.source_id)
        .map(|row| row.ready);
    resident.close_after_inventory()?;
    if resident.body_acknowledgement() != &body || resident.session_nonce() != body.session_nonce {
        return Err(CompletionError::ProviderUnconfirmed);
    }
    scoped(db, &lease, expected, |tx| {
        if linked(tx, &body) != Some(true)
            || (prior.is_some() && history_matches(tx, &body, prior, true) != Some(true))
        {
            return Err(CompletionError::Unconfirmed);
        }
        if prior.is_some_and(|p| {
            !inventory
                .iter()
                .any(|row| row.source_id == p.source_id && row.ready)
        }) {
            // Leave both receipts unchanged and the new source in cleanup.
            return Err(CompletionError::ProviderUnconfirmed);
        }
        if evidence != Some(true) {
            if prior.is_some() {
                // Bulk observation also refreshes unrelated receipt timestamps.
                // This scoped owner leaves cleanup for ordinary recovery.
                return Ok(if evidence.is_none() {
                    Completion::HeldMissing
                } else {
                    Completion::HeldUnready
                });
            }
            let facts = json!(
                inventory
                    .iter()
                    .map(|row| json!({"id":row.source_id,"ready":row.ready}))
                    .collect::<Vec<_>>()
            );
            observe_inventory(tx, &facts, now().ok_or(CompletionError::Unconfirmed)?)
                .map_err(|_| CompletionError::Unconfirmed)?;
            return Ok(if evidence.is_none() {
                Completion::HeldMissing
            } else {
                Completion::HeldUnready
            });
        }
        update_one(
            tx,
            "UPDATE main.sync_jobs SET stage='done',error=NULL,failure_phase=NULL,next_attempt=0
            WHERE id=?1 AND stage='cleanup'",
            [body.job_id],
        )?;
        Ok(Completion::Done)
    })
}

/// Local witness from the archive owner which made the durable claim and
/// settled the body ACK. Provider identity, nonce and digest come independently
/// from the still-connected child, not from this value.
pub struct TrackedCompletionScope {
    pub job_id: i64,
    pub segment: String,
    pub revision: i64,
    pub title: String,
    pub snapshot_sha256: String,
    pub notebook_id: String,
    pub archive_instance_id: String,
    pub storage_path: Option<String>,
    pub owner_generation: i64,
}

struct TrackedContinuation<'a> {
    body: BodyAcknowledgement,
    resident: Option<crate::tracked_sdk_upload::ResidentReady>,
    nonce: String,
    deadline: Instant,
    prior: Option<&'a ReadyPredecessor>,
    replacement: Option<&'a ReplacementPrior>,
}

impl sealed::Sealed for TrackedContinuation<'_> {}

impl ResidentSession for TrackedContinuation<'_> {
    fn session_nonce(&self) -> &str {
        &self.nonce
    }
    fn body_acknowledgement(&self) -> &BodyAcknowledgement {
        &self.body
    }
    fn wait_for_registered(&mut self) -> Result<Readiness> {
        let proof = self
            .resident
            .as_mut()
            .ok_or(CompletionError::ProviderUnconfirmed)?
            .prove(self.deadline)
            .ok_or(CompletionError::ProviderUnconfirmed)?;
        if proof.session_nonce != self.nonce {
            return Err(CompletionError::ProviderUnconfirmed);
        }
        Ok(Readiness {
            source_id: proof.source_id,
            indexed_sha256: proof.indexed_sha256,
        })
    }
    fn cleanup_inventory(&mut self) -> Result<Vec<InventorySource>> {
        self.resident
            .as_mut()
            .ok_or(CompletionError::ProviderUnconfirmed)?
            .cleanup_inventory(self.deadline)
            .map(|sources| {
                let exact_prior = self.prior.is_none_or(|p| p.matches(&sources));
                sources
                    .into_iter()
                    .map(|s| InventorySource {
                        ready: s.ready
                            && self.replacement.is_none_or(|p| {
                                if s.id == p.source_id {
                                    s.title.as_deref() == Some(p.title.as_str())
                                        && s.drive_document_id.is_none()
                                } else if s.id == self.body.source_id {
                                    s.title.as_deref() == Some(self.body.title.as_str())
                                        && s.drive_document_id.is_none()
                                } else {
                                    true
                                }
                            })
                            && self
                                .prior
                                .is_none_or(|p| s.id != p.source_id() || exact_prior),
                        source_id: s.id,
                    })
                    .collect()
            })
            .ok_or(CompletionError::ProviderUnconfirmed)
    }
    fn close_after_inventory(&mut self) -> Result<()> {
        if self
            .resident
            .take()
            .is_some_and(|resident| resident.close(self.deadline))
        {
            Ok(())
        } else {
            Err(CompletionError::ProviderUnconfirmed)
        }
    }
}

/// Production continuation after an exact resident body receipt. This
/// consumes the real transport handle; no outside caller can construct a
/// fake ResidentReady or implement the sealed readiness capability. No CLI
/// activation is implied by this entry point.
pub fn complete_tracked(
    db: &mut Connection,
    archive: &Path,
    lock: &File,
    scope: TrackedCompletionScope,
    resident: crate::tracked_sdk_upload::ResidentReady,
    deadline: Instant,
) -> Result<Completion> {
    complete_tracked_in_scope(db, archive, lock, scope, resident, deadline, None)
}

pub fn complete_tracked_with_predecessor(
    db: &mut Connection,
    archive: &Path,
    lock: &File,
    scope: TrackedCompletionScope,
    resident: crate::tracked_sdk_upload::ResidentReady,
    deadline: Instant,
    predecessor: ObservedReadyPredecessor,
) -> Result<Completion> {
    complete_tracked_in_scope(
        db,
        archive,
        lock,
        scope,
        resident,
        deadline,
        Some(predecessor),
    )
}

fn complete_tracked_in_scope(
    db: &mut Connection,
    archive: &Path,
    lock: &File,
    scope: TrackedCompletionScope,
    resident: crate::tracked_sdk_upload::ResidentReady,
    deadline: Instant,
    predecessor: Option<ObservedReadyPredecessor>,
) -> Result<Completion> {
    if Instant::now() >= deadline
        || predecessor.as_ref().is_some_and(|p| {
            p.nonce != resident.session_nonce() || p.witness.generation != scope.owner_generation
        })
        || resident.notebook_id() != scope.notebook_id
        || resident.storage_path() != scope.storage_path.as_deref()
        || resident.acknowledged_sha256() != scope.snapshot_sha256
    {
        return Err(CompletionError::NotAdmitted);
    }
    let nonce = resident.session_nonce().to_owned();
    let body = BodyAcknowledgement {
        job_id: scope.job_id,
        segment: scope.segment,
        revision: scope.revision,
        title: scope.title,
        source_id: resident.source_id().to_owned(),
        snapshot_sha256: scope.snapshot_sha256,
        notebook_id: scope.notebook_id,
        archive_instance_id: scope.archive_instance_id,
        storage_path: scope.storage_path,
        owner_generation: scope.owner_generation,
        session_nonce: nonce.clone(),
    };
    let prior = predecessor.as_ref().map(|p| &p.witness);
    let mut owner = TrackedContinuation {
        body,
        resident: Some(resident),
        nonce,
        deadline,
        prior,
        replacement: None,
    };
    complete_in_scope(db, archive, lock, &mut owner, prior.map(|p| &p.prior))
}

fn replacement_exact(
    tx: &Transaction<'_>,
    body: &BodyAcknowledgement,
    prior: &ReplacementPrior,
    stage: &str,
    phase: Option<&str>,
) -> Option<bool> {
    if !settings(tx, body)?
        || !prior.verify_old(tx)
        || !prior.matches_fresh(tx, &body.snapshot_sha256, &body.title)
        || prior.segment != body.segment
        || prior.revision >= body.revision
        || prior.source_id == body.source_id
        || prior.job_id == body.job_id
        || prior.fresh_job_id != body.job_id
        || prior.fresh_revision != body.revision
    {
        return Some(false);
    }
    let ids = serde_json::to_string(&[&prior.source_id]).ok()?;
    let row = tx.query_row(
        "SELECT o.snapshot,j.prior_source_ids FROM main.sync_jobs j
           JOIN main.segments s ON s.id=j.segment_id AND s.revision=j.revision
           JOIN main.outbound_revisions o ON o.segment_id=s.id AND o.revision=s.revision
           JOIN main.registered_sources reg ON reg.source_id=j.new_source_id
          WHERE j.id=?1 AND j.segment_id=?2 AND j.revision=?3 AND j.title=?4 AND j.new_source_id=?5
            AND j.stage=?6 AND j.failure_phase IS ?7 AND j.old_source_ids=?8
            AND j.attempts=0 AND j.next_attempt=0 AND j.error IS NULL
            AND o.masking_policy=4 AND o.sha256=?9 AND typeof(o.snapshot)='blob'
            AND length(o.snapshot) BETWEEN 1 AND ?10
            AND s.state IN ('open','sealed') AND s.content_hash<>''
            AND (SELECT count(*) FROM main.sync_jobs)=2
            AND (SELECT count(*) FROM main.segments)=1
            AND (SELECT count(*) FROM main.outbound_revisions)=2
            AND (SELECT count(*) FROM main.source_map)=1
            AND (SELECT count(*) FROM main.source_receipts)=1
            AND NOT EXISTS(SELECT 1 FROM main.registered_sources WHERE source_id NOT IN (?5,?11))
            AND NOT EXISTS(SELECT 1 FROM main.segment_parents)
            AND NOT EXISTS(SELECT 1 FROM main.legacy_job_snapshots)
            AND NOT EXISTS(SELECT 1 FROM main.checkpoints c WHERE c.key IN
                 ('source-adoption:'||j.new_source_id,'docs-link-ownership:'||j.new_source_id,
                  'markdown-attempt-binding:'||j.id,'markdown-upload-name:'||j.id))
            AND NOT EXISTS(SELECT 1 FROM main.settings WHERE key IN
                 ('docs_web_session','cold_archive_plan','cold_archive_enabled','notebook_source_names'))
            AND NOT EXISTS(SELECT 1 FROM main.segment_messages sm JOIN main.messages m ON m.id=sm.message_id
                 JOIN main.conversations c ON c.id=m.conversation_id WHERE sm.segment_id=j.segment_id
                   AND c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:')",
        params![body.job_id,body.segment,body.revision,body.title,body.source_id,stage,phase,
            ids,body.snapshot_sha256,MAX_SNAPSHOT,prior.source_id],
        |r| Ok((r.get::<_,Vec<u8>>(0)?,r.get::<_,String>(1)?)),
    ).optional().ok()?;
    let Some((bytes, inventory)) = row else {
        return Some(false);
    };
    let inventory: Vec<String> = serde_json::from_str(&inventory).ok()?;
    let unique: HashSet<_> = inventory.iter().collect();
    Some(
        inventory.len() < 49
            && inventory.len() == unique.len()
            && !unique.contains(&body.source_id)
            && unique.contains(&prior.source_id)
            && inventory.iter().all(|id| identifier(id))
            && std::str::from_utf8(&bytes).is_ok()
            && format!("{:x}", Sha256::digest(&bytes)) == body.snapshot_sha256,
    )
}

fn complete_replacement_in_scope(
    db: &mut Connection,
    archive: &Path,
    lock: &File,
    resident: &mut impl ResidentSession,
    prior: &ReplacementPrior,
) -> Result<Completion> {
    let body = resident.body_acknowledgement().clone();
    if !body.valid() || resident.session_nonce() != body.session_nonce || !canonical(db) {
        return Err(CompletionError::NotAdmitted);
    }
    let lease = Lease::open(archive, lock, db).ok_or(CompletionError::NotAdmitted)?;
    let expected = body.owner_generation;
    scoped(db, &lease, expected, |tx| {
        if replacement_exact(tx, &body, prior, "registered", None) != Some(true) {
            return Err(CompletionError::NotAdmitted);
        }
        update_one(
            tx,
            "UPDATE main.sync_jobs SET stage='processing',failure_phase='readiness'
            WHERE id=?1 AND stage='registered'",
            [body.job_id],
        )
    })?;

    let same = |r: &dyn ResidentSession| {
        r.body_acknowledgement() == &body && r.session_nonce() == body.session_nonce
    };
    let ready = resident.wait_for_registered()?;
    if !same(resident)
        || ready.source_id != body.source_id
        || ready.indexed_sha256 != body.snapshot_sha256
    {
        return Err(CompletionError::ProviderUnconfirmed);
    }
    if !lease.current() || generation(db) != Some(expected) {
        return Err(CompletionError::Unconfirmed);
    }
    let inventory = resident.cleanup_inventory()?;
    let mut unique = HashSet::new();
    if !same(resident)
        || inventory.len() > 50
        || inventory
            .iter()
            .any(|r| !identifier(&r.source_id) || !unique.insert(&r.source_id))
        || !inventory
            .iter()
            .any(|r| r.source_id == body.source_id && r.ready)
        || !inventory
            .iter()
            .any(|r| r.source_id == prior.source_id && r.ready)
    {
        return Err(CompletionError::ProviderUnconfirmed);
    }
    resident.close_after_inventory()?;
    if !same(resident) {
        return Err(CompletionError::ProviderUnconfirmed);
    }
    scoped(db, &lease, expected, |tx| {
        if replacement_exact(tx, &body, prior, "processing", Some("readiness")) != Some(true) {
            return Err(CompletionError::Unconfirmed);
        }
        update_one(tx,
            "INSERT INTO main.source_receipts(source_id,segment_id,revision,masking_policy,sha256,verified_at,remote_state)
             VALUES(?1,?2,?3,4,?4,?5,'ready')",
            params![body.source_id,body.segment,body.revision,body.snapshot_sha256,
                now().ok_or(CompletionError::Unconfirmed)?])?;
        update_one(
            tx,
            "UPDATE main.source_map SET source_id=?1,revision=?2
            WHERE segment_id=?3 AND source_id=?4 AND revision=?5",
            params![
                body.source_id,
                body.revision,
                body.segment,
                prior.source_id,
                prior.revision
            ],
        )?;
        update_one(
            tx,
            "UPDATE main.sync_jobs SET stage='cleanup',error=NULL,failure_phase=NULL
            WHERE id=?1 AND stage='processing' AND failure_phase='readiness'",
            [body.job_id],
        )?;
        if !prior.verify_old_history(tx) {
            return Err(CompletionError::Unconfirmed);
        }
        Ok(Completion::CleanupPending)
    })
}

/// Known same-resident replacement: no DELETE, mapping rollback or retry.
/// After CAS the only success means cleanup is still pending.
pub fn complete_tracked_replacement(
    db: &mut Connection,
    archive: &Path,
    lock: &File,
    scope: TrackedCompletionScope,
    resident: crate::tracked_sdk_upload::ResidentReady,
    deadline: Instant,
    prior: &ReplacementPrior,
) -> Result<Completion> {
    if Instant::now() >= deadline
        || resident.notebook_id() != scope.notebook_id
        || resident.storage_path() != scope.storage_path.as_deref()
        || resident.acknowledged_sha256() != scope.snapshot_sha256
    {
        return Err(CompletionError::NotAdmitted);
    }
    let nonce = resident.session_nonce().to_owned();
    let body = BodyAcknowledgement {
        job_id: scope.job_id,
        segment: scope.segment,
        revision: scope.revision,
        title: scope.title,
        source_id: resident.source_id().to_owned(),
        snapshot_sha256: scope.snapshot_sha256,
        notebook_id: scope.notebook_id,
        archive_instance_id: scope.archive_instance_id,
        storage_path: scope.storage_path,
        owner_generation: scope.owner_generation,
        session_nonce: nonce.clone(),
    };
    let mut owner = TrackedContinuation {
        body,
        resident: Some(resident),
        nonce,
        deadline,
        prior: None,
        replacement: Some(prior),
    };
    complete_replacement_in_scope(db, archive, lock, &mut owner, prior)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::{self, DirBuilder, OpenOptions},
        os::unix::fs::{DirBuilderExt, OpenOptionsExt},
        sync::atomic::{AtomicU64, Ordering},
    };

    static NONCE: AtomicU64 = AtomicU64::new(0);
    struct Scratch(PathBuf);
    impl Scratch {
        fn create() -> Self {
            let candidate = std::env::temp_dir().join(format!(
                "memory-registered-completion-{}-{}",
                std::process::id(),
                NONCE.fetch_add(1, Ordering::Relaxed)
            ));
            DirBuilder::new().mode(0o700).create(&candidate).unwrap();
            Self(candidate)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct Fixture {
        db: Connection,
        lock: File,
        path: PathBuf,
        body: BodyAcknowledgement,
        _scratch: Scratch,
    }

    impl Fixture {
        fn new() -> Self {
            let scratch = Scratch::create();
            let path = scratch.0.join("archive.sqlite");
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
                .unwrap();
            let db = Connection::open(&path).unwrap();
            db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA trusted_schema=OFF; PRAGMA foreign_keys=ON;").unwrap();
            db.execute_batch(BASE).unwrap();
            db.execute_batch(REVISIONS).unwrap();
            db.pragma_update(None, "user_version", 3).unwrap();
            let lock = OpenOptions::new()
                .write(true)
                .read(true)
                .create_new(true)
                .mode(0o600)
                .open(suffixed(&path, ".sync.lock"))
                .unwrap();
            flock(&lock, FlockOperation::NonBlockingLockExclusive).unwrap();
            let bytes = b"Approved synthetic Markdown.\n";
            let digest = format!("{:x}", Sha256::digest(bytes));
            let title = format!("SEG-001-r1-{}.md", &digest[..16]);
            for (key, value) in [
                ("notebook_id", "synthetic-book"),
                ("archive_instance_id", "synthetic-archive"),
            ] {
                db.execute(
                    "INSERT INTO settings VALUES(?,?)",
                    params![key, json!(value).to_string()],
                )
                .unwrap();
            }
            db.execute(
                "INSERT INTO segments(id,state,revision,created_at,content_hash)
                VALUES('SEG-001','open',1,'2026-01-01T00:00:00Z','seed')",
                [],
            )
            .unwrap();
            db.execute(
                "INSERT INTO outbound_revisions VALUES('SEG-001',1,4,?1,?2)",
                params![digest, bytes],
            )
            .unwrap();
            db.execute("INSERT INTO registered_sources VALUES('source-first')", [])
                .unwrap();
            db.execute("INSERT INTO sync_jobs(id,segment_id,revision,title,stage,new_source_id,prior_source_ids)
                VALUES(1,'SEG-001',1,?,'registered','source-first','[]')",[&title]).unwrap();
            let body = BodyAcknowledgement {
                job_id: 1,
                segment: "SEG-001".into(),
                revision: 1,
                title,
                source_id: "source-first".into(),
                snapshot_sha256: digest,
                notebook_id: "synthetic-book".into(),
                archive_instance_id: "synthetic-archive".into(),
                storage_path: None,
                owner_generation: generation(&db).unwrap(),
                session_nonce: "ab".repeat(16),
            };
            Self {
                db,
                lock,
                path,
                body,
                _scratch: scratch,
            }
        }

        fn state(&self) -> (String, Option<String>, i64, i64) {
            self.db
                .query_row(
                    "SELECT stage,failure_phase,(SELECT count(*) FROM source_receipts),
                   (SELECT count(*) FROM source_map) FROM sync_jobs",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .unwrap()
        }

        fn session(&self, fault: Fault) -> Offline {
            Offline {
                path: self.path.clone(),
                body: self.body.clone(),
                resident_nonce: self.body.session_nonce.clone(),
                calls: vec![],
                fault,
            }
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Fault {
        None,
        Unknown,
        WrongSource,
        WrongDigest,
        WaitAba,
        DifferentSession,
        InventoryAba,
        Missing,
        Unready,
        Duplicate,
        UnknownInventory,
        Close,
    }

    struct Offline {
        path: PathBuf,
        body: BodyAcknowledgement,
        resident_nonce: String,
        calls: Vec<&'static str>,
        fault: Fault,
    }

    fn rebound(path: &Path) {
        let writer = Connection::open(path).unwrap();
        writer
            .execute("INSERT INTO settings VALUES('notebook_identity','{}')", [])
            .unwrap();
        writer
            .execute("DELETE FROM settings WHERE key='notebook_identity'", [])
            .unwrap();
    }

    impl sealed::Sealed for Offline {}

    impl ResidentSession for Offline {
        fn session_nonce(&self) -> &str {
            &self.resident_nonce
        }
        fn body_acknowledgement(&self) -> &BodyAcknowledgement {
            &self.body
        }
        fn wait_for_registered(&mut self) -> Result<Readiness> {
            self.calls.push("wait");
            let observer = Connection::open(&self.path).unwrap();
            assert_eq!(observer.query_row(
                "SELECT stage,failure_phase,(SELECT count(*) FROM source_map) FROM sync_jobs",[],
                |r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,i64>(2)?)),
            ).unwrap(),("processing".into(),"readiness".into(),0));
            if self.fault == Fault::WaitAba {
                rebound(&self.path);
            }
            if self.fault == Fault::DifferentSession {
                self.resident_nonce = "cd".repeat(16);
            }
            if self.fault == Fault::Unknown {
                return Err(CompletionError::ProviderUnconfirmed);
            }
            Ok(Readiness {
                source_id: if self.fault == Fault::WrongSource {
                    "different-source".into()
                } else {
                    self.body.source_id.clone()
                },
                indexed_sha256: if self.fault == Fault::WrongDigest {
                    "a".repeat(64)
                } else {
                    self.body.snapshot_sha256.clone()
                },
            })
        }
        fn cleanup_inventory(&mut self) -> Result<Vec<InventorySource>> {
            self.calls.push("inventory");
            let observer = Connection::open(&self.path).unwrap();
            assert_eq!(observer.query_row(
                "SELECT stage,(SELECT sha256 FROM source_receipts),(SELECT source_id FROM source_map) FROM sync_jobs",[],
                |r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?)),
            ).unwrap(),("cleanup".into(),self.body.snapshot_sha256.clone(),self.body.source_id.clone()));
            if self.fault == Fault::InventoryAba {
                rebound(&self.path);
            }
            if self.fault == Fault::UnknownInventory {
                return Err(CompletionError::ProviderUnconfirmed);
            }
            let row = InventorySource {
                source_id: self.body.source_id.clone(),
                ready: self.fault != Fault::Unready,
            };
            Ok(match self.fault {
                Fault::Missing => vec![],
                Fault::Duplicate => vec![row.clone(), row],
                _ => vec![row],
            })
        }
        fn close_after_inventory(&mut self) -> Result<()> {
            self.calls.push("close");
            if self.fault == Fault::Close {
                return Err(CompletionError::ProviderUnconfirmed);
            }
            Ok(())
        }
    }

    #[test]
    fn mapped_history_uses_exact_live_receipt_and_safe_cleanup_holds() {
        for (prior_inventory_ready, fresh_inventory_ready, expected) in [
            (true, true, Ok(Completion::Done)),
            (false, true, Err(CompletionError::ProviderUnconfirmed)),
            (true, false, Ok(Completion::HeldUnready)),
        ] {
            let mut f = Fixture::new();
            let body = b"Previously indexed synthetic Markdown.\n";
            let digest = format!("{:x}", Sha256::digest(body));
            let title = format!("SEG-002-r1-{}.md", &digest[..16]);
            f.db.execute_batch(
                "UPDATE sync_jobs SET stage='pending',new_source_id=NULL,prior_source_ids=NULL WHERE id=1;
                 DELETE FROM registered_sources;
                 INSERT INTO segments(id,state,revision,created_at,content_hash)
                 VALUES('SEG-002','sealed',1,'2026-01-01T00:00:00Z','placeholder');
                 INSERT INTO conversations(id,external_id,platform,account,models) VALUES('old-c','old','chatgpt','local','[]');
                 INSERT INTO messages(id,conversation_id,native_id,sequence,role,kind,text,timestamp,content_hash)
                 VALUES('old-m','old-c','old-m',1,'user','text','sample','2026-01-01T00:00:01Z','synthetic');
                 INSERT INTO segment_messages VALUES('SEG-002','old-m',1);"
            ).unwrap();
            let created = "2026-01-01T00:00:00Z";
            let original =
                crate::local_archive_build::original_digest(&f.db, "SEG-002", created).unwrap();
            f.db.execute(
                "UPDATE segments SET content_hash=?1 WHERE id='SEG-002'",
                [original],
            )
            .unwrap();
            f.db.execute(
                "INSERT INTO outbound_revisions VALUES('SEG-002',1,4,?1,?2)",
                params![digest, body],
            )
            .unwrap();
            f.db.execute("INSERT INTO sync_jobs(id,segment_id,revision,title,stage,new_source_id,prior_source_ids)
                VALUES(2,'SEG-002',1,?1,'done','source-old','[]')", [&title]).unwrap();
            f.db.execute(
                "INSERT INTO source_map VALUES('SEG-002','source-old',1)",
                [],
            )
            .unwrap();
            f.db.execute(
                "INSERT INTO source_receipts VALUES('source-old','SEG-002',1,4,?1,17.125,'ready')",
                [&digest],
            )
            .unwrap();
            let prior = ReadyPredecessor::read(&f.db, 1, "SEG-001").unwrap();
            assert!(prior.matches(&[Source {
                id: "source-old".into(),
                title: Some(title),
                ready: true,
                drive_document_id: None
            }]));
            f.db.execute_batch(
                r#"INSERT INTO registered_sources VALUES('source-first');
                 UPDATE sync_jobs SET stage='registered',new_source_id='source-first',
                     prior_source_ids='["source-old"]' WHERE id=1;"#,
            )
            .unwrap();
            let mut resident = ExistingFixture {
                body: f.body.clone(),
                prior_inventory_ready,
                fresh_inventory_ready,
            };
            assert_eq!(
                complete_in_scope(
                    &mut f.db,
                    &f.path,
                    &f.lock,
                    &mut resident,
                    Some(&prior.prior)
                ),
                expected
            );
            assert!(prior.prior.verify_unchanged(&f.db));
            let stage: String =
                f.db.query_row("SELECT stage FROM sync_jobs WHERE id=1", [], |r| r.get(0))
                    .unwrap();
            assert_eq!(
                stage,
                if expected == Ok(Completion::Done) {
                    "done"
                } else {
                    "cleanup"
                }
            );
        }
    }

    struct ExistingFixture {
        body: BodyAcknowledgement,
        prior_inventory_ready: bool,
        fresh_inventory_ready: bool,
    }
    impl sealed::Sealed for ExistingFixture {}
    impl ResidentSession for ExistingFixture {
        fn session_nonce(&self) -> &str {
            &self.body.session_nonce
        }
        fn body_acknowledgement(&self) -> &BodyAcknowledgement {
            &self.body
        }
        fn wait_for_registered(&mut self) -> Result<Readiness> {
            Ok(Readiness {
                source_id: self.body.source_id.clone(),
                indexed_sha256: self.body.snapshot_sha256.clone(),
            })
        }
        fn cleanup_inventory(&mut self) -> Result<Vec<InventorySource>> {
            Ok(vec![
                InventorySource {
                    source_id: "source-old".into(),
                    ready: self.prior_inventory_ready,
                },
                InventorySource {
                    source_id: self.body.source_id.clone(),
                    ready: self.fresh_inventory_ready,
                },
            ])
        }
        fn close_after_inventory(&mut self) -> Result<()> {
            Ok(())
        }
    }

    fn replacement_fixture() -> (Fixture, ReplacementPrior) {
        let mut f = Fixture::new();
        f.db.execute_batch(
            r#"DELETE FROM registered_sources;
             DELETE FROM outbound_revisions;
             DELETE FROM sync_jobs;
             UPDATE segments SET revision=2 WHERE id='SEG-001';
             INSERT INTO conversations(id,external_id,platform,account,models) VALUES('rep','rep','chatgpt','local','[]');
             INSERT INTO messages(id,conversation_id,native_id,sequence,role,kind,text,timestamp,content_hash)
                VALUES('rep-m','rep','rep-m',1,'user','text','fresh synthetic message',NULL,'synthetic');
             INSERT INTO segment_messages VALUES('SEG-001','rep-m',1);
             INSERT INTO segment_metadata VALUES('SEG-001','rep',
                '{"id":"rep","external_id":"rep","platform":"chatgpt","account":"local","title":null,"models":[],"project":null,"created_at":null,"updated_at":null,"source_url":null}');
             INSERT INTO source_map VALUES('SEG-001','old-source',1);"#
        ).unwrap();
        let original =
            crate::local_archive_build::original_digest(&f.db, "SEG-001", "2026-01-01T00:00:00Z")
                .unwrap();
        f.db.execute(
            "UPDATE segments SET content_hash=?1 WHERE id='SEG-001'",
            [original],
        )
        .unwrap();
        for revision in [1, 2] {
            let marker = crate::local_archive_build::receipt(&f.db, "SEG-001", revision).unwrap();
            let raw = format!(
                "---\nschema: 1\nsegment_id: SEG-001\nmasking_policy: 4\narchive_receipt: {marker}\ntimezone: Asia/Ulaanbaatar\n---\n\n# SEG-001\n\nSynthetic revision {revision}\n"
            );
            let sha = format!("{:x}", Sha256::digest(&raw));
            let title = format!("SEG-001-r{revision}-{}.md", &sha[..16]);
            f.db.execute(
                "INSERT INTO outbound_revisions VALUES('SEG-001',?1,4,?2,?3)",
                params![revision, sha, raw.as_bytes()],
            )
            .unwrap();
            if revision == 1 {
                f.db.execute("INSERT INTO sync_jobs(id,segment_id,revision,title,stage,new_source_id,prior_source_ids)
                   VALUES(1,'SEG-001',1,?1,'done','old-source','[]')", [title]).unwrap();
                f.db.execute("INSERT INTO source_receipts VALUES('old-source','SEG-001',1,4,?1,42.125,'ready')", [sha]).unwrap();
                f.db.execute("INSERT INTO registered_sources VALUES('old-source')", [])
                    .unwrap();
            } else {
                f.db.execute(
                    "INSERT INTO sync_jobs(id,segment_id,revision,title) VALUES(2,'SEG-001',2,?1)",
                    [&title],
                )
                .unwrap();
                f.body.job_id = 2;
                f.body.revision = 2;
                f.body.title = title;
                f.body.snapshot_sha256 = sha;
            }
        }
        let prior =
            crate::first_publication_baseline::read_replacement_baseline(&f.db, "SEG-001", 2, 2)
                .unwrap();
        f.db.execute_batch(r#"INSERT INTO registered_sources VALUES('source-first');
             UPDATE sync_jobs SET stage='registered',new_source_id='source-first',
             old_source_ids='["old-source"]',prior_source_ids='["foreign","old-source"]' WHERE id=2;"#).unwrap();
        (f, prior)
    }

    #[test]
    fn replacement_only_links_exact_ready_body_and_keeps_old_cleanup_pending() {
        for case in [
            "confirmed",
            "missing-old",
            "unready-new",
            "wrong-digest",
            "generation",
            "stale-old",
            "stale-fresh",
        ] {
            let (mut f, prior) = replacement_fixture();
            let mut remote = ReplacementFixture {
                body: f.body.clone(),
                path: f.path.clone(),
                case,
                calls: vec![],
            };
            if case == "stale-old" {
                f.db.execute(
                    "UPDATE source_receipts SET verified_at=99 WHERE source_id='old-source'",
                    [],
                )
                .unwrap();
            }
            if case == "stale-fresh" {
                f.db.execute("UPDATE messages SET text='changed after approval'", [])
                    .unwrap();
            }
            let got =
                complete_replacement_in_scope(&mut f.db, &f.path, &f.lock, &mut remote, &prior);
            let (source, revision): (String, i64) =
                f.db.query_row(
                    "SELECT source_id,revision FROM source_map WHERE segment_id='SEG-001'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            if case == "confirmed" {
                assert_eq!(got, Ok(Completion::CleanupPending));
                assert_eq!((source.as_str(), revision), ("source-first", 2));
                assert!(!prior.verify_old(&f.db));
                assert!(prior.verify_old_history(&f.db));
                assert_eq!(remote.calls, ["wait", "inventory", "close"]);
                assert_eq!(
                    f.db.query_row(
                        "SELECT stage,old_source_ids FROM sync_jobs WHERE id=2",
                        [],
                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    )
                    .unwrap(),
                    ("cleanup".into(), r#"["old-source"]"#.into())
                );
                assert!(
                    complete_replacement_in_scope(&mut f.db, &f.path, &f.lock, &mut remote, &prior)
                        .is_err()
                );
                assert_eq!(remote.calls, ["wait", "inventory", "close"]);
            } else {
                assert!(got.is_err(), "{case}");
                assert_eq!((source.as_str(), revision), ("old-source", 1));
                assert_eq!(
                    f.db.query_row("SELECT count(*) FROM source_receipts", [], |r| r
                        .get::<_, i64>(0))
                        .unwrap(),
                    1
                );
                if matches!(case, "stale-old" | "stale-fresh") {
                    assert!(remote.calls.is_empty());
                }
            }
        }
    }

    struct ReplacementFixture {
        body: BodyAcknowledgement,
        path: PathBuf,
        case: &'static str,
        calls: Vec<&'static str>,
    }
    impl sealed::Sealed for ReplacementFixture {}
    impl ResidentSession for ReplacementFixture {
        fn session_nonce(&self) -> &str {
            &self.body.session_nonce
        }
        fn body_acknowledgement(&self) -> &BodyAcknowledgement {
            &self.body
        }
        fn wait_for_registered(&mut self) -> Result<Readiness> {
            self.calls.push("wait");
            Ok(Readiness {
                source_id: self.body.source_id.clone(),
                indexed_sha256: if self.case == "wrong-digest" {
                    "a".repeat(64)
                } else {
                    self.body.snapshot_sha256.clone()
                },
            })
        }
        fn cleanup_inventory(&mut self) -> Result<Vec<InventorySource>> {
            self.calls.push("inventory");
            let mut rows = vec![InventorySource {
                source_id: self.body.source_id.clone(),
                ready: self.case != "unready-new",
            }];
            if self.case != "missing-old" {
                rows.push(InventorySource {
                    source_id: "old-source".into(),
                    ready: true,
                });
            }
            Ok(rows)
        }
        fn close_after_inventory(&mut self) -> Result<()> {
            self.calls.push("close");
            if self.case == "generation" {
                rebound(&self.path);
            }
            Ok(())
        }
    }

    #[test]
    fn positive_registered_body_waits_links_and_finishes_once() {
        let mut f = Fixture::new();
        let mut resident = f.session(Fault::None);
        assert_eq!(
            complete(&mut f.db, &f.path, &f.lock, &mut resident),
            Ok(Completion::Done)
        );
        assert_eq!(resident.calls, ["wait", "inventory", "close"]);
        assert_eq!(f.state(), ("done".into(), None, 1, 1));
        assert_eq!(
            complete(&mut f.db, &f.path, &f.lock, &mut resident),
            Err(CompletionError::NotAdmitted)
        );
        assert_eq!(resident.calls, ["wait", "inventory", "close"]);
    }

    #[test]
    fn body_ack_is_not_readiness_or_retry_authority() {
        for fault in [
            Fault::Unknown,
            Fault::WrongDigest,
            Fault::WrongSource,
            Fault::WaitAba,
            Fault::DifferentSession,
        ] {
            let mut f = Fixture::new();
            let mut resident = f.session(fault);
            assert!(complete(&mut f.db, &f.path, &f.lock, &mut resident).is_err());
            assert_eq!(resident.calls, ["wait"]);
            assert_eq!(
                f.state(),
                ("processing".into(), Some("readiness".into()), 0, 0)
            );
        }
    }

    #[test]
    fn held_inventory_keeps_the_committed_evidence_and_never_resends() {
        for (fault, expected, stage, remote) in [
            (
                Fault::Missing,
                Ok(Completion::HeldMissing),
                "missing",
                "missing",
            ),
            (
                Fault::Unready,
                Ok(Completion::HeldUnready),
                "cleanup",
                "unready",
            ),
            (
                Fault::Duplicate,
                Err(CompletionError::ProviderUnconfirmed),
                "cleanup",
                "ready",
            ),
            (
                Fault::UnknownInventory,
                Err(CompletionError::ProviderUnconfirmed),
                "cleanup",
                "ready",
            ),
            (
                Fault::InventoryAba,
                Err(CompletionError::Unconfirmed),
                "cleanup",
                "ready",
            ),
            (
                Fault::Close,
                Err(CompletionError::ProviderUnconfirmed),
                "cleanup",
                "ready",
            ),
        ] {
            let mut f = Fixture::new();
            let mut resident = f.session(fault);
            assert_eq!(
                complete(&mut f.db, &f.path, &f.lock, &mut resident),
                expected
            );
            let calls = if matches!(fault, Fault::Duplicate | Fault::UnknownInventory) {
                vec!["wait", "inventory"]
            } else {
                vec!["wait", "inventory", "close"]
            };
            assert_eq!(resident.calls, calls);
            assert_eq!(f.state(), (stage.into(), None, 1, 1));
            let actual: String =
                f.db.query_row("SELECT remote_state FROM source_receipts", [], |r| r.get(0))
                    .unwrap();
            assert_eq!(actual, remote);
        }
    }

    #[test]
    fn refuses_pre_ack_generation_change_and_non_exact_durable_rows() {
        let mut f = Fixture::new();
        let mut resident = f.session(Fault::None);
        rebound(&f.path);
        assert_eq!(
            complete(&mut f.db, &f.path, &f.lock, &mut resident),
            Err(CompletionError::NotAdmitted)
        );
        assert!(resident.calls.is_empty());
        assert_eq!(f.state(), ("registered".into(), None, 0, 0));
        for mutation in [
            "UPDATE outbound_revisions SET snapshot=x'31'",
            "UPDATE sync_jobs SET old_source_ids='[\"old\"]'",
            "UPDATE sync_jobs SET prior_source_ids='[\"source-first\"]'",
            "INSERT INTO checkpoints VALUES('markdown-attempt-binding:1','{}')",
            "DELETE FROM registered_sources",
        ] {
            let mut f = Fixture::new();
            f.db.execute(mutation, []).unwrap();
            let mut resident = f.session(Fault::None);
            assert!(complete(&mut f.db, &f.path, &f.lock, &mut resident).is_err());
            assert!(resident.calls.is_empty());
            assert_eq!(f.state(), ("registered".into(), None, 0, 0));
        }
    }

    #[test]
    #[ignore = "requires installed pinned SDK with isolated resident MockTransport fixture"]
    fn tracked_real_sdk_continuation_uses_same_registered_archive_lease() {
        use crate::tracked_sdk_upload::ResidentUpload;
        use std::time::Duration;

        let python = std::env::var_os("AI_MEMORY_TEST_RESIDENT_PYTHON").unwrap();
        let state = PathBuf::from(std::env::var_os("AI_MEMORY_TEST_RESIDENT_STATE").unwrap());
        let fault = std::env::var("AI_MEMORY_TEST_COMPLETION_FAULT").ok();
        if let Some(fault) = &fault {
            assert!(matches!(fault.as_str(), "wrong-source" | "wrong-content"));
            fs::write(state.join(fault), []).unwrap();
        }
        let mut fixture = Fixture::new();
        let bytes = b"synthetic approved resident bytes\n";
        let digest = format!("{:x}", Sha256::digest(bytes));
        let title = format!("SEG-001-r1-{}.md", &digest[..16]);
        fixture
            .db
            .execute(
                "UPDATE main.settings SET value=?1 WHERE key='notebook_id'",
                [json!("notebook-1").to_string()],
            )
            .unwrap();
        fixture
            .db
            .execute(
                "UPDATE main.outbound_revisions SET snapshot=?1,sha256=?2",
                params![bytes, digest],
            )
            .unwrap();
        fixture
            .db
            .execute("DELETE FROM main.registered_sources", [])
            .unwrap();
        fixture
            .db
            .execute(
                "UPDATE main.sync_jobs SET stage='uploading',new_source_id=NULL,title=?1",
                [&title],
            )
            .unwrap();
        let expected = generation(&fixture.db).unwrap();
        let deadline = Instant::now() + Duration::from_secs(12);
        let upload =
            ResidentUpload::open(Path::new(&python), "notebook-1", None, deadline).unwrap();
        let (sources, witness) = upload.inventory();
        assert!(sources.is_empty());
        let ready=upload.upload_for_readiness(witness,&title,bytes,&digest,deadline,|source| {
            assert_eq!(source,"aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee");
            let tx=fixture.db.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
            assert_eq!(generation(&tx),Some(expected));
            assert_eq!(tx.execute("INSERT INTO main.registered_sources VALUES(?1)",[source]).unwrap(),1);
            assert_eq!(tx.execute(
                "UPDATE main.sync_jobs SET new_source_id=?1 WHERE id=1 AND stage='uploading' AND new_source_id IS NULL",
                [source],
            ).unwrap(),1);
            tx.commit().unwrap();
            // The offline HTTP fixture independently checks this marker at
            // SDK body start. The actual durable SQL claim has already committed.
            fs::write(state.join("grant"),source).unwrap();
            true
        }).unwrap();
        let source = ready.source_id().to_owned();
        assert_eq!(generation(&fixture.db), Some(expected));
        assert_eq!(fixture.db.execute(
            "UPDATE main.sync_jobs SET stage='registered' WHERE id=1 AND stage='uploading' AND new_source_id=?1",
            [&source],
        ).unwrap(),1);
        assert_eq!(fixture.state(), ("registered".into(), None, 0, 0));
        let result = complete_tracked(
            &mut fixture.db,
            &fixture.path,
            &fixture.lock,
            TrackedCompletionScope {
                job_id: 1,
                segment: "SEG-001".into(),
                revision: 1,
                title,
                snapshot_sha256: digest.clone(),
                notebook_id: "notebook-1".into(),
                archive_instance_id: "synthetic-archive".into(),
                storage_path: None,
                owner_generation: expected,
            },
            ready,
            deadline,
        );
        let events = fs::read_to_string(state.join("sdk-events")).unwrap();
        if fault.is_some() {
            assert_eq!(result, Err(CompletionError::ProviderUnconfirmed));
            assert_eq!(
                fixture.state(),
                ("processing".into(), Some("readiness".into()), 0, 0)
            );
            assert_eq!(
                events.lines().collect::<Vec<_>>(),
                ["register", "start", "body", "readiness", "readback"]
            );
        } else {
            assert_eq!(result, Ok(Completion::Done));
            assert_eq!(fixture.state(), ("done".into(), None, 1, 1));
            assert_eq!(
                fixture
                    .db
                    .query_row(
                        "SELECT source_id,sha256 FROM main.source_receipts",
                        [],
                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    )
                    .unwrap(),
                (source, digest)
            );
            assert_eq!(
                events.lines().collect::<Vec<_>>(),
                [
                    "register",
                    "start",
                    "body",
                    "readiness",
                    "readback",
                    "cleanup"
                ]
            );
        }
    }
}
