//! Plan only fresh, ordinary Markdown body membership. No IDs or writes.
//!
//! The SQLite owner supplies the exact pending arrival order and Python-equivalent
//! word counts, and retains the final rendered-size check, masking and transaction.

use crate::render::{Assignment, PlanError, SegmentLimits, plan_assignments};
use std::collections::{HashMap, HashSet};
use std::ops::Range;

const MAX_PENDING: usize = 100_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PartitionMode {
    /// Owner verified ordinary Markdown, no retention/Docs and no staged plan.
    FreshOrdinaryMarkdown,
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
    let plan = plan_assignments(limits, 0, None, &counts).map_err(|error| match error {
        PlanError::InvalidInput => PartitionError::InvalidInput,
        PlanError::OversizedMessage => PartitionError::OversizedMessage,
    })?;
    let end = plan.actions.len();
    let mut parts = Vec::new();
    let mut start = 0;
    for (position, action) in plan.actions.iter().enumerate() {
        if position > 0 && *action == Assignment::Open {
            parts.push(make_part(pending, start..position, true)?);
            start = position;
        }
    }
    if start < end {
        parts.push(make_part(pending, start..end, plan.seal_after_last)?);
    }
    Ok(Partition {
        parts,
        deferred: end..pending.len(),
    })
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
