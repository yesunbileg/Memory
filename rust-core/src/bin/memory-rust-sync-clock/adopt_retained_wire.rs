// A positive provider receipt does not grant ownership. Keep the discovered
// marker and exact operation fence until independent readiness arrives.
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::PathBuf,
    sync::mpsc,
    thread,
    time::Duration,
};

use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::{
    claim_markdown_wire::notebook_digest,
    finish_cleanup_wire::{owner_transaction, read_request},
    link_ready_wire::adopt_followup,
    register_upload_wire::valid_id,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    archive: PathBuf,
    device: u64,
    inode: u64,
    job_id: i64,
    segment: String,
    revision: i64,
    title: String,
    source: String,
    previous: String,
    old_sources: String,
    prior_sources: String,
    status: String,
    failure: Option<String>,
    error: Option<String>,
    attempts: i64,
    retry_bits: u64,
    snapshot_sha: String,
    notebook_sha: String,
    masking_policy: i64,
}

fn adopt(input: &Request) -> Option<&'static str> {
    let retry = f64::from_bits(input.retry_bits);
    let prior: Vec<String> = serde_json::from_str(&input.prior_sources).ok()?;
    let previous: Vec<String> = serde_json::from_str(&input.previous).ok()?;
    let old: Vec<String> = serde_json::from_str(&input.old_sources).ok()?;
    let check = |values: &[String]| {
        values.len() <= 50
            && values
                .iter()
                .all(|item| valid_id(item) && item != &input.source)
    };
    let is_sha = |value: &str| {
        value.len() == 64
            && value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    };
    if input.version != 1
        || input.job_id < 1
        || input.revision < 1
        || input.attempts < 0
        || !retry.is_finite()
        || retry < 0.0
        || input.masking_policy != 3
        || !matches!(input.status.as_str(), "uploading" | "uncertain")
        || !valid_id(&input.source)
        || !is_sha(&input.snapshot_sha)
        || !is_sha(&input.notebook_sha)
        || !check(&prior)
        || !check(&previous)
        || !check(&old)
        || prior.iter().collect::<std::collections::HashSet<_>>().len() != prior.len()
        || input.title
            != format!(
                "{}-r{}-{}.md",
                input.segment,
                input.revision,
                &input.snapshot_sha[..16]
            )
    {
        return None;
    }
    owner_transaction(&input.archive, input.device, input.inode, |tx| {
        if notebook_digest(tx)? != input.notebook_sha {
            return Some(false);
        }
        let exact: Option<Vec<u8>> = tx.query_row(
            "SELECT o.snapshot FROM main.sync_jobs j
             JOIN main.segments s ON s.id=j.segment_id AND s.revision=j.revision
             JOIN main.outbound_revisions o ON o.segment_id=j.segment_id AND o.revision=j.revision
             WHERE j.id=?1 AND j.segment_id=?2 AND j.revision=?3 AND j.title=?4
               AND j.stage=?5 AND j.new_source_id IS NULL AND j.old_source_ids=?6
               AND j.prior_source_ids=?7 AND j.error IS ?8 AND j.failure_phase IS ?9
               AND j.attempts=?10 AND j.next_attempt=?11 AND o.sha256=?12 AND o.masking_policy=?13
               AND s.state IN ('open','sealed') AND s.content_hash<>''
               AND NOT EXISTS(SELECT 1 FROM main.settings WHERE key IN
                    ('docs_web_session','cold_archive_plan','cold_archive_enabled','notebook_source_names'))
               AND NOT EXISTS(SELECT 1 FROM main.source_map WHERE source_id=?14)
               AND NOT EXISTS(SELECT 1 FROM main.source_receipts WHERE source_id=?14)
               AND NOT EXISTS(SELECT 1 FROM main.registered_sources WHERE source_id=?14)
               AND NOT EXISTS(SELECT 1 FROM main.sync_jobs h
                    WHERE h.new_source_id=?14 OR (h.segment_id=j.segment_id AND h.stage='missing'))
               AND NOT EXISTS(SELECT 1 FROM main.checkpoints WHERE key IN
                    ('source-adoption:'||?14,'docs-link-ownership:'||?14,'markdown-upload-name:'||j.id))
               AND NOT EXISTS(SELECT 1 FROM main.segment_messages sm
                 JOIN main.messages m ON m.id=sm.message_id JOIN main.conversations c ON c.id=m.conversation_id
                 WHERE sm.segment_id=j.segment_id AND c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:')",
            params![input.job_id,input.segment,input.revision,input.title,input.status,input.previous,input.prior_sources,
                input.error,input.failure,input.attempts,retry,input.snapshot_sha,input.masking_policy,input.source],
            |row| row.get(0),
        ).optional().ok()?;
        if !exact.is_some_and(|raw| format!("{:x}", Sha256::digest(raw)) == input.snapshot_sha) {
            return Some(false);
        }
        let mut mapped = tx.prepare(
            "WITH RECURSIVE ancestors(id) AS (
              SELECT ?1 UNION SELECT sp.parent_id FROM main.segment_parents sp JOIN ancestors a ON sp.segment_id=a.id
             ) SELECT sm.source_id FROM main.source_map sm JOIN ancestors a ON a.id=sm.segment_id"
        ).ok()?;
        let mappings = mapped
            .query_map([&input.segment], |row| row.get::<_, String>(0))
            .ok()?
            .collect::<rusqlite::Result<Vec<_>>>()
            .ok()?;
        let mut seen = std::collections::HashSet::new();
        let expected: Vec<String> = previous
            .into_iter()
            .chain(mappings)
            .filter(|item| seen.insert(item.clone()))
            .collect();
        if old != expected {
            return Some(false);
        }
        if tx.execute(
            "INSERT INTO main.checkpoints(key,value) VALUES('source-adoption:'||?1,'discovered')",
            [&input.source],
        ).ok()? != 1 || tx.execute(
            "UPDATE main.sync_jobs SET stage='processing',new_source_id=?2,old_source_ids=?3,
             failure_phase='finalize_uncertain' WHERE id=?1",
            params![input.job_id,input.source,input.old_sources],
        ).ok()? != 1 {
            return None;
        }
        Some(true)
    })
}

fn vote(fd: &str) -> Option<mpsc::Receiver<u8>> {
    let n: u32 = fd.parse().ok()?;
    if !(3..=i32::MAX as u32).contains(&n) {
        return None;
    }
    let link = PathBuf::from(format!("/proc/self/fd/{n}"));
    if !fs::read_link(&link).ok()?.to_str()?.starts_with("pipe:[") {
        return None;
    }
    let mut pipe = File::open(link).ok()?;
    let (send, receive) = mpsc::sync_channel(1);
    thread::Builder::new()
        .spawn(move || {
            let mut byte = [0];
            if pipe.read_exact(&mut byte).is_ok() {
                let _ = send.send(byte[0]);
            }
        })
        .ok()?;
    Some(receive)
}

pub(super) fn run(fd: &str, gate: &str, receipt: &str, mut out: impl Write) -> Option<()> {
    let input: Request = read_request(fd, "/memfd:memory-adopt-retained (deleted)")?;
    let signal = vote(gate)?;
    if adopt(&input)? != "committed" {
        out.write_all(b"X").ok()?;
        out.flush().ok()?;
        return None;
    }
    out.write_all(b"A").ok()?;
    out.flush().ok()?;
    if signal.recv_timeout(Duration::from_secs(600)).ok()? != b'L' {
        return None;
    }
    let status = adopt_followup(
        receipt,
        &input.archive,
        (input.device, input.inode),
        input.job_id,
        &input.source,
        &input.notebook_sha,
    )?;
    writeln!(out, "{{\"status\":\"{status}\",\"version\":1}}").ok()?;
    out.flush().ok()
}
