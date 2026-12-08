//! Plan fresh and clean-open ordinary Markdown body membership. No IDs or writes.
//!
//! The SQLite owner supplies the exact pending arrival order and Python-equivalent
//! word counts, and retains the final rendered-size check, masking and transaction.

use crate::render::{Assignment, AssignmentPlan, PlanError, SegmentLimits, plan_assignments};
use std::collections::{HashMap, HashSet};
use std::ops::Range;

const MAX_PENDING: usize = 100_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PartitionMode {
    /// Owner verified ordinary Markdown, no retention/Docs and no staged plan.
    FreshOrdinaryMarkdown,
    /// Owner verifies one clean open segment, without retention/Docs or a staged plan.
    CleanOrdinaryMarkdown,
    UnsupportedOrUnknown,
}

#[derive(Clone, Copy)]
pub struct PartitionContext {
    pub mode: PartitionMode,
    /// Includes every segment row, even retired rows.
    pub existing_segment_rows: usize,
    pub existing_memberships: usize,
}

#[derive(Clone, Copy)]
pub struct PendingMessage {
    pub arrival_ordinal: u64,
    pub conversation_ordinal: u32,
    pub sequence: u64,
    pub body_words: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Part {
    /// Contiguous range of positions in the original slice, stored in this order.
    pub membership: Range<usize>,
    /// Original positions in render order within this part only.
    pub render_order: Vec<usize>,
    pub words: usize,
    pub sealed: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Partition {
    pub parts: Vec<Part>,
    /// Positions left unassigned when the archive reaches its source limit.
    pub deferred: Range<usize>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PartitionError {
    UnsupportedContext,
    InvalidInput,
    OversizedMessage,
}

pub fn plan_fresh_partition(
    context: PartitionContext,
    limits: SegmentLimits,
    pending: &[PendingMessage],
) -> Result<Partition, PartitionError> {
    if context.mode != PartitionMode::FreshOrdinaryMarkdown
        || context.existing_segment_rows != 0
        || context.existing_memberships != 0
    {
        return Err(PartitionError::UnsupportedContext);
    }
    if pending.len() > MAX_PENDING {
        return Err(PartitionError::InvalidInput);
    }
    let mut previous = 0;
    let mut sequences = HashSet::with_capacity(pending.len());
    let mut counts = Vec::with_capacity(pending.len());
    for message in pending {
        if message.arrival_ordinal <= previous
            || message.conversation_ordinal == 0
            || message.sequence == 0
            || !sequences.insert((message.conversation_ordinal, message.sequence))
        {
            return Err(PartitionError::InvalidInput);
        }
        previous = message.arrival_ordinal;
        counts.push(message.body_words);
    }
    let plan = plan_assignments(limits, 0, None, &counts).map_err(partition_error)?;
    Ok(Partition {
        parts: new_parts(pending, &plan, 0)?,
        deferred: plan.actions.len()..pending.len(),
    })
}

fn partition_error(error: PlanError) -> PartitionError {
    match error {
        PlanError::InvalidInput => PartitionError::InvalidInput,
        PlanError::OversizedMessage => PartitionError::OversizedMessage,
    }
}

fn new_parts(
    pending: &[PendingMessage],
    plan: &AssignmentPlan,
    mut start: usize,
) -> Result<Vec<Part>, PartitionError> {
    let end = plan.actions.len();
    let mut parts = Vec::new();
    for position in start.saturating_add(1)..end {
        if plan.actions[position] == Assignment::Open {
            parts.push(make_part(pending, start..position, true)?);
            start = position;
        }
    }
    if start < end {
        parts.push(make_part(pending, start..end, plan.seal_after_last)?);
    }
    Ok(parts)
}

fn make_part(
    pending: &[PendingMessage],
    membership: Range<usize>,
    sealed: bool,
) -> Result<Part, PartitionError> {
    let mut slots: HashMap<u32, Vec<usize>> = HashMap::new();
    for position in membership.clone() {
        slots
            .entry(pending[position].conversation_ordinal)
            .or_default()
            .push(position);
    }
    for positions in slots.values_mut() {
        positions.sort_unstable_by_key(|&position| std::cmp::Reverse(pending[position].sequence));
    }
    let mut render_order = Vec::with_capacity(membership.len());
    let mut words = 0;
    for position in membership.clone() {
        let item = pending[position];
        // The population loop inserted exactly one entry for every slot in
        // this same slice; each other conversation keeps its original slots.
        render_order.push(
            slots
                .get_mut(&item.conversation_ordinal)
                .and_then(Vec::pop)
                .ok_or(PartitionError::InvalidInput)?,
        );
        words += item.body_words;
    }
    Ok(Part {
        membership,
        render_order,
        words,
        sealed,
    })
}

#[derive(Debug, PartialEq, Eq)]
pub enum AppendSlot {
    /// Index in the caller's persisted open segment membership.
    Existing(usize),
    /// Index in the supplied pending-arrival slice.
    Pending(usize),
}
#[derive(Debug, PartialEq, Eq)]
pub struct ContinuedPart {
    /// Pending positions to append physically, in order. Never move old membership.
    pub append: Range<usize>,
    pub render_order: Vec<AppendSlot>,
    pub words: usize,
    pub sealed: bool,
}
#[derive(Debug, PartialEq, Eq)]
pub struct OpenPartition {
    pub continued: ContinuedPart,
    pub fresh: Vec<Part>,
    pub deferred: Range<usize>,
    /// A blocked new slot can still require sealing, even with no assignments.
    pub budget_exhausted: bool,
}

/// Preview exact body placement for a clean, already open ordinary segment.
/// The caller supplies its pinned membership order, active count including
/// the open segment, and unassigned rows in arrival order. This does not
/// approve archive mutation: dirty rows, rendered-size checks, revision
/// changes, masking, and immutable snapshots stay with the archive owner.
pub fn plan_open_partition(
    mode: PartitionMode,
    limits: SegmentLimits,
    active: usize,
    existing: &[PendingMessage],
    pending: &[PendingMessage],
) -> Result<OpenPartition, PartitionError> {
    if mode != PartitionMode::CleanOrdinaryMarkdown {
        return Err(PartitionError::UnsupportedContext);
    }
    let count = existing
        .len()
        .checked_add(pending.len())
        .filter(|&count| count <= MAX_PENDING)
        .ok_or(PartitionError::InvalidInput)?;
    let mut identities = HashSet::with_capacity(count);
    let mut sequences = HashSet::with_capacity(count);
    for message in existing.iter().chain(pending) {
        if message.arrival_ordinal == 0
            || message.conversation_ordinal == 0
            || message.sequence == 0
            || !identities.insert(message.arrival_ordinal)
            || !sequences.insert((message.conversation_ordinal, message.sequence))
        {
            return Err(PartitionError::InvalidInput);
        }
    }

    let words = existing
        .iter()
        .try_fold(0_usize, |sum, row| sum.checked_add(row.body_words))
        .ok_or(PartitionError::InvalidInput)?;
    let mut previous_arrival = 0;
    let mut counts = Vec::with_capacity(pending.len());
    for row in pending {
        if row.arrival_ordinal <= previous_arrival {
            return Err(PartitionError::InvalidInput);
        }
        previous_arrival = row.arrival_ordinal;
        counts.push(row.body_words);
    }

    let plan = plan_assignments(limits, active, Some(words), &counts).map_err(partition_error)?;
    let appended = plan
        .actions
        .iter()
        .take_while(|action| **action == Assignment::Append)
        .count();
    let opened_fresh = appended < plan.actions.len();
    let mut continued_members = Vec::with_capacity(existing.len() + appended);
    continued_members.extend_from_slice(existing);
    continued_members.extend_from_slice(&pending[..appended]);
    let continued = make_part(
        &continued_members,
        0..continued_members.len(),
        opened_fresh || plan.seal_after_last,
    )?;
    Ok(OpenPartition {
        continued: ContinuedPart {
            append: 0..appended,
            render_order: continued
                .render_order
                .into_iter()
                .map(|position| match position.checked_sub(existing.len()) {
                    None => AppendSlot::Existing(position),
                    Some(index) => AppendSlot::Pending(index),
                })
                .collect(),
            words: continued.words,
            sealed: continued.sealed,
        },
        fresh: new_parts(pending, &plan, appended)?,
        deferred: plan.actions.len()..pending.len(),
        budget_exhausted: plan.budget_exhausted,
    })
}
