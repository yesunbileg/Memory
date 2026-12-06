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

use rusqlite::params;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::finish_cleanup_wire::{owner_transaction, read_request, read_request_limit};

const CAP: usize = 4 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Owner {
    version: u8,
    archive: PathBuf,
    device: u64,
    inode: u64,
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
struct Batch {
    items: Vec<Item>,
}

fn open_gate(fd: &str) -> Option<fs::File> {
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

fn pipe_votes(mut pipe: fs::File) -> Option<mpsc::Receiver<u8>> {
    let (sender, receiver) = mpsc::sync_channel(0);
    // This helper never outlives its process; closing the parent's anonymous
    // pipe also wakes it immediately. No polling during provider inventory.
    thread::Builder::new()
        .spawn(move || {
            for _ in 0..2 {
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
    mut out: impl Write,
) -> Option<()> {
    let owner: Owner = read_request(metadata_fd, "/memfd:memory-append-owner (deleted)")?;
    if owner.version != 1 {
        return None;
    }
    let gate = pipe_votes(open_gate(gate_fd)?)?;
    out.write_all(b"I").ok()?;
    out.flush().ok()?;
    // Startup does not take the SQLite writer lock or borrow provider access.
    if gate.recv_timeout(Duration::from_secs(30)).ok()? != b'S' {
        return None;
    }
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
        // No archive writes can happen until this transaction resolves. The
        // parent now opens its read snapshot and stages files before signaling.
        out.write_all(b"R").ok()?;
        out.flush().ok()?;
        if gate.recv_timeout(Duration::from_secs(8)).ok()? != b'C' {
            return None;
        }
        let batch: Batch =
            read_request_limit(data_fd, "/memfd:memory-append-batch (deleted)", CAP)?;
        if !(1..=50).contains(&batch.items.len()) {
            return None;
        }
        for item in batch.items {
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
        Some(true)
    })?;
    if status == "committed" {
        out.write_all(b"C").ok()?;
        out.flush().ok()?;
        return Some(());
    }
    None
}
