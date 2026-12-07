//! Ordinary mapped-source receipts, omissions and unready jobs. No provider I/O.
use super::finish_cleanup_wire::{owner_transaction, read_request_limit};
use rusqlite::{OptionalExtension, Transaction, params};
use serde::Deserialize;
use std::{
    collections::{HashMap, HashSet},
    io::Write,
    path::PathBuf,
};

const MAX_PACKET: usize = 256 * 1024;
const BINDING_KEYS: [&str; 3] = ["archive_instance_id", "notebook_identity", "storage_path"];
const WITNESS: &str = "SELECT m.segment_id,m.source_id,m.revision,
       json_array(m.segment_id,m.source_id,m.revision,s.state,s.revision,s.content_hash,
                  j.id,j.title,j.stage,j.new_source_id,j.old_source_ids,j.attempts,
                  j.error,j.prior_source_ids,j.failure_phase,
                  c.value,r.source_id,r.segment_id,r.revision,r.masking_policy,
                  r.sha256,r.remote_state,o.masking_policy,o.sha256),
       s.state,j.id,j.stage,j.error,j.failure_phase,c.value,
       EXISTS(SELECT 1 FROM source_receipts rr JOIN outbound_revisions oo USING(segment_id,revision)
              WHERE rr.source_id=m.source_id AND rr.segment_id=m.segment_id
                AND rr.revision=m.revision AND rr.masking_policy=3
                AND oo.masking_policy=rr.masking_policy AND oo.sha256=rr.sha256),
       j.next_attempt,r.verified_at
FROM main.source_map m JOIN main.segments s ON s.id=m.segment_id
LEFT JOIN main.sync_jobs j ON j.segment_id=m.segment_id AND j.revision=m.revision
LEFT JOIN main.checkpoints c ON c.key='remote-absence:'||m.segment_id||':'||m.revision
LEFT JOIN main.source_receipts r ON r.source_id=m.source_id
LEFT JOIN main.outbound_revisions o ON o.segment_id=m.segment_id AND o.revision=m.revision
LIMIT 51";
const SCOPE: &str = "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema
    WHERE type='table' AND name IN ('google_docs_parts','google_docs_publications'))
    OR EXISTS(SELECT 1 FROM main.checkpoints WHERE key>='docs-' AND key<'docs.')
    OR EXISTS(SELECT 1 FROM main.sync_jobs WHERE failure_phase='google_docs_cutover')
    OR EXISTS(SELECT 1 FROM main.settings WHERE key IN
       ('docs_web_session','cold_archive_plan','cold_archive_enabled'))";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    archive: PathBuf,
    device: u64,
    inode: u64,
    notebook: String,
    binding: [Option<String>; 3],
    now_bits: u64,
    items: Vec<Item>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Item {
    segment: String,
    source: String,
    revision: i64,
    fact: u16,
    action: u8,
    witness: String,
    retry_bits: Option<u64>,
    verified_bits: Option<u64>,
}

struct Current {
    witness: String,
    retry_bits: Option<u64>,
    verified_bits: Option<u64>,
    state: String,
    job_id: Option<i64>,
    stage: Option<String>,
    error: Option<String>,
    phase: Option<String>,
    omission: Option<String>,
    attested: bool,
}

fn setting(tx: &Transaction<'_>, key: &str) -> Option<Option<String>> {
    tx.query_row("SELECT value FROM main.settings WHERE key=?1", [key], |r| {
        r.get(0)
    })
    .optional()
    .ok()
}

fn source_id(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}
fn segment_id(value: &str) -> bool {
    value
        .strip_prefix("SEG-")
        .is_some_and(|n| (3..=20).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()))
}

// Independently assert the local half of the already-verified resident plan.
// Remote state is the exact current provider observation projected by the
// caller and bound to the source ID by the immutable, sealed packet.
fn matches_plan(item: &Item, row: &Current) -> bool {
    if row.witness != item.witness
        || row.retry_bits != item.retry_bits
        || row.verified_bits != item.verified_bits
    {
        return false;
    }
    if row.state == "retired" {
        return item.fact == 0 && item.action == 0;
    }
    if !matches!(row.state.as_str(), "open" | "sealed")
        || row.phase.is_some()
        || !segment_id(&item.segment)
        || !source_id(&item.source)
        || item.revision < 0
        || item.fact >= 1024
        || item.fact & 1 == 0
    {
        return false;
    }
    let remote = (item.fact >> 1) & 3;
    let job = match (row.job_id, row.stage.as_deref()) {
        (None, None) => 0,
        (Some(_), Some("done")) => 1,
        (Some(_), Some("cleanup")) => 2,
        (Some(_), Some("missing")) if row.error.as_deref() == Some("remote_missing") => 3,
        (Some(_), Some("missing")) => 4,
        _ => return false,
    };
    let saved = match row.omission.as_deref() {
        None => 0,
        Some(_) if remote != 2 || !row.attested => 4,
        Some(raw) => match serde_json::from_str::<serde_json::Value>(raw) {
            Ok(serde_json::Value::Null) => 1,
            Ok(serde_json::Value::String(s)) if s == "done" => 2,
            Ok(serde_json::Value::String(s)) if s == "cleanup" => 3,
            _ => return false,
        },
    };
    let fact = 1 | (remote << 1) | (job << 3) | (saved << 6) | ((row.attested as u16) << 9);
    if fact != item.fact {
        return false;
    }
    let action = match remote {
        0 if job <= 2 => 9 + job,
        0 => 8,
        1 if job == 0 => 6,
        1 if job == 1 => 7,
        1 => 5,
        2 if row.attested && job == 3 && (1..=3).contains(&saved) => 1 + saved,
        2 => 1,
        _ => return false,
    };
    u16::from(item.action) == action
}

fn apply(tx: &Transaction<'_>, input: &Request, now: f64) -> Option<bool> {
    // The canonical owner has acquired BEGIN IMMEDIATE and checked archive
    // identity, flock, WAL and schema. Recheck ordinary scope and exact binding.
    if tx.query_row(SCOPE, [], |r| r.get::<_, bool>(0)).ok()?
        || setting(tx, "notebook_id")?.as_deref() != Some(input.notebook.as_str())
    {
        return Some(false);
    }
    for (key, value) in BINDING_KEYS.into_iter().zip(&input.binding) {
        if setting(tx, key)?.as_ref() != value.as_ref() {
            return Some(false);
        }
    }
    let count: i64 = tx
        .query_row("SELECT count(*) FROM main.source_map", [], |r| r.get(0))
        .ok()?;
    if count != input.items.len() as i64 {
        return Some(false);
    }
    let mut statement = tx.prepare(WITNESS).ok()?;
    let records = statement
        .query_map([], |r| {
            Ok((
                (
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ),
                Current {
                    witness: r.get(3)?,
                    state: r.get(4)?,
                    job_id: r.get(5)?,
                    stage: r.get(6)?,
                    error: r.get(7)?,
                    phase: r.get(8)?,
                    omission: r.get(9)?,
                    attested: r.get(10)?,
                    retry_bits: r.get::<_, Option<f64>>(11)?.map(f64::to_bits),
                    verified_bits: r.get::<_, Option<f64>>(12)?.map(f64::to_bits),
                },
            ))
        })
        .ok()?
        .collect::<rusqlite::Result<Vec<_>>>()
        .ok()?;
    drop(statement);
    let rows: HashMap<_, _> = records.into_iter().collect();
    if rows.len() != input.items.len() {
        return Some(false);
    }
    let mut seen = HashSet::new();
    let mut selected = Vec::with_capacity(input.items.len());
    for item in &input.items {
        let key = (item.segment.clone(), item.source.clone(), item.revision);
        let Some(row) = rows.get(&key) else {
            return Some(false);
        };
        if !seen.insert(key) || !matches_plan(item, row) {
            return Some(false);
        }
        selected.push((item, row));
    }
    // All assertions completed before the first mutation. Preserve original
    // plan order, refresh receipts first, then omissions, then unready jobs.
    for (item, _) in &selected {
        let state = match item.action {
            0 => continue,
            1..=4 => "ready",
            5..=7 => "unready",
            8..=11 => "missing",
            _ => return None,
        };
        tx.execute(
            "UPDATE main.source_receipts SET remote_state=?1,verified_at=?2 WHERE source_id=?3",
            params![state, now, item.source],
        )
        .ok()?;
    }
    for (item, row) in &selected {
        let (segment, revision, source) = (&item.segment, item.revision, &item.source);
        let key = format!("remote-absence:{segment}:{revision}");
        match item.action {
            8..=11 => {
                let prior = match item.action {
                    9 => Some("null"),
                    10 => Some("\"done\""),
                    11 => Some("\"cleanup\""),
                    _ => None,
                };
                if let Some(value) = prior {
                    tx.execute(
                        "INSERT OR IGNORE INTO main.checkpoints(key,value) VALUES(?1,?2)",
                        params![key, value],
                    )
                    .ok()?;
                }
                let title = format!("{segment}-r{revision}-missing.md");
                if tx.execute("INSERT INTO main.sync_jobs(segment_id,revision,title,stage,new_source_id,error)
                    VALUES(?1,?2,?3,'missing',?4,'remote_missing') ON CONFLICT(segment_id,revision)
                    DO UPDATE SET stage='missing',error='remote_missing',next_attempt=0",
                    params![segment, revision, title, source]).ok()? != 1 { return None; }
                tx.execute(
                    "UPDATE main.segments SET state='sealed' WHERE id=?1 AND state='open'",
                    [segment],
                )
                .ok()?;
            }
            2..=4 => {
                // Both the original job id and exact staged error were checked
                // above. Require the actual held row to change before clearing.
                let id = row.job_id?;
                let changed = if item.action == 2 {
                    tx.execute(
                        "DELETE FROM main.sync_jobs WHERE id=?1 AND segment_id=?2 AND revision=?3
                      AND stage='missing' AND error='remote_missing'",
                        params![id, segment, revision],
                    )
                    .ok()?
                } else {
                    tx.execute("UPDATE main.sync_jobs SET stage=?1,error=NULL,next_attempt=0
                      WHERE id=?2 AND segment_id=?3 AND revision=?4 AND stage='missing' AND error='remote_missing'",
                      params![if item.action == 3 { "done" } else { "cleanup" }, id, segment, revision]).ok()?
                };
                if changed != 1 {
                    return None;
                }
                if tx
                    .execute("DELETE FROM main.checkpoints WHERE key=?1", [key])
                    .ok()?
                    != 1
                {
                    return None;
                }
            }
            _ => {}
        }
    }
    for (item, row) in &selected {
        match item.action {
            6 => {
                let title = format!("{}-r{}-check.md", item.segment, item.revision);
                if tx.execute("INSERT OR IGNORE INTO main.sync_jobs(segment_id,revision,title,stage,new_source_id)
                    VALUES(?1,?2,?3,'cleanup',?4)", params![item.segment, item.revision, title, item.source]).ok()? != 1 {
                    return None;
                }
            }
            7 => {
                if tx.execute("UPDATE main.sync_jobs SET stage='cleanup',new_source_id=?1,error=NULL,attempts=0,next_attempt=0
                    WHERE id=?2 AND segment_id=?3 AND revision=?4 AND stage='done'",
                    params![item.source, row.job_id?, item.segment, item.revision]).ok()? != 1 { return None; }
            }
            _ => {}
        }
    }
    Some(true)
}

pub(super) fn run(fd: &str, mut output: impl Write) -> Option<()> {
    let input: Request =
        read_request_limit(fd, "/memfd:memory-mapped-inventory (deleted)", MAX_PACKET)?;
    let now = f64::from_bits(input.now_bits);
    if input.version != 1
        || !(1..=50).contains(&input.items.len())
        || !now.is_finite()
        || now < 0.0
        || serde_json::from_str::<String>(&input.notebook)
            .ok()?
            .is_empty()
    {
        return None;
    }
    let status = owner_transaction(&input.archive, input.device, input.inode, |tx| {
        apply(tx, &input, now)
    })?;
    writeln!(output, "{{\"version\":1,\"status\":\"{status}\"}}").ok()?;
    output.flush().ok()
}
