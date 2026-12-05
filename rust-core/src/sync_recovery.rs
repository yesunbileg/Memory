//! Pure per-job recovery advice from one durable archive snapshot.
//!
//! Not an executor: it never opens the archive, proves a receipt, contacts a
//! provider, or authorizes a send/delete. The owner must re-read the durable
//! state and independently enforce privacy, auth, ownership and operation gates.
//! Input booleans and proof enums are caller assertions, not independently
//! verified by this module. They cannot override contradictory evidence.

use crate::sync_queue::{Dispatch, Stage, dispatch};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Snapshot {
    Unchecked,
    /// Immutable outbound bytes were identified and validated for this attempt.
    Verified,
    Changed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Revision {
    Current,
    /// A newer local revision exists or the segment has been retired.
    Stale,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Registration {
    None,
    /// There is a recorded ID, but no verified registration/adoption witness.
    Unverified,
    Verified,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Remote {
    Unchecked,
    Unavailable,
    /// Same account and binding, complete independently confirmed inventory.
    /// Not a not-found error, listing failure, timeout, or evidence of no send.
    ConfirmedAbsent,
    Processing,
    /// The verified registration is ready; for Cleanup this must cover all
    /// required replacement IDs, not only the current job's primary source.
    Ready,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Checkpoint {
    Unmapped,
    /// Matching durable mapping and receipt for this job/revision.
    MappedAndAttested,
    /// Partial, contradictory, or not verified together in a pinned read.
    Inconsistent,
}

#[derive(Clone, Copy, Debug)]
pub struct Input {
    pub stage: Stage,
    pub now: f64,
    pub retry_at: f64,
    pub segment_held: bool,
    pub snapshot: Snapshot,
    pub revision: Revision,
    pub registration: Registration,
    pub remote: Remote,
    pub checkpoint: Checkpoint,
    /// A captured pre-send inventory belongs to the same immutable attempt.
    pub has_pre_upload_inventory: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    Skip,
    Deferred {
        until: f64,
    },
    VerifyCurrentRevision,
    VerifySnapshot,
    RefreshUnsentSnapshot,
    /// Review a never-started revision. The executor would have to persist
    /// `Uploading` and its inventory before any remote operation.
    PrepareUnsent,
    /// Strictly inspect old inventory/identity plus exact outbound bytes.
    ReconcileFromSnapshot,
    HoldAmbiguous,
    VerifyRegistration,
    HoldMissingRegistration,
    CheckRegisteredSource,
    CheckReadiness,
    /// Re-read revision, mapping and receipt; cannot requeue/upload by itself.
    ReviewUnpublishedAbsence,
    ReviewSuperseded,
    RecordLocalPublication,
    HoldCheckpoint,
    /// Re-read replacement readiness and independently prove predecessor
    /// ownership; this is not permission to delete any remote object.
    ReviewCleanup,
    HoldForExplicitRepair,
}

/// Reuse queue retry semantics, then narrow the next review from durable facts.
/// No ambiguous/persisted remote attempt can emit `PrepareUnsent`.
pub fn next_action(input: Input) -> Result<Action, &'static str> {
    use Action as A;

    let disposition = dispatch(
        input.stage,
        input.now,
        input.retry_at,
        input.registration != Registration::None,
        input.snapshot == Snapshot::Changed || input.revision == Revision::Stale,
        input.segment_held,
    )?;
    if input.segment_held || input.stage == Stage::Missing {
        return Ok(A::HoldForExplicitRepair);
    }
    if disposition == Dispatch::Skip {
        return Ok(A::Skip);
    }
    if disposition == Dispatch::Deferred {
        return Ok(A::Deferred {
            until: input.retry_at,
        });
    }

    if input.registration == Registration::Verified
        && input.checkpoint == Checkpoint::MappedAndAttested
        && input.remote == Remote::ConfirmedAbsent
    {
        return Ok(A::HoldForExplicitRepair);
    }
    if input.checkpoint == Checkpoint::Inconsistent
        || ((input.stage == Stage::Cleanup) != (input.checkpoint == Checkpoint::MappedAndAttested))
    {
        return Ok(A::HoldCheckpoint);
    }

    if disposition == Dispatch::ReviewPending {
        // A saved pre-send inventory is written at the upload boundary. A
        // pending/blocked label alone cannot prove that this attempt never sent.
        if input.has_pre_upload_inventory {
            return Ok(A::HoldAmbiguous);
        }
        if matches!(input.remote, Remote::Processing | Remote::Ready) {
            return Ok(A::VerifyRegistration);
        }
        return Ok(match (input.revision, input.snapshot) {
            (Revision::Unknown, _) => A::VerifyCurrentRevision,
            (Revision::Stale, _) => A::ReviewSuperseded,
            (Revision::Current, Snapshot::Changed) => A::RefreshUnsentSnapshot,
            (Revision::Current, Snapshot::Unchecked) => A::VerifySnapshot,
            (Revision::Current, Snapshot::Verified) => A::PrepareUnsent,
        });
    }

    match input.registration {
        Registration::None if disposition == Dispatch::ReconcileUncertain => {
            return Ok(
                if input.has_pre_upload_inventory && input.snapshot == Snapshot::Verified {
                    A::ReconcileFromSnapshot
                } else {
                    A::HoldAmbiguous
                },
            );
        }
        Registration::None => return Ok(A::HoldMissingRegistration),
        Registration::Unverified => return Ok(A::VerifyRegistration),
        Registration::Verified => (),
    }

    Ok(match input.remote {
        Remote::Unchecked | Remote::Unavailable => A::CheckRegisteredSource,
        Remote::Processing => A::CheckReadiness,
        Remote::ConfirmedAbsent if input.stage == Stage::Cleanup => A::HoldForExplicitRepair,
        Remote::ConfirmedAbsent if disposition == Dispatch::ReconcileUncertain => A::HoldAmbiguous,
        Remote::ConfirmedAbsent => A::ReviewUnpublishedAbsence,
        Remote::Ready if input.stage == Stage::Cleanup => A::ReviewCleanup,
        Remote::Ready => match input.revision {
            Revision::Stale => A::ReviewSuperseded,
            Revision::Unknown => A::VerifyCurrentRevision,
            Revision::Current => A::RecordLocalPublication,
        },
    })
}

pub const MAX_RECONCILIATION_CANDIDATES: usize = 50;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MatchEvidence {
    NoMatch,
    ExactUnclaimed,
    ExactClaimed,
    Unreadable,
}

/// Find the single unclaimed exact witness in a complete candidate list.
/// The caller still proves title, content, account and local ownership and
/// revalidates the winning ID transactionally. This never permits an upload.
pub fn reconciliation_candidate(
    candidates: &[MatchEvidence],
) -> Result<Option<usize>, &'static str> {
    if candidates.len() > MAX_RECONCILIATION_CANDIDATES {
        return Err("sync_recovery_evidence_limit");
    }
    let mut found = None;
    for (index, candidate) in candidates.iter().enumerate() {
        match candidate {
            MatchEvidence::NoMatch => {}
            MatchEvidence::ExactUnclaimed if found.is_none() => found = Some(index),
            MatchEvidence::ExactUnclaimed
            | MatchEvidence::ExactClaimed
            | MatchEvidence::Unreadable => {
                return Ok(None);
            }
        }
    }
    Ok(found)
}
