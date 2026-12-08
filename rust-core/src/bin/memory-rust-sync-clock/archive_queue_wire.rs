// The queue owns a read snapshot, not authority to upload or delete.
use std::{io::Write, path::PathBuf};

use memory_rust_catalog::{
    sync_queue::{Job, Stage, order},
    valid_archive,
};
use rusqlite::OptionalExtension;
use serde::Deserialize;
use serde_json::json;

use super::finish_cleanup_wire::{open_scoped_owner, read_request};

const LIMIT: usize = 4096;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    archive: PathBuf,
    device: u64,
    inode: u64,
    binding: [Option<String>; 5],
    scope: Option<Vec<String>>,
}

fn stage(raw: &str) -> Option<Stage> {
    Some(match raw {
        "pending" => Stage::Pending,
        "blocked" => Stage::Blocked,
        "uploading" => Stage::Uploading,
        "uncertain" => Stage::Uncertain,
        "registered" => Stage::Registered,
        "processing" => Stage::Processing,
        "ready" => Stage::Ready,
        "cleanup" => Stage::Cleanup,
        "missing" => Stage::Missing,
        _ => return None,
    })
}

fn segment_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= 128
}

pub(super) fn run(fd: &str, mut output: impl Write) -> Option<()> {
    let request: Request = read_request(fd, "/memfd:memory-archive-queue (deleted)")?;
    if request.version != 1
        || request.binding[0].as_ref().is_none_or(String::is_empty)
        || request.binding[1].as_ref().is_none_or(String::is_empty)
        || request.binding[4].is_some()
        || request
            .scope
            .as_ref()
            .is_some_and(|scope| scope.len() > LIMIT || scope.iter().any(|key| !segment_id(key)))
    {
        return None;
    }
    let mut db = open_scoped_owner(&request.archive, request.device, request.inode)?;
    db.execute_batch("PRAGMA query_only=ON").ok()?;
    let tx = db.transaction().ok()?;
    valid_archive(&tx).ok()?;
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
        "SELECT EXISTS(SELECT 1 FROM main.settings WHERE key='cold_archive_plan')
          OR EXISTS(SELECT 1 FROM main.sqlite_schema WHERE
               type='trigger' OR (type='table' AND name IN ('google_docs_parts','google_docs_publications')))
          OR EXISTS(SELECT 1 FROM main.checkpoints WHERE key>='docs-' AND key<'docs.')
          OR EXISTS(SELECT 1 FROM main.sync_jobs WHERE failure_phase='google_docs_cutover')",
        [], |row| row.get(0),
    ).ok()?;
    if excluded {
        return None;
    }
    let rows = tx
        .prepare(
            "SELECT j.id,j.segment_id,j.revision,j.stage,
           EXISTS(SELECT 1 FROM main.segment_parents p WHERE p.segment_id=j.segment_id)
         FROM main.sync_jobs j WHERE j.stage NOT IN ('done','superseded')
         ORDER BY j.id LIMIT 4097",
        )
        .ok()?
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, bool>(4)?,
            ))
        })
        .ok()?
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    if rows.len() > LIMIT {
        writeln!(output, "{}", json!({"version": 1, "status": "capacity"})).ok()?;
        return output.flush().ok();
    }
    let mut jobs = Vec::with_capacity(rows.len());
    let mut identity = std::collections::HashMap::with_capacity(rows.len());
    for (id, segment, revision, raw_stage, has_parent) in &rows {
        if *id < 1 || *revision < 1 || !segment_id(segment) {
            return None;
        }
        jobs.push(Job {
            id: *id,
            segment,
            stage: stage(raw_stage)?,
            has_parent: *has_parent,
        });
        if identity.insert(*id, (segment, revision)).is_some() {
            return None;
        }
    }
    let scope = request
        .scope
        .as_ref()
        .map(|keys| keys.iter().map(String::as_str).collect::<Vec<_>>());
    let order = order(&jobs, scope.as_deref());
    let batch: Vec<_> = order
        .iter()
        .map(|id| {
            let (segment, revision) = identity[id];
            (id, segment, revision)
        })
        .collect();
    writeln!(
        output,
        "{}",
        json!({"version": 1, "status": "selected", "jobs": batch})
    )
    .ok()?;
    output.flush().ok()
}
