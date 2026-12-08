// Exact editor result -> local receipt hash CAS.
use std::{io::Write, path::PathBuf, time::Duration};

use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::append_fresh_wire::{open_gate, pipe_votes};
use super::finish_cleanup_wire::{open_scoped_owner, read_request, scoped_owner_transaction};

const QUERY: &str = include_str!("../../../../src/ai_memory/docs-written-checkpoint.sql");
type Keys = (String, i64, i64, String, String, i64, String, String, i64);
type Observation = (
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    String,
    String,
);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    archive: PathBuf,
    device: u64,
    inode: u64,
    keys: Keys,
    observed_sha256: String,
    wanted: String,
    model_sha256: String,
    remote_revision: Option<u64>,
    rejected: Option<Rejection>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Rejection {
    DocsWebConflict,
    DocsWebUncertain,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    nonce: String,
    pending: bool,
}

fn hash(s: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(s))
}
fn digest(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(super) fn run(packet: &str, gate: &str, mut out: impl Write) -> Option<()> {
    let r: Request = read_request(packet, "/memfd:memory-finish-docs-written (deleted)")?;
    let (segment, revision, job, title, outbound_sha, part, document, source, policy) = &r.keys;
    let invalidate = r.rejected.is_some();
    if r.version != 1
        || !matches!(*policy, 3 | 4)
        || *revision < 1
        || *job < 1
        || *part < 0
        || document.is_empty()
        || source.is_empty()
        || !digest(&r.wanted, 64)
        || (invalidate == r.remote_revision.is_some())
        || r.remote_revision.is_some_and(|rev| rev >= 1 << 53)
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
        if hash(serde_json::to_vec(&row).ok()?) != r.observed_sha256
            || if invalidate {
                row.0.as_ref() != Some(&r.wanted) || row.1 != row.0
            } else {
                row.0.as_ref() == Some(&r.wanted)
            }
            || row.0.as_ref().is_some_and(|s| !digest(s, 64))
            || (row.1.is_some() && row.1 != row.0)
        {
            return Some(false);
        }
        let journal: Journal = serde_json::from_str(&row.3).ok()?;
        if journal.text.len() > 4 * 1024 * 1024 || hash(&journal.text) != r.model_sha256 {
            return Some(false);
        }
        let receipt = if let Some(raw) = row.2.as_ref() {
            let receipt: Receipt = serde_json::from_str(raw).ok()?;
            if !digest(&receipt.nonce, 32) || (receipt.pending && row.1.is_some()) {
                return Some(false);
            }
            hash(format!("{}:{}", receipt.nonce, r.wanted))
        } else {
            r.wanted.clone()
        };
        let prefix = format!("Memory publication receipt {}\n", &receipt[..24]);
        let body = journal.text.strip_prefix(&prefix)?;
        if hash(body) != r.wanted {
            return Some(false);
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
        let update = if invalidate {
            "UPDATE main.google_docs_parts SET written_hash=?1,indexed_hash=NULL"
        } else {
            "UPDATE main.google_docs_parts SET written_hash=?1"
        };
        let sql = format!(
            "{update} WHERE segment_id=?2 AND part=?3 AND document_id=?4 AND source_id=?5
             AND written_hash IS ?6 AND indexed_hash IS ?7"
        );
        let count = tx
            .execute(
                &sql,
                params![
                    (!invalidate).then_some(&r.wanted),
                    segment,
                    part,
                    document,
                    source,
                    row.0,
                    row.1
                ],
            )
            .ok()?;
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
