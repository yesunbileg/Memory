// Classify current local evidence only. No remote access, journal write,
// send authorization, or proof of provider readiness is conferred.
use std::{io::Write, path::PathBuf};

use memory_rust_catalog::valid_archive;
use rusqlite::{OptionalExtension, params};
use serde::Deserialize;

use super::finish_cleanup_wire::{open_scoped_owner, read_request};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    archive: PathBuf,
    device: u64,
    inode: u64,
    binding: [Option<String>; 5],
    job_id: i64,
    source_id: String,
    stage: String,
    phase: Option<String>,
    masking_policy: i64,
}

pub(super) fn run(fd: &str, mut output: impl Write) -> Option<()> {
    let request: Request = read_request(fd, "/memfd:memory-sync-read-retry (deleted)")?;
    if request.version != 1
        || request.binding[0].as_ref().is_none_or(String::is_empty)
        || request.binding[1].as_ref().is_none_or(String::is_empty)
        || request.binding[4].is_some()
        || request.job_id < 1
        || request.masking_policy != 3
        || request.source_id.is_empty()
        || !matches!(
            (request.stage.as_str(), request.phase.as_deref()),
            ("processing", Some("readiness")) | ("ready", None)
        )
    {
        return None;
    }
    let mut db = open_scoped_owner(&request.archive, request.device, request.inode)?;
    db.execute_batch("PRAGMA query_only=ON").ok()?;
    let tx = db.transaction().ok()?;
    valid_archive(&tx).ok()?;
    if tx
        .pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0))
        .ok()?
        != "wal"
    {
        return None;
    }
    for (key, expected) in [
        "notebook_id",
        "archive_instance_id",
        "notebook_identity",
        "storage_path",
        "docs_web_session",
    ]
    .into_iter()
    .zip(&request.binding)
    {
        let actual: Option<String> = tx
            .query_row(
                "SELECT value FROM main.settings WHERE key=?1",
                [key],
                |row| row.get(0),
            )
            .optional()
            .ok()?;
        if &actual != expected {
            return None;
        }
    }
    let excluded: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE
               type='trigger' OR (type='table' AND name IN ('google_docs_parts','google_docs_publications')))
          OR EXISTS(SELECT 1 FROM main.checkpoints WHERE key>='docs-' AND key<'docs.')
          OR EXISTS(SELECT 1 FROM main.sync_jobs WHERE failure_phase='google_docs_cutover')",
        [], |row| row.get(0),
    ).ok()?;
    let eligible = !excluded
        && tx
            .query_row(
                r"SELECT 1 FROM sync_jobs j
          JOIN segments s ON s.id=j.segment_id AND s.revision=j.revision
          JOIN outbound_revisions o ON o.segment_id=j.segment_id
            AND o.revision=j.revision AND o.masking_policy=?
          JOIN registered_sources r ON r.source_id=j.new_source_id
          WHERE j.id=? AND j.new_source_id=? AND j.stage=?
            AND j.failure_phase IS ? AND j.old_source_ids='[]'
            AND s.state IN ('open','sealed')
            AND NOT EXISTS(SELECT 1 FROM source_map
              WHERE source_id=r.source_id OR segment_id=j.segment_id)
            AND NOT EXISTS(SELECT 1 FROM source_receipts WHERE source_id=r.source_id)
            AND NOT EXISTS(SELECT 1 FROM sync_jobs
              WHERE new_source_id=r.source_id AND id!=j.id)
            AND NOT EXISTS(SELECT 1 FROM checkpoints
              WHERE key IN ('markdown-attempt-binding:'||j.id,
                 'source-adoption:'||r.source_id,'docs-link-ownership:'||r.source_id))
            AND CASE WHEN json_valid(j.prior_source_ids)
              THEN json_type(j.prior_source_ids)='array'
                AND NOT EXISTS (SELECT 1 FROM json_each(j.prior_source_ids)
                  WHERE type!='text' OR value=r.source_id)
              ELSE 0 END
          ",
                params![
                    request.masking_policy,
                    request.job_id,
                    request.source_id,
                    request.stage,
                    request.phase
                ],
                |_| Ok(()),
            )
            .optional()
            .ok()?
            .is_some();
    writeln!(output, "{{\"version\":1,\"eligible\":{eligible}}}").ok()?;
    output.flush().ok()
}
