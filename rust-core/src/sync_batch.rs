//! Bounded, deterministic per-job advice for one coherent durable queue read.
//! No I/O or authority to upload, delete, or alter archive state.

use crate::{
    sync_queue::{Job, Stage, order},
    sync_recovery::{
        Action, Checkpoint, Input, Registration, Remote, Revision, Snapshot, next_action,
    },
};
use std::collections::{HashMap, HashSet};

pub const MAX_BATCH_JOBS: usize = 1024;
const MAX_SEGMENT_BYTES: usize = 128;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Inventory {
    /// Caller asserts an untruncated view of all revisions in the requested
    /// scope, including Missing rows and retained recovery jobs. Only a pinned
    /// read can provide this. A page of pending jobs is not a complete inventory.
    Complete,
    Partial,
}

#[derive(Clone, Copy, Debug)]
pub struct BatchJob<'a> {
    pub id: i64,
    pub segment: &'a str,
    pub has_parent: bool,
    pub stage: Stage,
    pub retry_at: f64,
    pub snapshot: Snapshot,
    pub revision: Revision,
    pub registration: Registration,
    pub remote: Remote,
    pub checkpoint: Checkpoint,
    pub has_pre_upload_inventory: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlanEntry {
    pub id: i64,
    pub action: Action,
}

#[derive(Debug, PartialEq)]
pub struct Plan {
    /// Stable queue review order, including deferred jobs. Not an execution list.
    pub ordered: Vec<PlanEntry>,
    /// A missing revision and all its nonterminal siblings, sorted by job ID.
    /// These are excluded from ordered, not merely deferred.
    pub held_ids: Vec<i64>,
}

/// Plan a single ordinary queue batch from caller-provided durable facts.
/// Completeness and positive proof enums are caller assertions, not independently
/// verified here. The caller must re-read and verify each stage's ownership,
/// remote state, immutable bytes and current revision before doing anything.
/// This function does not replace the separate manual/automatic preflight policy.
pub fn plan(
    now: f64,
    inventory: Inventory,
    jobs: &[BatchJob<'_>],
    scope: Option<&[&str]>,
) -> Result<Plan, &'static str> {
    if inventory != Inventory::Complete {
        return Err("sync_batch_requires_complete_inventory");
    }
    if jobs.len() > MAX_BATCH_JOBS || scope.is_some_and(|names| names.len() > MAX_BATCH_JOBS) {
        return Err("sync_batch_limit");
    }
    let valid_epoch = |time| (0.0..=253_402_300_799.0).contains(&time);
    if !valid_epoch(now) || jobs.iter().any(|job| !valid_epoch(job.retry_at)) {
        return Err("invalid_sync_clock");
    }
    let valid_segment = |name: &str| {
        !name.is_empty() && name.len() <= MAX_SEGMENT_BYTES && !name.chars().any(char::is_control)
    };
    if jobs.iter().any(|job| !valid_segment(job.segment))
        || scope.is_some_and(|names| names.iter().any(|name| !valid_segment(name)))
    {
        return Err("invalid_sync_segment");
    }

    let mut by_id = HashMap::with_capacity(jobs.len());
    let mut queue = Vec::with_capacity(jobs.len());
    let mut held = HashSet::new();
    let mut current = HashSet::new();
    let mut unsettled = HashSet::new();
    for job in jobs {
        if job.id <= 0 || by_id.insert(job.id, job).is_some() {
            return Err("invalid_sync_job_id");
        }
        if job.revision == Revision::Current && !current.insert(job.segment) {
            return Err("incoherent_current_revision");
        }
        if matches!(
            job.stage,
            Stage::Uploading
                | Stage::Uncertain
                | Stage::Registered
                | Stage::Processing
                | Stage::Ready
                | Stage::Cleanup
        ) || (matches!(job.stage, Stage::Pending | Stage::Blocked)
            && (job.has_pre_upload_inventory || job.registration != Registration::None))
        {
            unsettled.insert(job.segment);
        }
        if job.stage == Stage::Missing {
            held.insert(job.segment);
        }
        queue.push(Job {
            id: job.id,
            segment: job.segment,
            stage: job.stage,
            has_parent: job.has_parent,
        });
    }

    let mut ordered = Vec::new();
    for id in order(&queue, scope) {
        let job = by_id[&id];
        let action = next_action(Input {
            now,
            stage: job.stage,
            retry_at: job.retry_at,
            segment_held: false, // order() has already excluded every held segment.
            snapshot: job.snapshot,
            revision: job.revision,
            registration: job.registration,
            remote: job.remote,
            checkpoint: job.checkpoint,
            has_pre_upload_inventory: job.has_pre_upload_inventory,
        })?;
        // A new revision cannot leapfrog an older provider attempt just
        // because the older job is deferred by its retry deadline.
        let action = if unsettled.contains(job.segment)
            && matches!(
                action,
                Action::PrepareUnsent | Action::RefreshUnsentSnapshot
            ) {
            Action::HoldAmbiguous
        } else {
            action
        };
        ordered.push(PlanEntry { id, action });
    }
    let scope = scope.map(|names| names.iter().copied().collect::<HashSet<_>>());
    let mut held_ids = jobs
        .iter()
        .filter(|job| {
            !matches!(job.stage, Stage::Done | Stage::Superseded)
                && held.contains(job.segment)
                && scope
                    .as_ref()
                    .is_none_or(|names| names.contains(job.segment))
        })
        .map(|job| job.id)
        .collect::<Vec<_>>();
    held_ids.sort_unstable();
    Ok(Plan { ordered, held_ids })
}
