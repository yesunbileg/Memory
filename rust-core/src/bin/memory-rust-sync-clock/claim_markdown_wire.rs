// Provider-free controller for two scoped commits. The Python SDK alone
// registers remotely; this child never holds a transaction across that call.
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::PathBuf,
    sync::mpsc,
    thread,
    time::Duration,
};

use memory_rust_catalog::sync_journal::holds_new_claim;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::{
    finish_cleanup_wire::{owner_transaction, read_request, scoped_owner_transaction},
    register_upload_wire::{after_claim, valid_id},
};

#[path = "../../native_sync_recovery/claim_attempt_binding.rs"]
mod claim_attempt_binding;
pub(super) use claim_attempt_binding::{AttemptBinding, unbound};

// The tracked transport is implemented independently, but no production
// dispatch can construct this authority until the strict inventory and
// transfer run through the same resident authenticated SDK adapter.
#[path = "first_publication_tracked.rs"]
pub(super) mod first_publication_tracked;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Claim {
    version: u8,
    pub(super) archive: PathBuf,
    pub(super) device: u64,
    pub(super) inode: u64,
    pub(super) job_id: i64,
    pub(super) segment: String,
    pub(super) revision: i64,
    pub(super) title: String,
    pub(super) prior_sources: String,
    pub(super) old_sources: String,
    pub(super) snapshot_sha256: String,
    pub(super) notebook_sha256: String,
    pub(super) masking_policy: i64,
    #[serde(default)]
    attempt_binding: Option<AttemptBinding>,
}

pub(super) fn notebook_digest(db: &Connection) -> Option<String> {
    let setting: Option<String> = db
        .query_row(
            "SELECT value FROM main.settings WHERE key='notebook_id'",
            [],
            |row| row.get(0),
        )
        .optional()
        .ok()?;
    Some(format!(
        "{:x}",
        Sha256::digest(setting.as_deref().unwrap_or("").as_bytes())
    ))
}

fn claim(input: &Claim) -> Option<&'static str> {
    claim_with(None, input, |_| Some(true))
}

fn claim_with(
    database: Option<&mut Connection>,
    input: &Claim,
    verify: impl FnOnce(&Transaction<'_>) -> Option<bool>,
) -> Option<&'static str> {
    let prior: Vec<String> = serde_json::from_str(&input.prior_sources).ok()?;
    let old: Vec<String> = serde_json::from_str(&input.old_sources).ok()?;
    let ascii_sha = |text: &str| {
        text.len() == 64
            && text
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    };
    let unique = |ids: &[String]| {
        ids.len() == ids.iter().collect::<std::collections::HashSet<_>>().len()
            && ids.iter().all(|id| valid_id(id))
    };
    if !matches!(
        (input.version, input.attempt_binding.is_some()),
        (1, false) | (2, true)
    ) || input.job_id < 1
        || input.revision < 1
        || input.masking_policy != 4
        || prior.len() >= if old.is_empty() { 49 } else { 50 }
        || old.len() > 49
        || !unique(&prior)
        || !unique(&old)
        || !ascii_sha(&input.snapshot_sha256)
        || !ascii_sha(&input.notebook_sha256)
        || !input
            .segment
            .strip_prefix("SEG-")
            .is_some_and(|n| (3..=20).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()))
        || input.title
            != format!(
                "{}-r{}-{}.md",
                input.segment,
                input.revision,
                &input.snapshot_sha256[..16]
            )
    {
        return None;
    }
    let mutate = |tx: &Transaction<'_>| {
        if !verify(tx)? {
            return Some(false);
        }
        if let Some(binding) = &input.attempt_binding {
            if !old.is_empty()
                || !binding.matches_claim(
                    input.job_id,
                    &input.segment,
                    input.revision,
                    &input.title,
                    &input.snapshot_sha256,
                    input.masking_policy,
                )?
                || !binding.current(tx, input.job_id, false)?
            {
                return Some(false);
            }
        } else if !unbound(tx, input.job_id)? {
            return Some(false);
        }
        if notebook_digest(tx)? != input.notebook_sha256
            || holds_new_claim(tx, &input.segment, input.masking_policy).ok()?
        {
            return Some(false);
        }
        let snapshot: Option<Vec<u8>> = tx.query_row(
            "SELECT o.snapshot FROM main.sync_jobs j
               JOIN main.segments s ON s.id=j.segment_id AND s.revision=j.revision
               JOIN main.outbound_revisions o ON o.segment_id=j.segment_id AND o.revision=j.revision
             WHERE j.id=?1 AND j.segment_id=?2 AND j.revision=?3 AND j.title=?4
               AND j.stage='pending' AND j.new_source_id IS NULL AND j.prior_source_ids IS NULL
               AND j.failure_phase IS NULL AND j.error IS NULL AND j.attempts=0
               AND j.next_attempt=0 AND j.old_source_ids='[]'
               AND o.masking_policy=?5 AND o.sha256=?6
               AND s.state IN ('open','sealed') AND s.content_hash<>''
               AND NOT EXISTS(SELECT 1 FROM main.settings WHERE key IN
                ('docs_web_session','cold_archive_plan','cold_archive_enabled','notebook_source_names'))
               AND NOT EXISTS(SELECT 1 FROM main.checkpoints WHERE key='markdown-upload-name:'||j.id)
               AND NOT EXISTS(SELECT 1 FROM main.legacy_job_snapshots WHERE job_id=j.id)
               AND NOT EXISTS(SELECT 1 FROM main.sync_jobs h WHERE h.segment_id=j.segment_id AND h.stage='missing')
               AND NOT EXISTS(SELECT 1 FROM main.segment_messages sm
                 JOIN main.messages m ON m.id=sm.message_id JOIN main.conversations c ON c.id=m.conversation_id
                 WHERE sm.segment_id=j.segment_id AND c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:')",
            params![input.job_id,input.segment,input.revision,input.title,input.masking_policy,input.snapshot_sha256],
            |row| row.get(0),
        ).optional().ok()?;
        if !snapshot
            .is_some_and(|raw| format!("{:x}", Sha256::digest(raw)) == input.snapshot_sha256)
        {
            return Some(false);
        }
        let mut statement = tx.prepare(
            "WITH RECURSIVE ancestors(id) AS (
              SELECT ?1 UNION SELECT sp.parent_id FROM main.segment_parents sp JOIN ancestors a ON sp.segment_id=a.id
             ) SELECT sm.source_id FROM main.source_map sm JOIN ancestors a ON a.id=sm.segment_id"
        ).ok()?;
        let observed = statement
            .query_map([&input.segment], |r| r.get::<_, String>(0))
            .ok()?
            .collect::<rusqlite::Result<Vec<_>>>()
            .ok()?;
        // Each map has a unique source, matching Python's ancestry traversal.
        if old != observed {
            return Some(false);
        }
        let changed = tx.execute(
            "UPDATE main.sync_jobs SET stage='uploading',old_source_ids=?2,prior_source_ids=?3,failure_phase=NULL WHERE id=?1",
            params![input.job_id,input.old_sources,input.prior_sources],
        ).ok()?;
        if changed != 1 {
            return None;
        }
        if let Some(binding) = &input.attempt_binding {
            // Both writes commit together; insert conflict drops the owner tx.
            binding.insert(tx, input.job_id)?;
        }
        Some(true)
    };
    transact(database, input, mutate)
}

// The parent reaches this only after the SDK acknowledges the exact resumed
// transport, and no SQL transaction previously spanned that network await.
fn settle_body(input: &Claim, source: &str, error: Option<&str>) -> Option<&'static str> {
    settle_body_with(None, input, source, error, |_| Some(true))
}

fn settle_body_with(
    database: Option<&mut Connection>,
    input: &Claim,
    source: &str,
    error: Option<&str>,
    verify: impl FnOnce(&Transaction<'_>) -> Option<bool>,
) -> Option<&'static str> {
    let mutate = |tx: &Transaction<'_>| {
        if !verify(tx)? {
            return Some(false);
        }
        if notebook_digest(tx)? != input.notebook_sha256 {
            return Some(false);
        }
        let binding_matches = match &input.attempt_binding {
            Some(binding) => binding.current(tx, input.job_id, true)?,
            None => unbound(tx, input.job_id)?,
        };
        if !binding_matches {
            return Some(false);
        }
        let snapshot: Option<Vec<u8>> = tx.query_row(
            "SELECT o.snapshot FROM main.sync_jobs j
             JOIN main.registered_sources r ON r.source_id=j.new_source_id
             JOIN main.segments s ON s.id=j.segment_id AND s.revision=j.revision
             JOIN main.outbound_revisions o ON o.segment_id=j.segment_id AND o.revision=j.revision
             WHERE j.id=?1 AND j.segment_id=?2 AND j.revision=?3 AND j.title=?4 AND j.new_source_id=?5
               AND j.stage='uploading' AND j.prior_source_ids=?6 AND j.old_source_ids=?7
               AND j.next_attempt=0 AND j.attempts=0 AND j.error IS NULL AND j.failure_phase IS NULL
               AND o.masking_policy=?8 AND o.sha256=?9
               AND s.state IN ('open','sealed') AND s.content_hash<>''
               AND NOT EXISTS(SELECT 1 FROM main.settings WHERE key IN
                    ('docs_web_session','cold_archive_plan','cold_archive_enabled','notebook_source_names'))
               AND NOT EXISTS(SELECT 1 FROM main.sync_jobs h WHERE h.segment_id=j.segment_id AND h.stage='missing')
               AND NOT EXISTS(SELECT 1 FROM main.segment_messages sm
                 JOIN main.messages m ON m.id=sm.message_id JOIN main.conversations c ON c.id=m.conversation_id
                 WHERE sm.segment_id=j.segment_id AND c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:')",
            params![input.job_id,input.segment,input.revision,input.title,source,input.prior_sources,
                    input.old_sources,input.masking_policy,input.snapshot_sha256],
            |row| row.get(0),
        ).optional().ok()?;
        if !snapshot
            .is_some_and(|raw| format!("{:x}", Sha256::digest(raw)) == input.snapshot_sha256)
        {
            return Some(false);
        }
        let (stage, phase) = if error.is_some() {
            ("processing", Some("finalize_uncertain"))
        } else {
            ("registered", None)
        };
        Some(
            tx.execute(
                "UPDATE main.sync_jobs SET stage=?2,failure_phase=?3,error=?4 WHERE id=?1",
                params![input.job_id, stage, phase, error],
            )
            .ok()?
                == 1,
        )
    };
    transact(database, input, mutate)
}

fn transact(
    database: Option<&mut Connection>,
    input: &Claim,
    mutate: impl FnOnce(&Transaction<'_>) -> Option<bool>,
) -> Option<&'static str> {
    match database {
        Some(database) => {
            scoped_owner_transaction(database, &input.archive, input.device, input.inode, mutate)
        }
        None => owner_transaction(&input.archive, input.device, input.inode, mutate),
    }
}

fn callback_gate(fd: &str) -> Option<mpsc::Receiver<u8>> {
    let n: u32 = fd.parse().ok()?;
    if !(3..=i32::MAX as u32).contains(&n) {
        return None;
    }
    let link = PathBuf::from(format!("/proc/self/fd/{n}"));
    if !fs::read_link(&link).ok()?.to_str()?.starts_with("pipe:[") {
        return None;
    }
    let mut pipe = File::open(link).ok()?;
    let (sender, receiver) = mpsc::sync_channel(1);
    thread::Builder::new()
        .spawn(move || {
            // C,F for the first slot, then S,C,F for an optional second.
            for _ in 0..5 {
                let mut value = [0];
                if pipe.read_exact(&mut value).is_err() || sender.send(value[0]).is_err() {
                    break;
                }
            }
        })
        .ok()?;
    Some(receiver)
}

struct ArchiveSlot {
    archive: PathBuf,
    device: u64,
    inode: u64,
    notebook_sha256: String,
    bound: bool,
}

fn checked_slot(
    fd: &str,
    callback: &str,
    receiver: &mpsc::Receiver<u8>,
    out: &mut impl Write,
    previous: Option<&ArchiveSlot>,
) -> Option<ArchiveSlot> {
    let input: Claim = read_request(fd, "/memfd:memory-claim-markdown (deleted)")?;
    if previous.is_some_and(|p| {
        p.bound
            || input.attempt_binding.is_some()
            || p.archive != input.archive
            || p.device != input.device
            || p.inode != input.inode
            || p.notebook_sha256 != input.notebook_sha256
    }) {
        return None;
    }
    let status = claim(&input)?;
    if status != "committed" {
        out.write_all(b"X").ok()?;
        out.flush().ok()?;
        return None;
    }
    out.write_all(b"B").ok()?;
    out.flush().ok()?;
    if receiver.recv_timeout(Duration::from_secs(120)).ok()? != b'C' {
        return None;
    }
    let (status, source) = after_claim(
        callback,
        &input.archive,
        (input.device, input.inode),
        input.job_id,
        &input.notebook_sha256,
        input.attempt_binding.as_ref(),
    )?;
    writeln!(out, "{{\"status\":\"{status}\",\"version\":1}}").ok()?;
    out.flush().ok()?;
    if status != "committed" {
        return None;
    }
    // The pinned SDK allows up to 120s for the request body and 300s
    // awaiting finalization. This idle wait holds no SQLite transaction.
    let command = receiver.recv_timeout(Duration::from_secs(600)).ok()?;
    let error = match command {
        b'F' => None,
        b'T' => Some("timeout"),
        b'N' => Some("network_error"),
        _ => return None,
    };
    let settled = settle_body(&input, &source, error)?;
    let receipt = if settled == "committed" {
        command
    } else {
        b'X'
    };
    out.write_all(&[receipt]).ok()?;
    out.flush().ok()?;
    if settled != "committed" || error.is_some() {
        return None;
    }
    Some(ArchiveSlot {
        archive: input.archive,
        device: input.device,
        inode: input.inode,
        notebook_sha256: input.notebook_sha256,
        bound: input.attempt_binding.is_some(),
    })
}

pub(super) fn run(
    fd: &str,
    gate: &str,
    callback: &str,
    second: Option<(&str, &str)>,
    mut out: impl Write,
) -> Option<()> {
    let receiver = callback_gate(gate)?;
    let first = checked_slot(fd, callback, &receiver, &mut out, None)?;
    if let Some((second_claim, second_callback)) = second {
        // Between rows, no SQLite connection or transaction remains open.
        if receiver.recv_timeout(Duration::from_secs(300)).ok()? != b'S' {
            return None;
        }
        checked_slot(
            second_claim,
            second_callback,
            &receiver,
            &mut out,
            Some(&first),
        )?;
    }
    Some(())
}
