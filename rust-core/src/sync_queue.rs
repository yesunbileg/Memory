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
