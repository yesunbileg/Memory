// Local receipt reservation. The editor packet is neither created nor sent here.
use std::{io::Write, path::PathBuf, time::Duration};

use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::append_fresh_wire::{open_gate, pipe_votes};
use super::finish_cleanup_wire::{open_scoped_owner, read_request, scoped_owner_transaction};

const QUERY: &str = include_str!("../../../../src/ai_memory/docs-repair-model.sql");
type Keys = (String, i64, i64, String, String, i64, String, String, i64);
type Observation = (String, Option<String>, String, String, String, String);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    archive: PathBuf,
    device: u64,
    inode: u64,
    keys: Keys,
    observed_sha256: String,
    nonce: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    text: String,
    repair: bool,
    repair_pending: serde_json::Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    nonce: String,
    pending: bool,
}

fn digest(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(super) fn run(packet: &str, gate: &str, mut out: impl Write) -> Option<()> {
    let r: Request = read_request(packet, "/memfd:memory-docs-repair-model (deleted)")?;
    let (segment, revision, job, title, outbound_sha, part, document, source, policy) = &r.keys;
    if r.version != 1
        || !matches!(*policy, 3 | 4)
        || *revision < 1
        || *job < 1
        || *part < 0
        || document.is_empty()
        || source.is_empty()
        || !digest(&r.nonce, 32)
    {
        return None;
    }
    let gate = pipe_votes(open_gate(gate)?)?;
    let mut db = open_scoped_owner(&r.archive, r.device, r.inode)?;
    let mut generation = None;
    let status = scoped_owner_transaction(&mut db, &r.archive, r.device, r.inode, |tx| {
        let row: Option<Observation> = tx
            .query_row(
                QUERY,
                params![
                    segment,
                    revision,
                    job,
                    title,
                    outbound_sha,
                    part,
                    document,
                    source,
                    policy
                ],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .optional()
            .ok()?;
        let Some(row) = row else { return Some(false) };
        if format!("{:x}", Sha256::digest(serde_json::to_vec(&row).ok()?)) != r.observed_sha256
            || !digest(&row.0, 64)
            || !digest(&row.2, 64)
        {
            return Some(false);
        }
        let journal: Journal = serde_json::from_str(&row.3).ok()?;
        // Require exact repair admission without an outstanding prior submission.
        if !journal.repair
            || !journal.repair_pending.is_null()
            || journal.text.len() > 4 * 1024 * 1024
        {
            return Some(false);
        }
        if let Some(receipt) = row.1.as_ref() {
            let receipt: Receipt = serde_json::from_str(receipt).ok()?;
            if receipt.pending || !digest(&receipt.nonce, 32) {
                return Some(false);
            }
        }
        generation = Some(
            tx.pragma_query_value(None, "data_version", |row| row.get::<_, i64>(0))
                .ok()?,
        );
        out.write_all(b"P").ok()?;
        out.flush().ok()?;
        if gate.recv_timeout(Duration::from_secs(1)).ok()? != b'C' {
            return None;
        }
        let count = tx
            .execute(
                "UPDATE main.google_docs_parts SET indexed_hash=NULL
              WHERE segment_id=?1 AND part=?2 AND document_id=?3 AND source_id=?4
                AND written_hash=?5 AND indexed_hash=?6",
                params![segment, part, document, source, row.2, row.0],
            )
            .ok()?;
        if count != 1 {
            return Some(false);
        }
        let key = format!("docs-receipt:{document}");
        let receipt = format!("{{\"nonce\": \"{}\", \"pending\": true}}", r.nonce);
        let count = if let Some(old) = row.1.as_ref() {
            tx.execute(
                "UPDATE main.checkpoints SET value=?1 WHERE key=?2 AND value=?3",
                params![receipt, key, old],
            )
            .ok()?
        } else {
            tx.execute(
                "INSERT OR IGNORE INTO main.checkpoints VALUES(?1,?2)",
                params![key, receipt],
            )
            .ok()?
        };
        Some(count == 1)
    })?;
    if status != "committed" {
        return None;
    }
    out.write_all(b"K").ok()?;
    out.flush().ok()?;
    if gate.recv_timeout(Duration::from_secs(1)).ok()? != b'F' {
        return None;
    }
    let now: i64 = db
        .pragma_query_value(None, "data_version", |row| row.get(0))
        .ok()?;
    if Some(now) != generation {
        return None;
    }
    out.write_all(b"A").ok()?;
    out.flush().ok()
}
