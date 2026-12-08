// Own one WAL transaction across readonly Python rendering and exact append.
// The only payload is a bounded, subsequently sealed, redacted batch.
use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    path::PathBuf,
    sync::mpsc,
    thread,
    time::Duration,
};

use memory_rust_catalog::local_archive_build::original_digest;
use rusqlite::{OptionalExtension, Transaction, params};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::finish_cleanup_wire::{owner_transaction, read_request, read_request_limit};

#[path = "append_snapshot_files.rs"]
pub(crate) mod append_snapshot_files;

const CAP: usize = 4 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Owner {
    version: u8,
    archive: PathBuf,
    device: u64,
    inode: u64,
    #[serde(default)]
    binding: Option<[Option<String>; 5]>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Item {
    segment: String,
    revision: i64,
    content_hash: String,
    title: String,
    text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Witness {
    segment: String,
    revision: i64,
    content_hash: String,
}

enum Proof {
    Verified,
    Unsupported,
    Mismatch,
}

fn check_witness(tx: &Transaction<'_>, witness: &Witness) -> Option<Proof> {
    let canonical = witness.segment.strip_prefix("SEG-")?;
    if !(3..=20).contains(&canonical.len())
        || !canonical.bytes().all(|c| c.is_ascii_digit())
        || witness.revision < 1
        || witness.content_hash.len() != 64
    {
        return Some(Proof::Unsupported);
    }
    let created: Option<String> = tx.query_row(
        "SELECT s.created_at FROM main.segments s WHERE s.id=?1
            AND s.revision=?2 AND s.content_hash=?3 AND s.state IN ('open','sealed')
            AND NOT EXISTS (SELECT 1 FROM main.source_map m WHERE m.segment_id=s.id AND m.revision=s.revision)
            AND NOT EXISTS (SELECT 1 FROM main.sync_jobs j WHERE j.segment_id=s.id
                  AND (j.revision=s.revision OR j.stage='missing'))
            AND NOT EXISTS (SELECT 1 FROM main.outbound_revisions o WHERE o.segment_id=s.id AND o.revision=s.revision)
            AND EXISTS (SELECT 1 FROM main.segment_messages sm WHERE sm.segment_id=s.id)
            AND NOT EXISTS (SELECT 1 FROM main.segment_messages sm
                  JOIN main.messages m ON m.id=sm.message_id
                  JOIN main.conversations c ON c.id=m.conversation_id
                  WHERE sm.segment_id=s.id AND c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:')",
        params![witness.segment, witness.revision, witness.content_hash], |r|r.get(0),
    ).optional().ok()?;
    let Some(created) = created else {
        return Some(Proof::Unsupported);
    };
    match original_digest(tx, &witness.segment, &created) {
        Some(actual) if actual == witness.content_hash => Some(Proof::Verified),
        Some(_) => Some(Proof::Mismatch),
        None => Some(Proof::Unsupported),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Batch {
    items: Vec<Item>,
}

pub(super) fn binding_matches(tx: &Transaction<'_>, bound: &[Option<String>; 5]) -> Option<bool> {
    let identifier = |key: Option<&String>| {
        key.and_then(|s| serde_json::from_str::<String>(s).ok())
            .is_some_and(|s| !s.is_empty())
    };
    if !identifier(bound[0].as_ref()) || !identifier(bound[1].as_ref()) || bound[4].is_some() {
        return Some(false);
    }
    for (key, expected) in [
        "notebook_id",
        "archive_instance_id",
        "notebook_identity",
        "storage_path",
        "docs_web_session",
    ]
    .into_iter()
    .zip(bound)
    {
        let actual = tx
            .query_row(
                "SELECT value FROM main.settings WHERE key=?1",
                [key],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .ok()?;
        if actual.as_ref() != expected.as_ref() {
            return Some(false);
        }
    }
    Some(true)
}

pub(super) fn open_gate(fd: &str) -> Option<fs::File> {
    let n: u32 = fd.parse().ok()?;
    if !(3..=i32::MAX as u32).contains(&n) {
        return None;
    }
    let path = PathBuf::from(format!("/proc/self/fd/{n}"));
    if !fs::read_link(&path).ok()?.to_str()?.starts_with("pipe:[") {
        return None;
    }
    OpenOptions::new().read(true).open(path).ok()
}

pub(super) fn pipe_votes(pipe: fs::File) -> Option<mpsc::Receiver<u8>> {
    pipe_votes_n(pipe, 2)
}

fn pipe_votes_n(mut pipe: fs::File, votes: usize) -> Option<mpsc::Receiver<u8>> {
    let (sender, receiver) = mpsc::sync_channel(0);
    // This helper never outlives its process; closing the parent's anonymous
    // pipe also wakes it immediately. No polling during provider inventory.
    thread::Builder::new()
        .spawn(move || {
            for _ in 0..votes {
                let mut byte = [0];
                if pipe.read_exact(&mut byte).is_err() || sender.send(byte[0]).is_err() {
                    break;
                }
            }
        })
        .ok()?;
    Some(receiver)
}

pub(super) fn run(
    metadata_fd: &str,
    gate_fd: &str,
    data_fd: &str,
    witness_fd: Option<&str>,
    mut out: impl Write,
) -> Option<()> {
    let owner: Owner = read_request(metadata_fd, "/memfd:memory-append-owner (deleted)")?;
    if !matches!(owner.version, 1..=3)
        || (owner.version >= 2) != owner.binding.is_some()
        || (owner.version == 3) != witness_fd.is_some()
    {
        return None;
    }
    let native_files = if owner.version >= 2 {
        match append_snapshot_files::Scope::open(&owner.archive) {
            Some(scope) => Some(scope),
            None if owner.version == 3 => {
                // Definitive decline before reserving the archive, distinct
                // from an unknown/older helper without witness support.
                out.write_all(b"U").ok()?;
                out.flush().ok()?;
                return Some(());
            }
            None => return None,
        }
    } else {
        None
    };
    let gate = pipe_votes_n(
        open_gate(gate_fd)?,
        if witness_fd.is_some() { 3 } else { 2 },
    )?;
    out.write_all(b"I").ok()?;
    out.flush().ok()?;
    // Startup does not take the SQLite writer lock or borrow provider access.
    if gate.recv_timeout(Duration::from_secs(30)).ok()? != b'S' {
        return None;
    }
    let mut conflicting = None;
    let status = owner_transaction(&owner.archive, owner.device, owner.inode, |tx| {
        let unsupported: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM main.settings WHERE key IN
                    ('docs_web_session','cold_archive_plan','cold_archive_enabled'))",
                [],
                |row| row.get(0),
            )
            .ok()?;
        if unsupported {
            return None;
        }
        if let Some(binding) = owner.binding.as_ref() {
            if !binding_matches(tx, binding)? {
                return None;
            }
        }
        // No archive writes can happen until this transaction resolves. The
        // parent now opens its read snapshot and stages files before signaling.
        out.write_all(b"R").ok()?;
        out.flush().ok()?;
        let mut vote = gate.recv_timeout(Duration::from_secs(8)).ok()?;
        let witness = if vote == b'W' {
            let request: Witness =
                read_request(witness_fd?, "/memfd:memory-append-witness (deleted)")?;
            let mut keep = false;
            let response = match check_witness(tx, &request)? {
                Proof::Verified => {
                    keep = true;
                    b"V"
                }
                Proof::Unsupported => b"N",
                Proof::Mismatch => {
                    out.write_all(b"M").ok()?;
                    out.flush().ok()?;
                    return None;
                }
            };
            out.write_all(response).ok()?;
            out.flush().ok()?;
            vote = gate.recv_timeout(Duration::from_secs(8)).ok()?;
            keep.then_some(request)
        } else {
            None
        };
        if vote != b'C' {
            return None;
        }
        let batch: Batch =
            read_request_limit(data_fd, "/memfd:memory-append-batch (deleted)", CAP)?;
        if !(1..=50).contains(&batch.items.len()) {
            return None;
        }
        if let Some(witness) = witness {
            let [item] = batch.items.as_slice() else {
                return Some(false);
            };
            if (
                item.segment.as_str(),
                item.revision,
                item.content_hash.as_str(),
            ) != (
                witness.segment.as_str(),
                witness.revision,
                witness.content_hash.as_str(),
            ) {
                return Some(false);
            }
        }
        for item in &batch.items {
            if !item.segment.starts_with("SEG-")
                || !item.segment[4..].bytes().all(|b| b.is_ascii_digit())
                || item.segment.len() < 5
                || item.revision < 1
                || item.content_hash.len() != 64
                || !item.text.starts_with("---\nschema: 2\n")
            {
                return Some(false);
            }
            let digest = format!("{:x}", Sha256::digest(item.text.as_bytes()));
            if item.title != format!("{}-r{}-{}.md", item.segment, item.revision, &digest[..16]) {
                return Some(false);
            }
            let changed = tx.execute(
                "INSERT INTO main.outbound_revisions(segment_id,revision,masking_policy,sha256,snapshot)
                 SELECT s.id,s.revision,3,?4,?5 FROM main.segments s WHERE s.id=?1
                   AND s.revision=?2 AND s.content_hash=?3 AND s.state IN ('open','sealed')
                   AND NOT EXISTS (SELECT 1 FROM main.source_map m WHERE m.segment_id=s.id AND m.revision=s.revision)
                   AND NOT EXISTS (SELECT 1 FROM main.sync_jobs j WHERE j.segment_id=s.id
                         AND (j.revision=s.revision OR j.stage='missing'))
                   AND NOT EXISTS (SELECT 1 FROM main.outbound_revisions o WHERE o.segment_id=s.id AND o.revision=s.revision)
                   AND NOT EXISTS (SELECT 1 FROM main.segment_messages sm
                         JOIN main.messages m ON m.id=sm.message_id
                         JOIN main.conversations c ON c.id=m.conversation_id
                         WHERE sm.segment_id=s.id AND c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:')",
                params![item.segment, item.revision, item.content_hash, digest, item.text.as_bytes()],
            ).ok()?;
            if changed != 1 {
                return Some(false);
            }
            tx.execute(
                "INSERT INTO main.sync_jobs(segment_id,revision,title) VALUES(?1,?2,?3)",
                params![item.segment, item.revision, item.title],
            )
            .ok()?;
        }
        if let Some(native_files) = native_files.as_ref() {
            let files = batch
                .items
                .iter()
                .map(|item| (item.title.as_str(), item.text.as_bytes()));
            if let Err((error, index)) = native_files.stage(&owner.archive, files) {
                if matches!(error, append_snapshot_files::PublishError::Conflict) {
                    conflicting = Some(batch.items.get(index)?.segment.clone());
                }
                return Some(false);
            }
        }
        Some(true)
    })?;
    if let ("conflict", Some(segment)) = (status, conflicting) {
        // This phase-only refusal is possible only before SQL COMMIT.
        writeln!(out, "X{segment}").ok()?;
        out.flush().ok()?;
        return Some(());
    }
    if status == "committed" {
        out.write_all(b"C").ok()?;
        out.flush().ok()?;
        return Some(());
    }
    None
}
