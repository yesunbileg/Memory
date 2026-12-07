//! Pure sync queue policy; the caller owns all archive and provider I/O.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stage {
    Pending,
    Blocked,
    Uploading,
    Uncertain,
    Registered,
    Processing,
    Ready,
    Cleanup,
    Done,
    Superseded,
    Missing,
}

#[derive(Clone, Copy, Debug)]
pub struct Job<'a> {
    pub id: i64,
    pub segment: &'a str,
    pub stage: Stage,
    pub has_parent: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Dispatch {
    Skip,
    Deferred,
    ReviewPending,
    ReconcileUncertain,
    ResumeExisting,
}

impl Stage {
    fn is_terminal(self) -> bool {
        matches!(self, Self::Done | Self::Superseded | Self::Missing)
    }

    fn is_recovery(self) -> bool {
        matches!(
            self,
            Self::Uploading
                | Self::Uncertain
                | Self::Registered
                | Self::Processing
                | Self::Ready
                | Self::Cleanup
        )
    }
}

/// Build a stable list of job IDs. A missing source holds every revision of its segment.
/// This list is advisory: the archive owner must re-read each job before dispatch.
pub fn order(jobs: &[Job<'_>], segment_scope: Option<&[&str]>) -> Vec<i64> {
    use std::collections::HashSet;
    let held: HashSet<&str> = jobs
        .iter()
        .filter(|job| job.stage == Stage::Missing)
        .map(|job| job.segment)
        .collect();
    let scope = segment_scope.map(|segments| segments.iter().copied().collect::<HashSet<_>>());
    let mut ordered: Vec<(u8, i64)> = jobs
        .iter()
        .filter(|job| {
            !job.stage.is_terminal()
                && !held.contains(job.segment)
                && scope
                    .as_ref()
                    .is_none_or(|segments| segments.contains(job.segment))
        })
        .map(|job| {
            let priority = if job.stage.is_recovery() {
                0
            } else if job.has_parent {
                1
            } else {
                2
            };
            (priority, job.id)
        })
        .collect();
    ordered.sort_unstable();
    ordered.into_iter().map(|(_, id)| id).collect()
}

/// Evaluate an already refreshed job. No result grants permission to upload or delete.
/// Only a changed, unsent pending snapshot may bypass an existing retry deadline.
pub fn dispatch(
    stage: Stage,
    now: f64,
    next_attempt: f64,
    has_registration: bool,
    pending_snapshot_changed: bool,
    segment_on_hold: bool,
) -> Result<Dispatch, &'static str> {
    if !valid_epoch(now) || !valid_epoch(next_attempt) {
        return Err("invalid_sync_clock");
    }
    if segment_on_hold || stage.is_terminal() {
        return Ok(Dispatch::Skip);
    }
    let pending_without_registration =
        matches!(stage, Stage::Pending | Stage::Blocked) && !has_registration;
    if next_attempt > now && !(pending_without_registration && pending_snapshot_changed) {
        return Ok(Dispatch::Deferred);
    }
    Ok(match stage {
        Stage::Uploading | Stage::Uncertain => Dispatch::ReconcileUncertain,
        _ if pending_without_registration => Dispatch::ReviewPending,
        _ => Dispatch::ResumeExisting,
    })
}

/// One live-selected job's complete local gate, before any provider work.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Predispatch {
    Run,
    Defer,
    ReportLocalOnly,
    ReportCutover,
}

#[derive(Clone, Copy, Debug)]
pub struct PredispatchFacts {
    pub stage: Stage,
    pub local_only: bool,
    pub lineage_held: bool,
    pub report_cutover: bool,
    pub automatic: bool,
    pub automatic_review: bool,
    pub review_required: bool,
    pub uncertain_doc: bool,
    pub recoverable_doc: bool,
    pub registered: bool,
    pub snapshot_changed: bool,
    pub now: f64,
    pub deadline: f64,
}

pub fn predispatch(f: PredispatchFacts) -> Result<Predispatch, &'static str> {
    if !valid_epoch(f.now) || !valid_epoch(f.deadline) {
        return Err("invalid_sync_clock");
    }
    if f.stage.is_terminal() {
        return Ok(Predispatch::Defer);
    }
    if f.local_only {
        return Ok(Predispatch::ReportLocalOnly);
    }
    if f.lineage_held && matches!(f.stage, Stage::Pending | Stage::Blocked) {
        return Ok(if f.report_cutover {
            Predispatch::ReportCutover
        } else {
            Predispatch::Defer
        });
    }
    let review = f.review_required || (!f.automatic && f.uncertain_doc && f.recoverable_doc);
    let decision = dispatch(
        f.stage,
        f.now,
        if review { f.now } else { f.deadline },
        f.registered,
        f.snapshot_changed,
        f.automatic && f.automatic_review,
    )?;
    Ok(match decision {
        Dispatch::Skip | Dispatch::Deferred => Predispatch::Defer,
        _ => Predispatch::Run,
    })
}

/// Advisory outcome for an already observed terminal processing failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProcessingFailure {
    Preserve,
    HoldUncertain,
    Cleanup,
}

/// Only an owned, unmapped, processing source may be cleaned up. An
/// ambiguous finalization must retain the exact registration for recovery.
/// No result alone authorizes a provider operation.
pub fn processing_failure(
    has_source: bool,
    owned: bool,
    mapped: bool,
    processing: bool,
    finalize_uncertain: bool,
) -> ProcessingFailure {
    if !has_source || !owned || mapped || !processing {
        ProcessingFailure::Preserve
    } else if finalize_uncertain {
        ProcessingFailure::HoldUncertain
    } else {
        ProcessingFailure::Cleanup
    }
}

/// First-pass drain outcome, distinct from a recoverable per-job block.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DrainOutcome {
    Complete,
    Blocked,
    Merge,
    Hold,
    RetryStop,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DrainContinuation {
    Finish,
    DeferChanged,
    RebuildChanged,
}

/// Plan the one allowed stale-snapshot revisit. A quota/auth stop and an
/// ambiguous receipt must not cause another provider dispatch in this drain.
pub fn drain_continuation(
    outcome: DrainOutcome,
    changed: bool,
    outbound_conflict: bool,
) -> DrainContinuation {
    if !changed || outbound_conflict || outcome == DrainOutcome::Hold {
        DrainContinuation::Finish
    } else if matches!(outcome, DrainOutcome::Merge | DrainOutcome::RetryStop) {
        DrainContinuation::DeferChanged
    } else {
        DrainContinuation::RebuildChanged
    }
}

fn valid_epoch(value: f64) -> bool {
    value.is_finite() && value >= 0.0
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Retry {
    pub attempts: i64,
    pub next_attempt: f64,
}

/// Compute a retry receipt, not an operation: recovery must preserve the job's stage.
pub fn retry(now: f64, previous_attempts: i64) -> Result<Retry, &'static str> {
    if !valid_epoch(now) {
        return Err("invalid_sync_clock");
    }
    if previous_attempts < 0 {
        return Err("invalid_sync_attempts");
    }
    let attempts = previous_attempts
        .checked_add(1)
        .ok_or("invalid_sync_attempts")?;
    let delay = (30_u64 << previous_attempts.min(7)).min(3600) as f64;
    let next_attempt = now + delay;
    if !next_attempt.is_finite() || next_attempt <= now {
        return Err("invalid_sync_clock");
    }
    Ok(Retry {
        attempts,
        next_attempt,
    })
}

pub const MAX_HOLD_ROOTS: usize = 1024;
pub const MAX_HOLD_EDGES: usize = 2048;

/// Compute the transitive publication fence from a coherent, bounded local
/// queue projection. The worker owns all facts and may only use this to block
/// new sends. A cycle cannot remove a hold or cause unbounded traversal.
pub fn hold_lineages<'a>(
    roots: &[&'a str],
    edges: &[(&'a str, &'a str)],
) -> Result<Vec<&'a str>, &'static str> {
    use std::collections::{HashMap, HashSet};
    if roots.len() > MAX_HOLD_ROOTS || edges.len() > MAX_HOLD_EDGES {
        return Err("sync_hold_limit");
    }
    let valid_id = |id: &str| {
        id.len() <= 24
            && id.strip_prefix("SEG-").is_some_and(|suffix| {
                suffix.len() >= 3 && suffix.bytes().all(|byte| byte.is_ascii_digit())
            })
    };
    let mut children = HashMap::<&str, Vec<&str>>::new();
    for &(parent, child) in edges {
        if !valid_id(parent) || !valid_id(child) {
            return Err("invalid_sync_segment");
        }
        children.entry(parent).or_default().push(child);
    }
    let mut visited = HashSet::new();
    let mut pending = Vec::new();
    for &root in roots {
        if !valid_id(root) {
            return Err("invalid_sync_segment");
        }
        if visited.insert(root) {
            pending.push(root);
        }
    }
    while let Some(parent) = pending.pop() {
        for &child in children.get(parent).into_iter().flatten() {
            if visited.insert(child) {
                pending.push(child);
            }
        }
    }
    let mut result: Vec<_> = visited.into_iter().collect();
    result.sort_unstable();
    Ok(result)
}
