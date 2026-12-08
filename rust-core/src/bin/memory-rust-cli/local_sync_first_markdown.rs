//! Pre-effect selection of one already-approved ordinary initial Markdown job.
//! The retained lease is an archive witness, not provider authority.
#![allow(dead_code)] // wired only when the real publication coordinator is complete

use super::{
    BASE, QUERY_FAILURE, REVISIONS, directory, live_show,
    local_sync_stale::{companions, named_private, version, work_file},
    lock_named, open_lock, private, same_directory, schema, suffix,
};
use memory_rust_catalog::first_publication_baseline::{
    MappedPrior, ReplacementPrior, UnapprovedReplacement, read_baseline, read_replacement_baseline,
    read_unapproved_baseline, read_unapproved_replacement,
};
use memory_rust_catalog::{
    archive_status::optional_setting, local_archive_build::original_digest, valid_archive,
};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, config::DbConfig,
};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsString,
    fs::{self, File},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const MAX_BYTES: usize = 16 * 1024 * 1024;
const CHANGED: &str = "first_markdown_archive_changed";
type Identity = (u64, u64);

#[derive(PartialEq, Eq)]
pub(super) struct FirstMarkdownWitness {
    pub(super) job_id: i64,
    pub(super) segment: String,
    pub(super) revision: i64,
    pub(super) title: String,
    pub(super) sha256: String,
    pub(super) original_hash: String,
    pub(super) snapshot: Vec<u8>,
    pub(super) notebook: String,
    pub(super) instance: String,
    pub(super) storage: Option<String>,
    pub(super) prior: Option<MappedPrior>,
    pub(super) replacement: Option<(ReplacementPrior, String)>,
    binding: Vec<(String, String)>,
}

fn hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

// The approved snapshot is selected by the exact existing digest and title.
// This shape check is not a masking oracle or an authorization to upload.
fn snapshot_header(snapshot: &[u8], segment: &str) -> bool {
    let Ok(text) = std::str::from_utf8(snapshot) else {
        return false;
    };
    let mut lines = text.splitn(8, '\n');
    lines.next() == Some("---")
        && matches!(lines.next(), Some("schema: 1" | "schema: 2"))
        && lines.next() == Some(format!("segment_id: {segment}").as_str())
        && lines.next() == Some("masking_policy: 3")
        && lines
            .next()
            .and_then(|line| line.strip_prefix("archive_receipt: "))
            .is_some_and(|receipt| hex(receipt, 64))
        && lines.next() == Some("timezone: Asia/Ulaanbaatar")
        && lines.next() == Some("---")
        && lines.next().is_some_and(|body| !body.is_empty())
}

fn eligible(tx: &Transaction<'_>) -> Result<Option<FirstMarkdownWitness>, &'static str> {
    valid_archive(tx)?;
    let reference = Connection::open_in_memory().map_err(|_| QUERY_FAILURE)?;
    reference.execute_batch(BASE).map_err(|_| QUERY_FAILURE)?;
    reference
        .execute_batch(REVISIONS)
        .map_err(|_| QUERY_FAILURE)?;
    if schema(tx).map_err(|_| QUERY_FAILURE)? != schema(&reference).map_err(|_| QUERY_FAILURE)? {
        return Ok(None);
    }
    let notebook = optional_setting(tx, "notebook_id").ok_or(QUERY_FAILURE)?;
    let instance = optional_setting(tx, "archive_instance_id").ok_or(QUERY_FAILURE)?;
    let storage = optional_setting(tx, "storage_path").ok_or(QUERY_FAILURE)?;
    let Some(notebook) = notebook.as_ref().and_then(|v| v.as_str()).filter(|s| {
        (1..=128).contains(&s.len())
            && s.as_bytes()[0].is_ascii_alphanumeric()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    }) else {
        return Ok(None);
    };
    let Some(instance) = instance
        .as_ref()
        .and_then(|v| v.as_str())
        .filter(|s| hex(s, 32))
    else {
        return Ok(None);
    };
    let storage = match storage {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(path))
            if Path::new(&path).is_absolute() && path.len() <= 4096 && !path.contains('\0') =>
        {
            Some(path)
        }
        _ => return Ok(None),
    };
    let row = tx.query_row(
        "SELECT j.id,j.segment_id,j.revision,j.title,o.sha256,s.content_hash,o.snapshot,s.created_at
         FROM main.sync_jobs j
         JOIN main.segments s ON s.id=j.segment_id AND s.revision=j.revision
         JOIN main.outbound_revisions o ON o.segment_id=s.id AND o.revision=s.revision
         WHERE j.stage='pending' AND j.id>0 AND j.revision>0
           AND j.attempts=0 AND j.next_attempt=0 AND j.old_source_ids='[]'
           AND j.new_source_id IS NULL AND j.prior_source_ids IS NULL
           AND j.error IS NULL AND j.failure_phase IS NULL
           AND s.state IN ('open','sealed') AND typeof(s.content_hash)='text'
           AND o.masking_policy=3 AND typeof(o.snapshot)='blob' AND length(o.snapshot) BETWEEN 1 AND ?1
           AND EXISTS(SELECT 1 FROM main.segment_messages sm WHERE sm.segment_id=s.id)
           AND NOT EXISTS(SELECT 1 FROM main.messages msg
                        LEFT JOIN main.conversations c ON c.id=msg.conversation_id
                WHERE c.id IS NULL OR (c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:')
                   OR NOT EXISTS(SELECT 1 FROM main.segment_messages sm
                       WHERE sm.message_id=msg.id))
           AND NOT EXISTS(SELECT 1 FROM main.legacy_job_snapshots)
           AND NOT EXISTS(SELECT 1 FROM main.segment_parents)
           AND NOT EXISTS(SELECT 1 FROM main.checkpoints cp WHERE NOT EXISTS(
                 SELECT 1 FROM main.messages m WHERE cp.key='message-version:' || m.id))
           AND NOT EXISTS(SELECT 1 FROM main.settings WHERE
               key IN ('docs_web_session','cold_archive_plan','cold_archive_enabled','notebook_source_names')
               OR (key='sync_preflight_errors' AND value!='[]')
               OR (key='tui_auto_sync' AND value NOT IN ('null','false')))",
        [MAX_BYTES],
        |r| Ok((
            r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?,
            r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, String>(5)?,
            r.get::<_, Vec<u8>>(6)?, r.get::<_, String>(7)?,
        )),
    ).optional().map_err(|_| QUERY_FAILURE)?;
    let Some((job_id, segment, revision, title, sha256, original_hash, snapshot, created)) = row
    else {
        return Ok(None);
    };
    if !segment
        .strip_prefix("SEG-")
        .is_some_and(|s| (3..=18).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()))
        || !hex(&sha256, 64)
        || title != format!("{segment}-r{revision}-{}.md", &sha256[..16])
        || format!("{:x}", Sha256::digest(&snapshot)) != sha256
        || !snapshot_header(&snapshot, &segment)
        || !hex(&original_hash, 64)
        || original_digest(tx, &segment, &created).as_deref() != Some(original_hash.as_str())
    {
        return Ok(None);
    }
    {
        let mut check = tx
            .prepare("PRAGMA main.foreign_key_check")
            .map_err(|_| QUERY_FAILURE)?;
        if check
            .query([])
            .map_err(|_| QUERY_FAILURE)?
            .next()
            .map_err(|_| QUERY_FAILURE)?
            .is_some()
        {
            return Ok(None);
        }
    }
    let (prior, replacement) = match read_baseline(tx, &segment, job_id) {
        Some(prior) => (prior, None),
        None => {
            let Some(old) = read_replacement_baseline(tx, &segment, revision, job_id) else {
                return Ok(None);
            };
            let Some(binding) = memory_rust_catalog::local_sync_prequeue::scope_digest(tx)
                .map_err(|_| QUERY_FAILURE)?
            else {
                return Ok(None);
            };
            (None, Some((old, binding)))
        }
    };
    let binding = tx
        .prepare(
            "SELECT key,value FROM main.settings WHERE key IN
         ('archive_instance_id','notebook_id','notebook_identity','notebook_login_profile',
          'storage_path','docs_web_session','tui_auto_sync','cold_archive_plan','receipt_key')
         ORDER BY key",
        )
        .map_err(|_| QUERY_FAILURE)?
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map_err(|_| QUERY_FAILURE)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| QUERY_FAILURE)?;
    if binding.iter().any(|(_, raw)| {
        raw.len() > 65_536
            || raw.contains('\0')
            || serde_json::from_str::<serde_json::Value>(raw).is_err()
    }) {
        return Ok(None);
    }
    Ok(Some(FirstMarkdownWitness {
        job_id,
        segment,
        revision,
        title,
        sha256,
        original_hash,
        snapshot,
        notebook: notebook.into(),
        instance: instance.into(),
        storage,
        prior,
        replacement,
        binding,
    }))
}

struct PreparedWork {
    workspace_path: PathBuf,
    workspace: File,
    work_path: PathBuf,
    work: File,
    identity: Identity,
}

struct Owner {
    archive: PathBuf,
    parent: File,
    leaf: OsString,
    lock_leaf: OsString,
    lock: File,
    identity: Identity,
    sidecars: [Identity; 2],
    prepared: Option<PreparedWork>,
    uid: u32,
}

impl Owner {
    fn names_stable(&self) -> bool {
        self.archive
            .parent()
            .is_some_and(|path| same_directory(&self.parent, path))
            && named_private(&self.parent, &self.leaf, self.uid).ok() == Some(Some(self.identity))
            && lock_named(&self.parent, &self.lock_leaf, &self.lock, self.uid)
            && companions(&self.parent, &self.leaf, self.uid) == Some(Some(self.sidecars))
            && self.prepared.as_ref().is_none_or(|p| {
                same_directory(&p.workspace, &p.workspace_path)
                    && same_directory(&p.work, &p.work_path)
            })
    }
    fn file_stable(&self, witness: &FirstMarkdownWitness) -> bool {
        self.prepared.as_ref().is_some_and(|p| {
            work_file(&p.work, &witness.title, &witness.snapshot, self.uid).ok()
                == Some(Some(p.identity))
        })
    }
}

pub(super) struct FirstMarkdownLease<W = FirstMarkdownWitness> {
    db: Connection,
    owner: Owner,
    witness: W,
    generation: i64,
}

pub(super) struct FirstMarkdownParts<'a> {
    pub(super) connection: &'a mut Connection,
    pub(super) lock: &'a File,
    pub(super) archive: &'a Path,
    pub(super) identity: Identity,
    pub(super) generation: i64,
    pub(super) witness: &'a FirstMarkdownWitness,
}

impl<W: Eq> FirstMarkdownLease<W> {
    pub(super) fn witness(&self) -> &W {
        &self.witness
    }
    pub(super) fn archive(&self) -> &Path {
        &self.owner.archive
    }
    pub(super) fn identity(&self) -> Identity {
        self.owner.identity
    }
    pub(super) fn generation(&self) -> i64 {
        self.generation
    }
    pub(super) fn lock(&self) -> &File {
        &self.owner.lock
    }

    fn revalidate_with(
        &mut self,
        read: fn(&Transaction<'_>) -> Result<Option<W>, &'static str>,
        file: fn(&Owner, &W) -> bool,
    ) -> Result<Transaction<'_>, &'static str> {
        if !self.owner.names_stable() || version(&self.db) != Some(self.generation) {
            return Err(CHANGED);
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| CHANGED)?;
        if read(&tx)?.as_ref() != Some(&self.witness)
            || !file(&self.owner, &self.witness)
            || !self.owner.names_stable()
            || version(&tx) != Some(self.generation)
        {
            return Err(CHANGED);
        }
        Ok(tx)
    }
}

impl FirstMarkdownLease {
    /// Recheck the entire pending witness under the retained owner.
    pub(super) fn revalidate(&mut self) -> Result<Transaction<'_>, &'static str> {
        self.revalidate_with(eligible, Owner::file_stable)
    }

    /// Borrow the pinned connection and lock for the next verified stage.
    /// This is not an approval check: use revalidate before first claim, then
    /// the next transaction's own journal-specific checks after any effects.
    pub(super) fn parts(&mut self) -> FirstMarkdownParts<'_> {
        FirstMarkdownParts {
            connection: &mut self.db,
            lock: &self.owner.lock,
            archive: &self.owner.archive,
            identity: self.owner.identity,
            generation: self.generation,
            witness: &self.witness,
        }
    }
}

fn select_with<W: Eq>(
    path: &Path,
    read: fn(&Transaction<'_>) -> Result<Option<W>, &'static str>,
    work: fn(&Path, u32, &W) -> Result<Option<PreparedWork>, &'static str>,
    file: fn(&Owner, &W) -> bool,
) -> Result<Option<FirstMarkdownLease<W>>, &'static str> {
    let uid = rustix::process::geteuid().as_raw();
    if uid == 0 || !fs::canonicalize(path).is_ok_and(|candidate| candidate == path) {
        return Ok(None);
    }
    let (Ok(meta), Some(parent_path), Some(leaf)) =
        (path.symlink_metadata(), path.parent(), path.file_name())
    else {
        return Ok(None);
    };
    if !private(&meta, uid) {
        return Ok(None);
    }
    let Some(parent) = directory(parent_path, uid) else {
        return Ok(None);
    };
    let initial_sidecars = companions(&parent, leaf, uid).ok_or(QUERY_FAILURE)?;
    let identity = (meta.dev(), meta.ino());
    let witness = match live_show::inspect_cli_owner_at(path, identity, read) {
        Some(Ok(Some(witness))) => witness,
        Some(Ok(None)) | None => return Ok(None),
        Some(Err(error)) => return Err(error),
    };
    let prepared = work(path, uid, &witness)?;
    let lock_leaf = suffix(leaf, ".sync.lock");
    let lock = open_lock(&parent, &lock_leaf, uid).ok_or(CHANGED)?;
    let base_stable = || {
        same_directory(&parent, parent_path)
            && named_private(&parent, leaf, uid).ok() == Some(Some(identity))
            && lock_named(&parent, &lock_leaf, &lock, uid)
    };
    if !base_stable() {
        return Err(CHANGED);
    }
    let mut db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| CHANGED)?;
    db.busy_timeout(Duration::from_millis(250))
        .map_err(|_| CHANGED)?;
    db.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
        .map_err(|_| CHANGED)?;
    db.execute_batch("PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL;")
        .map_err(|_| CHANGED)?;
    let initial_deadline = Instant::now() + Duration::from_secs(4);
    db.progress_handler(1000, Some(move || Instant::now() >= initial_deadline));
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| CHANGED)?;
    let Some(Some(sidecars)) = companions(&parent, leaf, uid) else {
        return Err(CHANGED);
    };
    if tx
        .pragma_query_value(None, "journal_mode", |r| r.get::<_, String>(0))
        .ok()
        .as_deref()
        != Some("wal")
        || initial_sidecars.is_some_and(|old| old != sidecars)
        || !base_stable()
        || read(&tx)?.as_ref() != Some(&witness)
    {
        return Err(CHANGED);
    }
    let generation = version(&tx).ok_or(CHANGED)?;
    let owner = Owner {
        archive: path.into(),
        parent,
        leaf: leaf.into(),
        lock_leaf,
        lock,
        identity,
        sidecars,
        prepared,
        uid,
    };
    if !owner.names_stable() || !file(&owner, &witness) {
        return Err(CHANGED);
    }
    tx.rollback().map_err(|_| CHANGED)?;
    db.progress_handler(0, None::<fn() -> bool>);
    if !owner.names_stable() || !file(&owner, &witness) || version(&db) != Some(generation) {
        return Err(CHANGED);
    }
    Ok(Some(FirstMarkdownLease {
        db,
        owner,
        witness,
        generation,
    }))
}

fn pin_prepared_work(
    path: &Path,
    uid: u32,
    witness: &FirstMarkdownWitness,
) -> Result<Option<PreparedWork>, &'static str> {
    let workspace_path = path.with_file_name(suffix(path.file_name().ok_or(CHANGED)?, ".files"));
    let work_path = workspace_path.join("sync");
    let workspace = directory(&workspace_path, uid).ok_or(CHANGED)?;
    let work = directory(&work_path, uid).ok_or(CHANGED)?;
    if [&workspace, &work]
        .iter()
        .any(|f| !f.metadata().is_ok_and(|m| m.mode() & 0o7777 == 0o700))
    {
        return Err(CHANGED);
    }
    let identity = work_file(&work, &witness.title, &witness.snapshot, uid)
        .map_err(|_| CHANGED)?
        .ok_or(CHANGED)?;
    Ok(Some(PreparedWork {
        workspace_path,
        workspace,
        work_path,
        work,
        identity,
    }))
}

pub(super) fn select(path: &Path) -> Result<Option<FirstMarkdownLease>, &'static str> {
    select_with(path, eligible, pin_prepared_work, Owner::file_stable)
}

#[derive(PartialEq, Eq)]
pub(super) struct UnapprovedMarkdownWitness {
    pub(super) target: memory_rust_catalog::local_sync_prequeue::Target,
    pub(super) notebook: String,
    pub(super) instance: String,
    pub(super) storage: Option<String>,
    pub(super) binding: String,
    pub(super) prior: Option<MappedPrior>,
    pub(super) replacement: Option<UnapprovedReplacement>,
}

fn unapproved(tx: &Transaction<'_>) -> Result<Option<UnapprovedMarkdownWitness>, &'static str> {
    valid_archive(tx)?;
    let reference = Connection::open_in_memory().map_err(|_| QUERY_FAILURE)?;
    reference.execute_batch(BASE).map_err(|_| QUERY_FAILURE)?;
    reference
        .execute_batch(REVISIONS)
        .map_err(|_| QUERY_FAILURE)?;
    if schema(tx).map_err(|_| QUERY_FAILURE)? != schema(&reference).map_err(|_| QUERY_FAILURE)? {
        return Ok(None);
    }
    let known = |key| optional_setting(tx, key).ok_or(QUERY_FAILURE);
    let notebook_setting = known("notebook_id")?;
    let instance_setting = known("archive_instance_id")?;
    let storage = match known("storage_path")? {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(path))
            if Path::new(&path).is_absolute() && path.len() <= 4096 && !path.contains('\0') =>
        {
            Some(path)
        }
        _ => return Ok(None),
    };
    let Some(notebook) = notebook_setting
        .as_ref()
        .and_then(|v| v.as_str())
        .filter(|s| {
            (1..=128).contains(&s.len())
                && s.as_bytes()[0].is_ascii_alphanumeric()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
    else {
        return Ok(None);
    };
    let Some(instance) = instance_setting
        .as_ref()
        .and_then(|v| v.as_str())
        .filter(|s| hex(s, 32))
    else {
        return Ok(None);
    };
    let row = tx.query_row(
        "SELECT s.id,s.revision,s.content_hash,s.created_at FROM main.segments s
         WHERE s.state IN ('open','sealed') AND s.revision>0
           AND typeof(s.content_hash)='text' AND s.content_hash!=''
           AND EXISTS(SELECT 1 FROM main.segment_messages WHERE segment_id=s.id)
           AND NOT EXISTS(SELECT 1 FROM main.messages m LEFT JOIN main.conversations c ON c.id=m.conversation_id
                WHERE c.id IS NULL OR (c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:')
                   OR NOT EXISTS(SELECT 1 FROM main.segment_messages sm WHERE sm.message_id=m.id))
           AND NOT EXISTS(SELECT 1 FROM main.sync_jobs j WHERE j.segment_id=s.id AND j.revision=s.revision)
           AND NOT EXISTS(SELECT 1 FROM main.outbound_revisions o WHERE o.segment_id=s.id AND o.revision=s.revision)
           AND NOT EXISTS(SELECT 1 FROM main.legacy_job_snapshots)
           AND NOT EXISTS(SELECT 1 FROM main.segment_parents)
           AND NOT EXISTS(SELECT 1 FROM main.checkpoints c WHERE NOT EXISTS(
                 SELECT 1 FROM main.messages m WHERE c.key='message-version:'||m.id))
           AND NOT EXISTS(SELECT 1 FROM main.settings WHERE
               key IN ('docs_web_session','cold_archive_plan','cold_archive_enabled','notebook_source_names')
               OR (key='sync_preflight_errors' AND value!='[]')
               OR (key='tui_auto_sync' AND value NOT IN ('null','false')))",
        [], |r| Ok((r.get::<_,String>(0)?,r.get::<_,i64>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?)),
    ).optional().map_err(|_| QUERY_FAILURE)?;
    use memory_rust_catalog::local_sync_prequeue::Target;
    let target = if let Some((segment, revision, original_hash, created)) = row {
        if !segment
            .strip_prefix("SEG-")
            .is_some_and(|s| (3..=18).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()))
            || !hex(&original_hash, 64)
            || original_digest(tx, &segment, &created).as_deref() != Some(original_hash.as_str())
        {
            return Ok(None);
        }
        Target::Built {
            segment,
            revision,
            original_hash,
        }
    } else {
        use memory_rust_catalog::local_archive_build::{
            replacement_input_work_proof, unbuilt_input_digest,
        };
        if let Some(input) = unbuilt_input_digest(tx)? {
            Target::Unbuilt { input }
        } else if let Some((input, (old_title, old_sha256))) = replacement_input_work_proof(tx)? {
            Target::PriorAppend {
                input,
                old_title,
                old_sha256,
            }
        } else {
            return Ok(None);
        }
    };
    {
        let mut check = tx
            .prepare("PRAGMA main.foreign_key_check")
            .map_err(|_| QUERY_FAILURE)?;
        if check
            .query([])
            .map_err(|_| QUERY_FAILURE)?
            .next()
            .map_err(|_| QUERY_FAILURE)?
            .is_some()
        {
            return Ok(None);
        }
    }
    let Some(binding) =
        memory_rust_catalog::local_sync_prequeue::scope_digest(tx).map_err(|_| QUERY_FAILURE)?
    else {
        return Ok(None);
    };
    let (prior, replacement) = match &target {
        Target::Built { segment, .. } => match read_unapproved_baseline(tx, segment) {
            Some(prior) => (prior, None),
            None => {
                let Some(old) = read_unapproved_replacement(tx, segment) else {
                    return Ok(None);
                };
                (None, Some(old))
            }
        },
        Target::Unbuilt { .. } | Target::PriorAppend { .. } => (None, None),
    };
    Ok(Some(UnapprovedMarkdownWitness {
        target,
        notebook: notebook.into(),
        instance: instance.into(),
        storage,
        binding,
        prior,
        replacement,
    }))
}

fn known_prior_file(work: &File, title: &str, digest: &str, uid: u32) -> bool {
    let leaf = std::ffi::OsStr::new(title);
    let Ok(Some(identity)) = named_private(work, leaf, uid) else {
        return false;
    };
    let Ok(file) = rustix::fs::openat(
        work,
        leaf,
        rustix::fs::OFlags::RDONLY
            | rustix::fs::OFlags::NOFOLLOW
            | rustix::fs::OFlags::NONBLOCK
            | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    ) else {
        return false;
    };
    let file = File::from(file);
    if !file.metadata().is_ok_and(|m| {
        private(&m, uid) && (m.dev(), m.ino()) == identity && m.len() <= 2 * 1024 * 1024
    }) {
        return false;
    }
    use std::io::Read;
    let mut bytes = Vec::new();
    file.take(2 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .is_ok()
        && !bytes.is_empty()
        && bytes.len() <= 2 * 1024 * 1024
        && format!("{:x}", Sha256::digest(&bytes)) == digest
        && named_private(work, leaf, uid).ok() == Some(Some(identity))
}

impl UnapprovedMarkdownWitness {
    fn old_work(&self) -> Option<(&str, &str)> {
        if let memory_rust_catalog::local_sync_prequeue::Target::PriorAppend {
            old_title,
            old_sha256,
            ..
        } = &self.target
        {
            return Some((old_title, old_sha256));
        }
        self.replacement
            .as_ref()
            .map(UnapprovedReplacement::work_proof)
            .or_else(|| {
                self.prior
                    .as_ref()
                    .map(|p| (p.title.as_str(), p.sha256.as_str()))
            })
    }
}

fn clean_unapproved_work(archive: &Path, uid: u32, prior: Option<(&str, &str)>) -> bool {
    let Some(leaf) = archive.file_name() else {
        return false;
    };
    let workspace_path = archive.with_file_name(suffix(leaf, ".files"));
    match workspace_path.symlink_metadata() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return true,
        Err(_) => return false,
        Ok(_) => (),
    }
    let Some(workspace) = directory(&workspace_path, uid) else {
        return false;
    };
    if !workspace
        .metadata()
        .is_ok_and(|m| m.mode() & 0o7777 == 0o700)
    {
        return false;
    }
    let work_path = workspace_path.join("sync");
    match work_path.symlink_metadata() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return same_directory(&workspace, &workspace_path);
        }
        Err(_) => return false,
        Ok(_) => (),
    }
    let Some(work) = directory(&work_path, uid) else {
        return false;
    };
    work.metadata().is_ok_and(|m| m.mode() & 0o7777 == 0o700)
        && rustix::fs::Dir::read_from(&work).is_ok_and(|mut files| {
            files.all(|entry| {
                entry.is_ok_and(|entry| {
                    let name = entry.file_name().to_bytes();
                    matches!(name, b"." | b"..")
                        || prior.is_some_and(|(title, digest)| {
                            name == title.as_bytes() && known_prior_file(&work, title, digest, uid)
                        })
                })
            })
        })
        && same_directory(&workspace, &workspace_path)
        && same_directory(&work, &work_path)
}

fn pin_unapproved_work(
    path: &Path,
    uid: u32,
    witness: &UnapprovedMarkdownWitness,
) -> Result<Option<PreparedWork>, &'static str> {
    if !clean_unapproved_work(path, uid, witness.old_work()) {
        return Err(CHANGED);
    }
    Ok(None)
}

fn unapproved_work_stable(owner: &Owner, witness: &UnapprovedMarkdownWitness) -> bool {
    owner.prepared.is_none() && clean_unapproved_work(&owner.archive, owner.uid, witness.old_work())
}

impl FirstMarkdownLease<UnapprovedMarkdownWitness> {
    pub(super) fn revalidate(&mut self) -> Result<Transaction<'_>, &'static str> {
        self.revalidate_with(unapproved, unapproved_work_stable)
    }
}

pub(super) fn select_unapproved(
    path: &Path,
) -> Result<Option<FirstMarkdownLease<UnapprovedMarkdownWitness>>, &'static str> {
    select_with(
        path,
        unapproved,
        pin_unapproved_work,
        unapproved_work_stable,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;
    use std::{
        os::unix::fs::{DirBuilderExt, PermissionsExt},
        sync::atomic::{AtomicU64, Ordering},
    };

    const CREATED: &str = "2026-12-07T11:00:00+08:00";

    struct Fixture {
        dir: PathBuf,
        archive: PathBuf,
        work: PathBuf,
        bytes: Vec<u8>,
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
    fn fixture() -> Fixture {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let dir = parent.join(format!(
            "first-markdown-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let archive = dir.join("archive.sqlite");
        let db = Connection::open(&archive).unwrap();
        fs::set_permissions(&archive, fs::Permissions::from_mode(0o600)).unwrap();
        db.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF;",
        )
        .unwrap();
        db.execute_batch(BASE).unwrap();
        db.execute_batch(REVISIONS).unwrap();
        db.pragma_update(None, "user_version", memory_rust_catalog::SCHEMA_VERSION)
            .unwrap();
        db.execute_batch(
            "INSERT INTO settings VALUES('archive_instance_id',json_quote('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'));
             INSERT INTO settings VALUES('notebook_id',json_quote('synthetic-notebook'));
             INSERT INTO conversations(id,external_id,platform,account,title,models)
             VALUES('chat','original','chatgpt','synthetic','local archive','[]');
             INSERT INTO messages(id,conversation_id,native_id,sequence,role,kind,text,content_hash)
             VALUES('msg','chat','msg',1,'user','text','safe fixture','original');"
        ).unwrap();
        db.execute(
            "INSERT INTO segments VALUES('SEG-001','open',1,?,'dirty',2)",
            [CREATED],
        )
        .unwrap();
        db.execute("INSERT INTO segment_messages VALUES('SEG-001','msg',0)", [])
            .unwrap();
        let hash = original_digest(&db, "SEG-001", CREATED).unwrap();
        db.execute("UPDATE segments SET content_hash=?", [&hash])
            .unwrap();
        let bytes = format!("---\nschema: 2\nsegment_id: SEG-001\nmasking_policy: 3\narchive_receipt: {}\ntimezone: Asia/Ulaanbaatar\n---\n\n# SEG-001\n\nSafe mock\n", "a".repeat(64)).into_bytes();
        let sha = format!("{:x}", Sha256::digest(&bytes));
        let title = format!("SEG-001-r1-{}.md", &sha[..16]);
        db.execute(
            "INSERT INTO outbound_revisions VALUES('SEG-001',1,3,?,?)",
            params![sha, bytes],
        )
        .unwrap();
        db.execute(
            "INSERT INTO sync_jobs(segment_id,revision,title) VALUES('SEG-001',1,?)",
            [&title],
        )
        .unwrap();
        let sync = dir.join("archive.sqlite.files/sync");
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&sync)
            .unwrap();
        let work = sync.join(title);
        fs::write(&work, &bytes).unwrap();
        fs::set_permissions(&work, fs::Permissions::from_mode(0o600)).unwrap();
        Fixture {
            dir,
            archive,
            work,
            bytes,
        }
    }
    fn legacy_db(f: &Fixture) -> Connection {
        Connection::open(&f.archive).unwrap()
    }
    fn stage(db: &Connection) -> String {
        db.query_row("SELECT stage FROM sync_jobs", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn admitted_witness_holds_exact_flock_and_no_sql_changes() {
        if rustix::process::geteuid().as_raw() == 0 {
            return;
        }
        let f = fixture();
        let mut lease = select(&f.archive).unwrap().unwrap();
        assert_eq!(lease.witness().snapshot, f.bytes);
        assert_eq!(lease.witness().job_id, 1);
        assert_eq!(lease.witness().notebook, "synthetic-notebook");
        assert_eq!(lease.witness().segment, "SEG-001");
        assert_eq!(lease.witness().revision, 1);
        let equiv = select(&f.archive);
        assert!(matches!(equiv, Err(CHANGED)));
        let tx = lease.revalidate().unwrap();
        assert_eq!(stage(&tx), "pending");
        tx.rollback().unwrap();
        let generation = lease.generation();
        let parts = lease.parts();
        assert_eq!(version(parts.connection), Some(generation));
        assert_eq!(stage(parts.connection), "pending");
        assert_eq!(fs::read(&f.work).unwrap(), f.bytes);
        drop(lease);
        assert!(select(&f.archive).unwrap().is_some());
    }

    #[test]
    fn alternate_publish_paths_decline_before_acquiring_lease() {
        if rustix::process::geteuid().as_raw() == 0 {
            return;
        }
        for variant in [
            "UPDATE sync_jobs SET stage='uncertain'",
            "UPDATE sync_jobs SET new_source_id='old'",
            "UPDATE sync_jobs SET prior_source_ids='[]'",
            "UPDATE sync_jobs SET old_source_ids='[\"old\"]'",
            "UPDATE sync_jobs SET attempts=1",
            "UPDATE sync_jobs SET next_attempt=9999999999",
            "UPDATE segments SET content_hash=''",
            "UPDATE segments SET revision=2",
            "UPDATE messages SET text='changed without refresh'",
            "UPDATE outbound_revisions SET masking_policy=2",
            "UPDATE outbound_revisions SET snapshot=x'666f72676564'",
            "UPDATE sync_jobs SET title='other.md'",
            "UPDATE conversations SET external_id='dot:local'",
            "DELETE FROM segment_messages",
            "INSERT INTO source_map VALUES('SEG-001','old',1)",
            "INSERT INTO registered_sources VALUES('old')",
            "INSERT INTO settings VALUES('docs_web_session','true')",
            "INSERT INTO settings VALUES('notebook_source_names','true')",
            "INSERT INTO settings VALUES('cold_archive_plan','{}')",
            "INSERT INTO settings VALUES('sync_preflight_errors','[1]')",
            "INSERT INTO checkpoints VALUES('remote-uncertain:SEG-001','true')",
            "CREATE TRIGGER fail AFTER UPDATE ON segments BEGIN SELECT 1; END;",
        ] {
            let f = fixture();
            legacy_db(&f).execute_batch(variant).unwrap();
            assert!(matches!(select(&f.archive), Ok(None)), "{variant}");
            assert!(
                !f.archive.with_extension("sqlite.sync.lock").exists(),
                "{variant}"
            );
            assert_eq!(fs::read(&f.work).unwrap(), f.bytes);
        }
    }

    #[test]
    fn exact_existing_ready_mapping_is_retained_and_revalidated() {
        if rustix::process::geteuid().as_raw() == 0 {
            return;
        }
        let f = fixture();
        let db = legacy_db(&f);
        db.execute_batch(
            "INSERT INTO conversations(id,external_id,platform,account,title,models)
             VALUES('prior','prior','chatgpt','synthetic','prior ready','[]');
             INSERT INTO messages(id,conversation_id,native_id,sequence,role,kind,text,content_hash)
             VALUES('prior-msg','prior','prior-msg',1,'user','text','mapped raw','original');",
        )
        .unwrap();
        db.execute(
            "INSERT INTO segments VALUES('SEG-002','sealed',1,?,'old',2)",
            [CREATED],
        )
        .unwrap();
        db.execute(
            "INSERT INTO segment_messages VALUES('SEG-002','prior-msg',0)",
            [],
        )
        .unwrap();
        let original = original_digest(&db, "SEG-002", CREATED).unwrap();
        let approved = b"immutable prior Markdown witness";
        let sha = format!("{:x}", Sha256::digest(approved));
        let title = format!("SEG-002-r1-{}.md", &sha[..16]);
        db.execute(
            "UPDATE segments SET content_hash=? WHERE id='SEG-002'",
            [&original],
        )
        .unwrap();
        db.execute(
            "INSERT INTO outbound_revisions VALUES('SEG-002',1,3,?,?)",
            params![sha, approved.as_slice()],
        )
        .unwrap();
        db.execute(
            "INSERT INTO sync_jobs(segment_id,revision,title,stage,new_source_id,prior_source_ids)
                VALUES('SEG-002',1,?,'done','mapped-id','[]')",
            [&title],
        )
        .unwrap();
        db.execute_batch(
            "INSERT INTO source_map VALUES('SEG-002','mapped-id',1);
             INSERT INTO source_receipts SELECT 'mapped-id','SEG-002',1,3,sha256,123.0,'ready'
                FROM outbound_revisions WHERE segment_id='SEG-002';
             INSERT INTO registered_sources VALUES('mapped-id');",
        )
        .unwrap();
        let mut lease = select(&f.archive).unwrap().unwrap();
        let witness = lease.witness().prior.as_ref().unwrap().clone();
        assert_eq!(witness.source_id, "mapped-id");
        assert_eq!(witness.title, title);
        assert_eq!(witness.sha256, sha);
        assert_eq!(witness.original_hash, original);
        let tx = lease.revalidate().unwrap();
        assert!(witness.verify_unchanged(&tx));
        tx.rollback().unwrap();
        db.execute(
            "UPDATE source_receipts SET remote_state='unready' WHERE source_id='mapped-id'",
            [],
        )
        .unwrap();
        assert!(matches!(lease.revalidate(), Err(CHANGED)));
        drop(lease);
        assert!(matches!(select(&f.archive), Ok(None)));
        db.execute(
            "UPDATE source_receipts SET remote_state='ready' WHERE source_id='mapped-id'",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO segment_messages VALUES('SEG-001','prior-msg',1)",
            [],
        )
        .unwrap();
        assert!(matches!(select(&f.archive), Ok(None)));
        db.execute(
            "DELETE FROM segment_messages WHERE segment_id='SEG-001' AND message_id='prior-msg'",
            [],
        )
        .unwrap();
        assert!(select(&f.archive).unwrap().is_some());
        assert_eq!(fs::read(&f.work).unwrap(), f.bytes);
        assert_eq!(
            db.query_row(
                "SELECT stage FROM sync_jobs WHERE segment_id='SEG-002'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "done"
        );
    }

    #[test]
    fn unapproved_leaf_pins_same_lock_without_writing_output_or_queue() {
        if rustix::process::geteuid().as_raw() == 0 {
            return;
        }
        let f = fixture();
        let outside = legacy_db(&f);
        // Built production segments carry a frozen conversation row.
        outside
            .execute_batch(
                "INSERT INTO segment_metadata SELECT 'SEG-001',id,json_object(
                 'id',id,'external_id',external_id,'platform',platform,'account',account,
                 'title',title,'models',json(models),'project',project,'created_at',created_at,
                 'updated_at',updated_at,'source_url',source_url) FROM conversations WHERE id='chat';",
            )
            .unwrap();
        let original = original_digest(&outside, "SEG-001", CREATED).unwrap();
        outside
            .execute("UPDATE segments SET content_hash=?", [&original])
            .unwrap();
        outside
            .execute_batch("DELETE FROM sync_jobs; DELETE FROM outbound_revisions;")
            .unwrap();
        let work = f.archive.with_extension("sqlite.files");
        fs::remove_dir_all(&work).unwrap();
        assert!(matches!(select(&f.archive), Ok(None)));
        let mut lease = select_unapproved(&f.archive).unwrap().unwrap();
        assert_eq!(
            lease.witness().target,
            memory_rust_catalog::local_sync_prequeue::Target::Built {
                segment: "SEG-001".to_owned(),
                revision: 1,
                original_hash: original,
            }
        );
        assert_eq!(lease.witness().notebook, "synthetic-notebook");
        assert!(!work.exists());
        assert!(matches!(select_unapproved(&f.archive), Err(CHANGED)));
        let tx = lease.revalidate().unwrap();
        for alias in [
            "sync_jobs",
            "outbound_revisions",
            "source_map",
            "source_receipts",
        ] {
            assert_eq!(
                tx.query_row(&format!("SELECT count(*) FROM main.{alias}"), [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                0
            );
        }
        tx.rollback().unwrap();
        outside
            .execute(
                "UPDATE settings SET value=json_quote('another') WHERE key='notebook_id'",
                [],
            )
            .unwrap();
        outside.execute("UPDATE settings SET value=json_quote('synthetic-notebook') WHERE key='notebook_id'", []).unwrap();
        assert!(matches!(lease.revalidate(), Err(CHANGED)));
        drop(lease);
        let mut lease = select_unapproved(&f.archive).unwrap().unwrap();
        // No publication data may suddenly appear under the chosen owner,
        // even if its archival SQL generation did not change.
        let output = work.join("sync");
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&output)
            .unwrap();
        fs::write(output.join("unexpected.md"), b"other owner's bytes").unwrap();
        assert!(matches!(lease.revalidate(), Err(CHANGED)));
        assert_eq!(
            fs::read(output.join("unexpected.md")).unwrap(),
            b"other owner's bytes"
        );
    }

    #[test]
    fn unapproved_refuses_approved_and_special_scope_before_lock() {
        if rustix::process::geteuid().as_raw() == 0 {
            return;
        }
        for mutation in [
            "INSERT INTO settings VALUES('docs_web_session','true')",
            "INSERT INTO settings VALUES('cold_archive_plan','{}')",
            "INSERT INTO settings VALUES('notebook_source_names','true')",
            "UPDATE messages SET text='edited behind original hash'",
            "UPDATE segments SET content_hash=''",
            "UPDATE conversations SET external_id='dot:local'",
            "INSERT INTO source_map VALUES('SEG-001','known-source',1)",
            "INSERT INTO checkpoints VALUES('remote-uncertain:SEG-001','true')",
        ] {
            let f = fixture();
            assert!(matches!(select_unapproved(&f.archive), Ok(None)));
            let mut sql = String::from("DELETE FROM sync_jobs; DELETE FROM outbound_revisions;");
            sql.push_str(mutation);
            legacy_db(&f).execute_batch(&sql).unwrap();
            assert!(
                matches!(select_unapproved(&f.archive), Ok(None)),
                "{mutation}"
            );
            assert!(
                !f.archive.with_extension("sqlite.sync.lock").exists(),
                "{mutation}"
            );
            assert_eq!(fs::read(&f.work).unwrap(), f.bytes);
        }
    }

    #[test]
    fn rebound_generation_and_named_file_changes_are_not_replayed() {
        if rustix::process::geteuid().as_raw() == 0 {
            return;
        }
        let f = fixture();
        let mut lease = select(&f.archive).unwrap().unwrap();
        let other = legacy_db(&f);
        other
            .execute(
                "UPDATE settings SET value=json_quote('other') WHERE key='notebook_id'",
                [],
            )
            .unwrap();
        other.execute("UPDATE settings SET value=json_quote('synthetic-notebook') WHERE key='notebook_id'", []).unwrap();
        assert!(matches!(lease.revalidate(), Err(CHANGED)));
        assert_eq!(stage(&other), "pending");
        drop(lease);
        let mut lease = select(&f.archive).unwrap().unwrap();
        let moved = f.work.with_extension("saved");
        fs::rename(&f.work, &moved).unwrap();
        fs::write(&f.work, &f.bytes).unwrap();
        fs::set_permissions(&f.work, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(matches!(lease.revalidate(), Err(CHANGED)));
        assert_eq!(stage(&other), "pending");
        drop(lease);
        let mut lease = select(&f.archive).unwrap().unwrap();
        fs::rename(&f.archive, f.dir.join("different.sqlite")).unwrap();
        assert!(matches!(lease.revalidate(), Err(CHANGED)));
    }
}
