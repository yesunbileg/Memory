// NotebookLM already proved the exact index receipt. No provider I/O here.
use std::{io::Write, path::PathBuf, time::Duration};

use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::append_fresh_wire::{open_gate, pipe_votes};
use super::finish_cleanup_wire::{open_scoped_owner, read_request, scoped_owner_transaction};

const QUERY: &str = include_str!("../../../../src/ai_memory/docs-index-checkpoint.sql");

type Keys = (
    String,
    i64,
    i64,
    String,
    String,
    i64,
    String,
    String,
    String,
    i64,
);
type Observation = (Option<String>, String, String, String, String);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    archive: PathBuf,
    device: u64,
    inode: u64,
    keys: Keys,
    observed_sha256: String,
    indexed_receipt: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    nonce: String,
    pending: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    text: String,
}

fn valid_hex(s: &str, length: usize) -> bool {
    s.len() == length
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn sha(bytes: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub(super) fn run(packet: &str, gate: &str, mut out: impl Write) -> Option<()> {
    let r: Request = read_request(packet, "/memfd:memory-finish-docs-index (deleted)")?;
    let (segment, revision, job, title, outbound_sha, part, document, source, wanted, policy) =
        &r.keys;
    if r.version != 1
        || !matches!(*policy, 3 | 4)
        || *revision < 1
        || *job < 1
        || *part < 0
        || document.is_empty()
        || source.is_empty()
        || !valid_hex(wanted, 64)
        || !valid_hex(&r.indexed_receipt, 24)
    {
        return None;
    }
    let gate = pipe_votes(open_gate(gate)?)?;
    let mut db = open_scoped_owner(&r.archive, r.device, r.inode)?;
    let mut start_generation = None;
    let status =
        scoped_owner_transaction(&mut db, &r.archive, r.device, r.inode, |tx| {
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
                        wanted,
                        policy
                    ],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                        ))
                    },
                )
                .optional()
                .ok()?;
            let Some(row) = row else {
                return Some(false);
            };
            if row.0.as_ref() == Some(wanted)
                || sha(serde_json::to_vec(&row).ok()?) != r.observed_sha256
            {
                return Some(false);
            }
            let receipt: Receipt = serde_json::from_str(&row.1).ok()?;
            let journal: Journal = serde_json::from_str(&row.2).ok()?;
            if !receipt.pending
                || !valid_hex(&receipt.nonce, 32)
                || sha(format!("{}:{wanted}", receipt.nonce)).get(..24)? != r.indexed_receipt
                || journal.text.lines().next()?
                    != format!("Memory publication receipt {}", r.indexed_receipt)
            {
                return Some(false);
            }
            start_generation = Some(
                tx.pragma_query_value(None, "data_version", |row| row.get::<_, i64>(0))
                    .ok()?,
            );
            out.write_all(b"P").ok()?;
            out.flush().ok()?;
            if gate.recv_timeout(Duration::from_secs(1)).ok()? != b'C' {
                return None;
            }
            let updated = tx.execute(
            "UPDATE main.google_docs_parts SET indexed_hash=?1 WHERE segment_id=?2 AND part=?3
              AND document_id=?4 AND source_id=?5 AND written_hash=?1 AND indexed_hash IS ?6",
            params![wanted, segment, part, document, source, row.0],
        ).ok()?;
            if updated != 1 {
                return Some(false);
            }
            let receipt_state = format!("{{\"nonce\": \"{}\", \"pending\": false}}", receipt.nonce);
            let marked = tx
                .execute(
                    "UPDATE main.checkpoints SET value=?1 WHERE key=?2 AND value=?3",
                    params![receipt_state, format!("docs-receipt:{document}"), row.1],
                )
                .ok()?;
            Some(marked == 1)
        })?;
    if status != "committed" {
        return None;
    }
    out.write_all(b"K").ok()?;
    out.flush().ok()?;
    if gate.recv_timeout(Duration::from_secs(1)).ok()? != b'F' {
        return None;
    }
    let generation: i64 = db
        .pragma_query_value(None, "data_version", |row| row.get(0))
        .ok()?;
    if Some(generation) != start_generation {
        return None;
    }
    out.write_all(b"A").ok()?;
    out.flush().ok()
}
