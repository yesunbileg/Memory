//! Inputs for the first publication owner. The installed launcher is not
//! connected until policy, claim, resident SDK and completion compose.
use std::{
    fs::{self, File},
    io::Read,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use rustix::fs::{SealFlags, fcntl_get_seals};

use memory_rust_catalog::{
    first_publication_baseline::{
        MappedPrior, ReplacementPrior, UnapprovedReplacement, read_baseline,
        read_replacement_baseline, read_unapproved_baseline,
    },
    local_archive_build::original_digest,
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::{
    append_fresh_wire::append_snapshot_files::Scope,
    finish_cleanup_wire::{
        open_scoped_owner, scoped_owner_transaction, scoped_owner_transaction_mut,
    },
    first_publication_policy::{ResidentPolicy3, installed_native_policy},
};
use memory_rust_catalog::{
    local_archive_build::{
        build_first_unprepared_in_transaction, build_replacement_in_transaction,
        replacement_input_work_proof, unbuilt_input_digest,
    },
    local_sync_prequeue::{
        Error as QueueError, NativeDraftPolicy, Target, enqueue_one, supports_current_publication,
    },
};

const MAX_SNAPSHOT: i64 = 2 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Packet {
    pub version: u8,
    pub parent_pid: u32,
    pub archive: PathBuf,
    pub device: u64,
    pub inode: u64,
    pub job_id: i64,
    pub revision: i64,
    pub segment: String,
    pub title: String,
    pub sha256: String,
    pub original_hash: String,
    pub notebook: String,
    pub instance: String,
    pub storage: PathBuf,
    pub python: PathBuf,
    #[serde(default)]
    pub prior: Option<MappedPrior>,
    #[serde(default)]
    pub replacement: Option<(ReplacementPrior, String)>,
    #[serde(default)]
    pub prompt_binding: Option<String>,
}

// Exists only in-process, only after enqueue_one has checked the complete
// byte receipt, staged exact bytes, and we confirmed the same outer commit.
// It cannot be supplied by a launcher or persisted in archive settings.
struct CommittedPolicyReceipt {
    job_id: i64,
    revision: i64,
    sha256: String,
    byte_length: usize,
    generation: i64,
}

pub(super) struct Reserved {
    pub packet: Packet,
    pub database: Connection,
    pub generation: i64,
    pub bytes: Vec<u8>,
    policy_receipt: Option<CommittedPolicyReceipt>,
}

impl Reserved {
    /// None means a pre-existing queued revision must be verified now.
    /// A failed in-process witness is terminal, not an oracle fallback.
    pub(super) fn committed_policy_matches(&self) -> Option<bool> {
        let receipt = self.policy_receipt.as_ref()?;
        Some(
            receipt.job_id == self.packet.job_id
                && receipt.revision == self.packet.revision
                && receipt.sha256 == self.packet.sha256
                && receipt.byte_length == self.bytes.len()
                && receipt.generation == self.generation
                && format!("{:x}", Sha256::digest(&self.bytes)) == receipt.sha256,
        )
    }
}

fn lower_hex(s: &str, length: usize) -> bool {
    s.len() == length
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn setting(tx: &Transaction<'_>, key: &str) -> Option<String> {
    let raw = tx
        .query_row(
            "SELECT value FROM main.settings WHERE key=?1",
            [key],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .ok()??;
    serde_json::from_str(&raw).ok()
}

fn exact_prompt_binding(tx: &Transaction<'_>, expected: Option<&str>) -> bool {
    expected.is_none_or(|expected| {
        lower_hex(expected, 64)
            && memory_rust_catalog::prompt_sync_binding::manual_binding(tx)
                .ok()
                .as_deref()
                == Some(expected)
    })
}

fn read_exact(tx: &Transaction<'_>, packet: &Packet) -> Option<Vec<u8>> {
    if !exact_prompt_binding(tx, packet.prompt_binding.as_deref())
        || setting(tx, "archive_instance_id").as_deref() != Some(&packet.instance)
        || setting(tx, "notebook_id").as_deref() != Some(&packet.notebook)
        || setting(tx, "storage_path").as_deref() != packet.storage.to_str()
    {
        return None;
    }
    let found = tx
        .query_row(
            "SELECT s.created_at,o.snapshot
             FROM main.segments s JOIN main.sync_jobs j
                ON s.id=j.segment_id AND s.revision=j.revision
             JOIN main.outbound_revisions o ON o.segment_id=s.id AND o.revision=s.revision
             WHERE j.id=?1 AND j.segment_id=?2 AND j.revision=?3 AND j.title=?4
                AND j.stage='pending' AND j.error IS NULL AND j.failure_phase IS NULL
                AND j.attempts=0 AND j.next_attempt=0 AND j.new_source_id IS NULL
                AND j.prior_source_ids IS NULL AND j.old_source_ids='[]'
                AND s.state IN ('open','sealed') AND s.content_hash=?5
                AND o.sha256=?6 AND o.masking_policy=3 AND length(o.snapshot) BETWEEN 1 AND ?7
                AND NOT EXISTS(SELECT 1 FROM main.segment_parents)
                AND NOT EXISTS(SELECT 1 FROM main.legacy_job_snapshots)
                AND NOT EXISTS(SELECT 1 FROM main.settings WHERE key IN
                    ('docs_web_session','cold_archive_plan','cold_archive_enabled','notebook_source_names')
                    OR (key='sync_preflight_errors' AND value!='[]')
                    OR (key='tui_auto_sync' AND value NOT IN ('null','false')))
                AND NOT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='table' AND name LIKE 'google_docs_%')
                AND NOT EXISTS(SELECT 1 FROM main.checkpoints c WHERE NOT EXISTS(
                    SELECT 1 FROM main.messages m WHERE c.key='message-version:' || m.id))
                AND NOT EXISTS(SELECT 1 FROM main.messages m WHERE NOT EXISTS(
                    SELECT 1 FROM main.segment_messages sm WHERE sm.message_id=m.id))
                AND NOT EXISTS(SELECT 1 FROM main.conversations c WHERE c.platform='chatgpt'
                    AND substr(c.external_id,1,4)='dot:')",
            params![
                packet.job_id, packet.segment, packet.revision, packet.title,
                packet.original_hash, packet.sha256, MAX_SNAPSHOT,
            ],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?)),
        )
        .optional()
        .ok()??;
    if original_digest(tx, &packet.segment, &found.0).as_deref() != Some(&packet.original_hash)
        || format!("{:x}", Sha256::digest(&found.1)) != packet.sha256
        || match &packet.replacement {
            Some((old, binding)) => {
                packet.prior.is_some()
                    || !lower_hex(binding, 64)
                    || memory_rust_catalog::local_sync_prequeue::scope_digest(tx)
                        .ok()?
                        .as_ref()
                        != Some(binding)
                    || read_replacement_baseline(
                        tx,
                        &packet.segment,
                        packet.revision,
                        packet.job_id,
                    )
                    .as_ref()
                        != Some(old)
            }
            None => {
                read_baseline(tx, &packet.segment, packet.job_id).as_ref() != Some(&packet.prior)
            }
        }
    {
        return None;
    }
    Some(found.1)
}

fn safe_ancestors(path: &Path, uid: u32) -> bool {
    path.parent().is_some_and(|parent| {
        parent.ancestors().all(|entry| {
            fs::symlink_metadata(entry).is_ok_and(|meta| {
                meta.is_dir()
                    && (meta.uid() == uid || meta.uid() == 0)
                    && (meta.mode() & 0o022 == 0 || meta.mode() & 0o1000 != 0)
            })
        })
    })
}

fn trusted_executable(path: &Path, uid: u32) -> Option<fs::Metadata> {
    let meta = fs::symlink_metadata(path).ok()?;
    (meta.is_file()
        && meta.nlink() == 1
        && (meta.uid() == uid || meta.uid() == 0)
        && meta.mode() & 0o6022 == 0
        && meta.mode() & 0o111 != 0
        && safe_ancestors(path, uid))
    .then_some(meta)
}

fn installed_interpreter(parent: rustix::process::Pid) -> Option<PathBuf> {
    let uid = rustix::process::geteuid().as_raw();
    let parent = fs::read_link(format!("/proc/{}/exe", parent.as_raw_nonzero())).ok()?;
    if parent.file_name()?.to_str()? != "ai-memory" {
        return None;
    }
    trusted_executable(&parent, uid)?;
    let sibling = parent.with_file_name("memory-rust-sync-owner");
    let expected = trusted_executable(&sibling, uid)?;
    let actual = fs::metadata(std::env::current_exe().ok()?).ok()?;
    if (expected.dev(), expected.ino()) != (actual.dev(), actual.ino()) {
        return None;
    }
    let launcher = parent.with_file_name("ai-memory-python");
    trusted_executable(&launcher, uid)?;
    let mut bytes = Vec::new();
    File::open(&launcher)
        .ok()?
        .take(4096)
        .read_to_end(&mut bytes)
        .ok()?;
    let line = bytes.split(|b| *b == b'\n').next()?.strip_prefix(b"#!")?;
    if line.is_empty()
        || line
            .iter()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return None;
    }
    let python = PathBuf::from(std::str::from_utf8(line).ok()?);
    if !python.is_absolute() || python.parent() != launcher.parent() {
        return None;
    }
    trusted_executable(&python.canonicalize().ok()?, uid)?;
    Some(python)
}

fn sealed_packet(fd: &str, name: &str) -> Option<(Vec<u8>, u32, PathBuf)> {
    let parent = rustix::process::getppid()?;
    let number: u32 = fd.parse().ok()?;
    if number < 3 || number > i32::MAX as u32 {
        return None;
    }
    let descriptor = PathBuf::from(format!("/proc/{}/fd/{number}", parent.as_raw_nonzero()));
    if fs::read_link(&descriptor).ok()?.as_os_str() != format!("/memfd:{name} (deleted)").as_str() {
        return None;
    }
    let file = File::open(descriptor).ok()?;
    let seals = SealFlags::SEAL | SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE;
    if !fcntl_get_seals(&file).ok()?.contains(seals) {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(49_153).read_to_end(&mut bytes).ok()?;
    if bytes.len() > 49_152 {
        return None;
    }
    if rustix::process::getppid() != Some(parent)
        || rustix::process::set_parent_process_death_signal(Some(rustix::process::Signal::KILL))
            .is_err()
        || rustix::process::getppid() != Some(parent)
    {
        return None;
    }
    Some((
        bytes,
        parent.as_raw_nonzero().get() as u32,
        installed_interpreter(parent)?,
    ))
}

pub(super) fn read_reserved(fd: &str) -> Option<Reserved> {
    if !supports_current_publication() {
        return None;
    }
    let (bytes, parent, python) = sealed_packet(fd, "memory-first-publication")?;
    let packet: Packet = serde_json::from_slice(&bytes).ok()?;
    if packet.parent_pid != parent || packet.python != python {
        return None;
    }
    if packet.version != 1
        || packet.job_id <= 0
        || packet.revision <= 0
        || !identifier(&packet.notebook)
        || !lower_hex(&packet.instance, 32)
        || !lower_hex(&packet.sha256, 64)
        || !lower_hex(&packet.original_hash, 64)
        || !packet.segment.strip_prefix("SEG-").is_some_and(|suffix| {
            (3..=20).contains(&suffix.len()) && suffix.bytes().all(|b| b.is_ascii_digit())
        })
        || packet.title
            != format!(
                "{}-r{}-{}.md",
                packet.segment,
                packet.revision,
                &packet.sha256[..16]
            )
        || !packet.storage.is_absolute()
        || !packet.python.is_absolute()
        || !packet.python.is_file()
    {
        return None;
    }
    let mut database = open_scoped_owner(&packet.archive, packet.device, packet.inode)?;
    let mut read = None;
    let state = scoped_owner_transaction(
        &mut database,
        &packet.archive,
        packet.device,
        packet.inode,
        |tx| {
            let generation = tx
                .pragma_query_value(None, "data_version", |r| r.get(0))
                .ok()?;
            read = read_exact(tx, &packet).map(|bytes| (generation, bytes));
            // No update has run. The scoped owner must roll back this read.
            Some(false)
        },
    )?;
    if state != "conflict" {
        return None;
    }
    let (generation, bytes) = read?;
    Some(Reserved {
        packet,
        database,
        generation,
        bytes,
        policy_receipt: None,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UnapprovedPacket {
    version: u8,
    parent_pid: u32,
    archive: PathBuf,
    device: u64,
    inode: u64,
    target: Target,
    prior: Option<MappedPrior>,
    #[serde(default)]
    unapproved_replacement: Option<UnapprovedReplacement>,
    binding: String,
    #[serde(default)]
    prompt_binding: Option<String>,
    notebook: String,
    instance: String,
    storage: PathBuf,
    python: PathBuf,
}

pub(super) enum Prequeue {
    Declined,
    Ready(Reserved),
}

pub(super) fn prepare(fd: &str) -> Option<Prequeue> {
    if !supports_current_publication() {
        return None;
    }
    let (bytes, parent, python) = sealed_packet(fd, "memory-first-prequeue")?;
    let w: UnapprovedPacket = serde_json::from_slice(&bytes).ok()?;
    if w.version != 1
        || w.parent_pid != parent
        || w.python != python
        || !identifier(&w.notebook)
        || !lower_hex(&w.instance, 32)
        || !lower_hex(&w.binding, 64)
        || !w.storage.is_absolute()
    {
        return None;
    }
    let mut db = open_scoped_owner(&w.archive, w.device, w.inode)?;
    let scope = Scope::open(&w.archive)?;
    let mut ready = None;
    let mut declined = false;
    let state = scoped_owner_transaction_mut(&mut db, &w.archive, w.device, w.inode, |tx| {
        if !exact_prompt_binding(tx, w.prompt_binding.as_deref())
            || memory_rust_catalog::local_sync_prequeue::scope_digest(tx)
                .ok()?
                .as_ref()
                != Some(&w.binding)
            || setting(tx, "archive_instance_id").as_deref() != Some(&w.instance)
            || setting(tx, "notebook_id").as_deref() != Some(&w.notebook)
            || setting(tx, "storage_path").as_deref() != w.storage.to_str()
        {
            return None;
        }
        let mut newly_built = None;
        let (segment, revision, original_hash) = match w.target {
            Target::Built {
                segment,
                revision,
                original_hash,
            } => {
                if !lower_hex(&original_hash, 64)
                    || revision <= 0
                    || !segment.strip_prefix("SEG-").is_some_and(|suffix| {
                        (3..=18).contains(&suffix.len())
                            && suffix.bytes().all(|b| b.is_ascii_digit())
                    })
                {
                    return None;
                }
                let original: (String, String) = tx.query_row(
                    "SELECT content_hash,created_at FROM main.segments WHERE id=?1 AND revision=?2",
                    params![segment, revision], |r| Ok((r.get(0)?, r.get(1)?)),
                ).ok()?;
                if original.0 != original_hash
                    || original_digest(tx, &segment, &original.1).as_deref() != Some(&original_hash)
                {
                    return None;
                }
                (segment, revision, original_hash)
            }
            Target::Unbuilt { input } => {
                if !lower_hex(&input, 64)
                    || unbuilt_input_digest(tx).ok()?.as_deref() != Some(input.as_str())
                {
                    return None;
                }
                let Some(built) = build_first_unprepared_in_transaction(tx).ok()? else {
                    declined = true;
                    return Some(false);
                };
                (built.segment, built.revision, built.original_hash)
            }
            Target::PriorAppend {
                input,
                old_title,
                old_sha256,
            } => {
                if !lower_hex(&input, 64)
                    || !lower_hex(&old_sha256, 64)
                    || w.prior.is_some()
                    || w.unapproved_replacement.is_some()
                    || replacement_input_work_proof(tx).ok()?
                        != Some((input.clone(), (old_title, old_sha256)))
                {
                    return None;
                }
                let Some(built) = build_replacement_in_transaction(tx, &input).ok()? else {
                    declined = true;
                    return Some(false);
                };
                let target = (
                    built.segment.clone(),
                    built.revision,
                    built.original_hash.clone(),
                );
                newly_built = Some(built);
                target
            }
        };
        let replacement = newly_built.as_ref().or(w.unapproved_replacement.as_ref());
        match replacement {
            Some(old)
                if w.prior.is_none()
                    && old.segment == segment
                    && old.revision == revision
                    && old.original_hash == original_hash
                    && old.verify_unchanged(tx) =>
            {
                ()
            }
            None if read_unapproved_baseline(tx, &segment).as_ref() == Some(&w.prior) => (),
            _ => return None,
        }
        let generation = tx
            .pragma_query_value(None, "data_version", |r| r.get(0))
            .ok()?;
        let stage = |title: &str, raw: &[u8]| scope.stage_one(&w.archive, title, raw);
        let result = match installed_native_policy(&python)
            .then(NativeDraftPolicy::open)
            .flatten()
            .map(|mut policy| enqueue_one(tx, &mut policy, stage))
        {
            // QueueError::Policy arises only from rendering and verification,
            // before provisional SQL or file effects. The staging closure
            // returns FileStage, never Policy. Never retry any other error.
            None | Some(Err(QueueError::Policy)) => {
                let mut policy =
                    ResidentPolicy3::open(&python, Instant::now() + Duration::from_secs(20))
                        .ok()?;
                enqueue_one(tx, &mut policy, stage)
            }
            Some(result) => result,
        };
        let Some(pending) = result.ok()? else {
            declined = true;
            return Some(false);
        };
        let expected_replacement = match replacement {
            Some(old) => Some(old.prepared(tx, pending.job_id)?),
            None => None,
        };
        if pending.segment != segment
            || pending.revision != revision
            || pending.prior != w.prior
            || pending.replacement != expected_replacement
        {
            return None;
        }
        let packet = Packet {
            version: w.version,
            parent_pid: w.parent_pid,
            archive: w.archive.clone(),
            device: w.device,
            inode: w.inode,
            job_id: pending.job_id,
            revision,
            segment,
            title: pending.title,
            sha256: pending.sha256,
            original_hash,
            notebook: w.notebook,
            instance: w.instance,
            storage: w.storage,
            python,
            prior: w.prior,
            replacement: pending.replacement.map(|old| (old, w.binding)),
            prompt_binding: w.prompt_binding,
        };
        // Verify the new approved snapshot exactly before committing its immutable rows.
        let bytes = read_exact(tx, &packet)?;
        ready = Some((packet, generation, bytes));
        Some(true)
    })?;
    if state == "conflict" && declined {
        return Some(Prequeue::Declined);
    }
    if state != "committed" {
        return None;
    }
    let (packet, generation, bytes) = ready?;
    let policy_receipt = CommittedPolicyReceipt {
        job_id: packet.job_id,
        revision: packet.revision,
        sha256: packet.sha256.clone(),
        byte_length: bytes.len(),
        generation,
    };
    Some(Prequeue::Ready(Reserved {
        packet,
        database: db,
        generation,
        bytes,
        policy_receipt: Some(policy_receipt),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_requires_exact_sealed_mapped_prior_and_preserves_local_rows() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(include_str!(
            "../../../../src/ai_memory/archive-schema-v1.sql"
        ))
        .unwrap();
        db.execute_batch(include_str!(
            "../../../../src/ai_memory/archive-schema-revisions.sql"
        ))
        .unwrap();
        db.execute_batch(
            "INSERT INTO settings VALUES('archive_instance_id',json_quote('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'));
             INSERT INTO settings VALUES('notebook_id',json_quote('synthetic-notebook'));
             INSERT INTO settings VALUES('storage_path',json_quote('/synthetic/storage'));
             INSERT INTO conversations(id,external_id,platform,account,title,models)
             VALUES('prior','prior','chatgpt','synthetic','prior','[]'),
                   ('fresh','fresh','chatgpt','synthetic','fresh','[]');
             INSERT INTO messages(id,conversation_id,native_id,sequence,role,kind,text,content_hash)
             VALUES('old-msg','prior','old-msg',1,'user','text','prior','dummy'),
                   ('new-msg','fresh','new-msg',1,'user','text','fresh','dummy');
             INSERT INTO segments VALUES('SEG-001','sealed',1,'2026-12-07T19:00:00+08:00','',1),
                                        ('SEG-002','open',1,'2026-12-07T19:00:00+08:00','',1);
             INSERT INTO segment_messages VALUES('SEG-001','old-msg',0),('SEG-002','new-msg',0);"
        ).unwrap();
        let mut last = None;
        for (sid, snapshot) in [("SEG-001", b"mapped bytes"), ("SEG-002", b"fresh upload")] {
            let digest = original_digest(&db, sid, "2026-12-07T19:00:00+08:00").unwrap();
            let sha = format!("{:x}", Sha256::digest(snapshot));
            let title = format!("{sid}-r1-{}.md", &sha[..16]);
            db.execute(
                "UPDATE segments SET content_hash=? WHERE id=?",
                params![digest, sid],
            )
            .unwrap();
            db.execute(
                "INSERT INTO outbound_revisions VALUES(?,1,3,?,?)",
                params![sid, sha, snapshot.as_slice()],
            )
            .unwrap();
            db.execute(
                "INSERT INTO sync_jobs(segment_id,revision,title) VALUES(?,1,?)",
                params![sid, title],
            )
            .unwrap();
            last = Some((digest, sha, title));
        }
        db.execute_batch(
            "UPDATE sync_jobs SET stage='done',new_source_id='mapped-id' WHERE segment_id='SEG-001';
             INSERT INTO source_map VALUES('SEG-001','mapped-id',1);
             INSERT INTO source_receipts SELECT 'mapped-id','SEG-001',1,3,sha256,123.0,'ready'
               FROM outbound_revisions WHERE segment_id='SEG-001';
             INSERT INTO registered_sources VALUES('mapped-id');"
        ).unwrap();
        let (original_hash, sha256, title) = last.unwrap();
        let mut packet = Packet {
            version: 1,
            parent_pid: 1,
            archive: "/synthetic/archive.sqlite".into(),
            device: 1,
            inode: 1,
            job_id: 2,
            revision: 1,
            segment: "SEG-002".into(),
            title,
            sha256,
            original_hash,
            notebook: "synthetic-notebook".into(),
            instance: "a".repeat(32),
            storage: "/synthetic/storage".into(),
            python: "/synthetic/python".into(),
            prior: None,
            replacement: None,
            prompt_binding: None,
        };
        let tx = db.transaction().unwrap();
        assert_eq!(read_exact(&tx, &packet), None);
        packet.prior = read_baseline(&tx, "SEG-002", 2).unwrap();
        let mapped = packet.prior.as_ref().unwrap();
        assert_eq!(mapped.source_id, "mapped-id");
        assert!(mapped.verify_unchanged(&tx));
        assert_eq!(
            read_exact(&tx, &packet).as_deref(),
            Some(b"fresh upload".as_slice())
        );
        tx.execute(
            "UPDATE source_receipts SET verified_at=124 WHERE source_id='mapped-id'",
            [],
        )
        .unwrap();
        assert_eq!(read_exact(&tx, &packet), None);
        assert!(!mapped.verify_unchanged(&tx));
        tx.rollback().unwrap();
        assert!(mapped.verify_unchanged(&db));
        assert_eq!(
            db.query_row("SELECT stage FROM sync_jobs WHERE id=2", [], |r| r
                .get::<_, String>(0))
                .unwrap(),
            "pending"
        );
        let bytes = b"fresh upload".to_vec();
        let receipt = CommittedPolicyReceipt {
            job_id: packet.job_id,
            revision: packet.revision,
            sha256: packet.sha256.clone(),
            byte_length: bytes.len(),
            generation: 7,
        };
        let mut owner = Reserved {
            packet,
            database: db,
            generation: 7,
            bytes,
            policy_receipt: None,
        };
        assert_eq!(owner.committed_policy_matches(), None);
        owner.policy_receipt = Some(receipt);
        assert_eq!(owner.committed_policy_matches(), Some(true));
        owner.generation = 8;
        assert_eq!(owner.committed_policy_matches(), Some(false));
        owner.generation = 7;
        owner.bytes[0] = b'X';
        assert_eq!(owner.committed_policy_matches(), Some(false));
    }
}
