// Retire a stale, never-dispatched job without changing a replacement job.
use std::{io::Write, path::PathBuf};

use rusqlite::params;
use serde::Deserialize;

use super::finish_cleanup_wire::{owner_transaction, read_request};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    archive: PathBuf,
    device: u64,
    inode: u64,
    id: i64,
    segment: String,
    revision: i64,
    title: String,
    stage: String,
    attempts: i64,
    retry_bits: u64,
    error: Option<String>,
    current_revision: i64,
    current_state: String,
}

pub(super) fn run(fd: &str, mut out: impl Write) -> Option<()> {
    let r: Request = read_request(fd, "/memfd:memory-supersede-unsent (deleted)")?;
    let retry = f64::from_bits(r.retry_bits);
    if r.version != 1
        || r.id < 1
        || r.revision < 1
        || r.current_revision < 1
        || r.attempts < 0
        || !retry.is_finite()
        || retry < 0.0
        || r.segment.is_empty()
        || r.title.is_empty()
        || !matches!(r.stage.as_str(), "pending" | "blocked")
        || !matches!(r.current_state.as_str(), "open" | "sealed" | "retired")
        || (r.current_revision == r.revision && r.current_state != "retired")
    {
        return None;
    }
    let status = owner_transaction(&r.archive, r.device, r.inode, |tx| {
        let docs_parts: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema
                        WHERE type='table' AND name='google_docs_parts')",
                [],
                |row| row.get(0),
            )
            .ok()?;
        if docs_parts
            && tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM main.google_docs_parts WHERE segment_id=?)",
                    [&r.segment],
                    |row| row.get::<_, bool>(0),
                )
                .ok()?
        {
            return Some(false);
        }
        let changed = tx
            .execute(
                "UPDATE main.sync_jobs AS j SET stage='superseded'
             WHERE j.id=?1 AND j.segment_id=?2 AND j.revision=?3 AND j.title=?4
               AND j.stage=?5 AND j.attempts=?6 AND j.next_attempt=?7 AND j.error IS ?8
               AND j.new_source_id IS NULL AND j.prior_source_ids IS NULL
               AND j.old_source_ids='[]' AND j.failure_phase IS NULL
               AND NOT EXISTS (SELECT 1 FROM main.settings
                               WHERE key IN ('docs_web_session','cold_archive_plan'))
               AND NOT EXISTS (SELECT 1 FROM main.sync_jobs h
                               WHERE h.segment_id=j.segment_id AND h.stage='missing')
               AND EXISTS (SELECT 1 FROM main.segments s WHERE s.id=j.segment_id
                           AND s.revision=?9 AND s.state=?10)",
                params![
                    r.id,
                    r.segment,
                    r.revision,
                    r.title,
                    r.stage,
                    r.attempts,
                    retry,
                    r.error,
                    r.current_revision,
                    r.current_state
                ],
            )
            .ok()?;
        Some(changed == 1)
    })?;
    writeln!(out, "{{\"version\":1,\"status\":\"{status}\"}}").ok()?;
    out.flush().ok()
}
