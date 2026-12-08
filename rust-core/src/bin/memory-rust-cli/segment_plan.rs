//! Ordinal-only segment assignment and refresh planning for the existing archive owner.

use memory_rust_catalog::render::{Assignment, SegmentLimits, plan_assignments};
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};

const MAX_PACKET: u64 = 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    target_words: usize,
    max_words: usize,
    max_active: usize,
    active: usize,
    open_words: Option<usize>,
    pending_words: Vec<usize>,
}

// A separate envelope keeps the v1/v2 request contract strict. No archive
// IDs, hashes, content, paths or provider facts cross this planner boundary.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IncrementalRequest {
    version: u8,
    membership: Request,
    refresh_rows: Vec<RefreshFact>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RefreshFact {
    dirty: bool,
    open: bool,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Receipt {
    V1 {
        version: u8,
        open: Vec<bool>,
        seal_after_last: bool,
        budget_exhausted: bool,
    },
    V2 {
        version: u8,
        assigned: usize,
        starts: Vec<usize>,
        seal_after_last: bool,
        budget_exhausted: bool,
    },
    V3 {
        version: u8,
        assigned: usize,
        starts: Vec<usize>,
        seal_after_last: bool,
        budget_exhausted: bool,
        refresh_slots: Vec<usize>,
    },
}

fn incremental(r: IncrementalRequest) -> Result<Receipt, ()> {
    let m = r.membership;
    if r.version != 3
        || m.version != 2
        || m.pending_words.len() > 65_536
        || r.refresh_rows.len() != m.active
        || r.refresh_rows.iter().filter(|fact| fact.open).count()
            != (if m.open_words.is_some() { 1 } else { 0 })
    {
        return Err(());
    }
    let plan = plan_assignments(
        SegmentLimits {
            target_words: m.target_words,
            max_words: m.max_words,
            max_active: m.max_active,
        },
        m.active,
        m.open_words,
        &m.pending_words,
    )
    .map_err(|_| ())?;
    // Existing rows are in the owner's deterministic ID order. Refresh a
    // dirty row even when membership is blocked by the active-source budget.
    // A clean open row is refreshed only if an append actually touches it;
    // sealing alone does not change its revision. Newly allocated rows are
    // identified by the owner when it applies the planned membership cuts.
    let append_to_existing = plan.actions.first() == Some(&Assignment::Append);
    let refresh_slots = r
        .refresh_rows
        .iter()
        .enumerate()
        .filter_map(|(slot, fact)| {
            (fact.dirty || (fact.open && append_to_existing)).then_some(slot)
        })
        .collect();
    Ok(Receipt::V3 {
        version: 3,
        assigned: plan.actions.len(),
        starts: plan
            .actions
            .into_iter()
            .enumerate()
            .filter_map(|(slot, action)| (action == Assignment::Open).then_some(slot))
            .collect(),
        seal_after_last: plan.seal_after_last,
        budget_exhausted: plan.budget_exhausted,
        refresh_slots,
    })
}

fn decision(request: &[u8]) -> Result<Receipt, ()> {
    if let Ok(r) = serde_json::from_slice::<IncrementalRequest>(request) {
        return incremental(r);
    }
    let r: Request = serde_json::from_slice(request).map_err(|_| ())?;
    if !matches!(r.version, 1 | 2) || r.pending_words.len() > 65_536 {
        return Err(());
    }
    let plan = plan_assignments(
        SegmentLimits {
            target_words: r.target_words,
            max_words: r.max_words,
            max_active: r.max_active,
        },
        r.active,
        r.open_words,
        &r.pending_words,
    )
    .map_err(|_| ())?;
    Ok(if r.version == 1 {
        Receipt::V1 {
            version: 1,
            open: plan
                .actions
                .into_iter()
                .map(|a| a == Assignment::Open)
                .collect(),
            seal_after_last: plan.seal_after_last,
            budget_exhausted: plan.budget_exhausted,
        }
    } else {
        Receipt::V2 {
            version: 2,
            assigned: plan.actions.len(),
            starts: plan
                .actions
                .into_iter()
                .enumerate()
                .filter_map(|(slot, action)| (action == Assignment::Open).then_some(slot))
                .collect(),
            seal_after_last: plan.seal_after_last,
            budget_exhausted: plan.budget_exhausted,
        }
    })
}

pub fn serve() -> Result<(), ()> {
    let mut packet = Vec::new();
    io::stdin()
        .lock()
        .take(MAX_PACKET + 1)
        .read_to_end(&mut packet)
        .map_err(|_| ())?;
    if packet.len() as u64 > MAX_PACKET {
        return Err(());
    }
    let receipt = decision(&packet)?;
    let mut output = io::stdout().lock();
    serde_json::to_writer(&mut output, &receipt).map_err(|_| ())?;
    output.write_all(b"\n").map_err(|_| ())
}
