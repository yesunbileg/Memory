#![deny(unsafe_op_in_unsafe_fn)]

// Planner ABI uses versioned scalar ordinals. The receipt writer has a separate
// synchronous callback to the already locked SQLite owner; it does not retain it.
// Share the product policy with the installed subprocess. Only its pure
// timing functions are exposed through the scalar protocol.
#[allow(dead_code)]
#[path = "../../src/sync_queue.rs"]
mod sync_queue;

#[allow(dead_code)]
#[path = "../../src/sync_cleanup.rs"]
mod sync_cleanup;
#[path = "enqueue.rs"]
mod enqueue;
mod receipt_omission_writer;

#[path = "../../src/sync_cycle.rs"]
mod sync_cycle;

#[path = "../../src/sync_job.rs"]
mod sync_job;

#[path = "../../src/sync_readiness.rs"]
mod sync_readiness;

const ABI: u64 = 0x4d45_4d49_4e56_0001;
const INVALID: u64 = u64::MAX;

// SAFETY: This fixed ABI symbol is unique to this dependency-free cdylib.
#[unsafe(no_mangle)]
pub extern "C" fn memory_inventory_abi_v1() -> u64 {
    ABI
}

/// Next action for the ordinary plain sync cycle (v1).
///
/// No I/O, pointers, or retained state. Invalid ordinals, facts, and transitions
/// return the common INVALID sentinel rather than granting another effect.
#[unsafe(no_mangle)]
pub extern "C" fn memory_inventory_sync_cycle_v1(last: u64, outcome: u64, flags: u64) -> u64 {
    sync_cycle::step_wire(last, outcome, flags).unwrap_or(INVALID)
}

/// Entry action for an ordinary sync job (v1).
///
/// The low byte selects the action; bit 8 marks finalize uncertainty for a
/// sourced job. Invalid facts return INVALID. This does not perform any I/O.
#[unsafe(no_mangle)]
pub extern "C" fn memory_inventory_sync_job_v1(stage: u64, flags: u64) -> u64 {
    sync_job::route_wire(stage, flags).unwrap_or(INVALID)
}

#[test]
fn ordinary_sync_job_export_uses_common_invalid_sentinel() {
    let route = memory_inventory_sync_job_v1;
    assert_eq!(route(0, 0), 1);
    assert_eq!(route(3, 0), 2);
    assert_eq!(route(3, 1), 0x103);
    assert_eq!(route(7, 7), 0);
    assert_eq!(route(0, 2), INVALID);
    assert_eq!(route(1, 2), INVALID);
    assert_eq!(route(1, 4), INVALID);
    assert_eq!(route(0, 8), INVALID);
    assert_eq!(route(8, 0), INVALID);
}

/// Readiness disposition for one ordinary sync job (v1).
///
/// Flags carry confirmed registration or exact adoption, persisted ready stage,
/// and finalize uncertainty. Observation ordinals are absent (0), omitted (1),
/// present but not ready (2), and present ready (3). The low byte selects the
/// action; bit 8 requests the portable ready checkpoint only when waiting.
/// Invalid facts return INVALID. This function never grants a send.
#[unsafe(no_mangle)]
pub extern "C" fn memory_inventory_sync_readiness_v1(flags: u64, observed: u64) -> u64 {
    sync_readiness::route_wire(flags, observed).unwrap_or(INVALID)
}

#[test]
fn ordinary_sync_readiness_export_uses_common_invalid_sentinel() {
    let route = memory_inventory_sync_readiness_v1;
    assert_eq!(route(0, 0), 0);
    assert_eq!(route(3, 0), 1);
    assert_eq!(route(1, 0), 0x102);
    assert_eq!(route(7, 2), 2);
    assert_eq!(route(3, 3), 3);
    assert_eq!(route(3, 1), 4);
    assert_eq!(route(1, 3), INVALID);
    assert_eq!(route(2, 2), INVALID);
    assert_eq!(route(8, 0), INVALID);
    assert_eq!(route(3, u64::MAX), INVALID);
}

/// Exact equality-class ordinals for one complete, freshly observed inventory.
/// Zero is an invalid ID; equal nonzero ordinals denote exactly equal IDs.
/// Ten six-bit ordinals per word; the final four bits must be zero.
/// No provider IDs, pointers, allocation, I/O, or retained generation state.
#[unsafe(no_mangle)]
pub extern "C" fn memory_inventory_preflight_v1(
    count: u64, w0: u64, w1: u64, w2: u64, w3: u64, w4: u64,
) -> u64 {
    if count > 50 {
        return INVALID;
    }
    let mut seen = 0u64;
    let mut valid = true;
    for (chunk, mut word) in [w0, w1, w2, w3, w4].into_iter().enumerate() {
        for slot in 0..10 {
            let ordinal = word & 63;
            word >>= 6;
            if (chunk * 10 + slot) as u64 >= count {
                if ordinal != 0 {
                    return INVALID;
                }
                continue;
            }
            if ordinal > count {
                return INVALID;
            }
            if ordinal == 0 {
                valid = false;
                continue;
            }
            let bit = 1u64 << (ordinal - 1);
            if seen & bit != 0 {
                valid = false;
            }
            seen |= bit;
        }
        if word != 0 {
            return INVALID;
        }
    }
    if valid { 1 } else { 0 }
}

#[test]
fn preflight_checks_each_complete_generation_and_wire_bounds() {
    let check = |n, w| memory_inventory_preflight_v1(n, w, 0, 0, 0, 0);
    assert_eq!(check(0, 0), 1);
    assert_eq!(check(3, 1 | (2 << 6) | (3 << 12)), 1);
    assert_eq!(check(3, 1 | (2 << 6) | (1 << 12)), 0);
    assert_eq!(check(3, 1 | (2 << 6)), 0);
    assert_eq!(check(2, 1 | (3 << 6)), INVALID);
    assert_eq!(check(1, 1 | (1 << 6)), INVALID);
    assert_eq!(check(1, 1 | (1 << 60)), INVALID);
    assert_eq!(check(51, 0), INVALID);
    let mut words = [0u64; 5];
    for i in 0..50 {
        words[i / 10] |= ((i + 1) as u64) << ((i % 10) * 6);
    }
    assert_eq!(memory_inventory_preflight_v1(50, words[0], words[1], words[2], words[3], words[4]), 1);
    // Same length and different generation: the last ID now duplicates ID 1.
    words[4] = (words[4] & !(63 << 54)) | (1 << 54);
    assert_eq!(memory_inventory_preflight_v1(50, words[0], words[1], words[2], words[3], words[4]), 0);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Plan {
    missing: u64,
    unready: u64,
    ready: u64,
    remember_null: u64,
    remember_done: u64,
    remember_cleanup: u64,
    restore: u64,
}

fn plan(
    count: u64,
    present: u64,
    ready: u64,
    null: u64,
    done: u64,
    cleanup: u64,
    omission: u64,
) -> Option<Plan> {
    if !(1..=50).contains(&count) {
        return None;
    }
    let all = (1 << count) - 1;
    if (present | ready | null | done | cleanup | omission) & !all != 0
        || ready & !present != 0
        || (null & done) | (null & cleanup) | (done & cleanup) != 0
    {
        return None;
    }
    let missing = all & !present;
    Some(Plan {
        missing,
        unready: present & !ready,
        ready,
        remember_null: missing & null,
        remember_done: missing & done,
        remember_cleanup: missing & cleanup,
        restore: ready & omission,
    })
}

// SAFETY: This fixed ABI symbol is unique to this dependency-free cdylib.
// The procedure reads only scalar register values, and handles every u64
// representation without panics, side effects or unsafe operations.
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub extern "C" fn memory_inventory_plan_v1(
    index: u64,
    count: u64,
    present: u64,
    ready: u64,
    null: u64,
    done: u64,
    cleanup: u64,
    omission: u64,
) -> u64 {
    let Some(result) = plan(count, present, ready, null, done, cleanup, omission) else {
        return INVALID;
    };
    match index {
        0 => result.missing,
        1 => result.unready,
        2 => result.ready,
        3 => result.remember_null,
        4 => result.remember_done,
        5 => result.remember_cleanup,
        6 => result.restore,
        _ => INVALID,
    }
}

#[path = "../../src/sync_inventory_policy.rs"]
mod sync_inventory_policy;

/// Classify normalized inventory evidence and decide complete exact groups.
/// Inputs are ordinals only: no pointers, credential data, text, or writes.
#[unsafe(no_mangle)]
pub extern "C" fn memory_inventory_observations_v1(
    op: u64,
    count: u64,
    present: u64,
    ready: u64,
    undisclosed: u64,
    mismatch: u64,
    group: u64,
) -> u64 {
    if !(1..=50).contains(&count) {
        return INVALID;
    }
    let all = (1u64 << count) - 1;
    if present & !all != 0
        || (ready | undisclosed | mismatch) & !present != 0
        || undisclosed & mismatch != 0
        || group & !all != 0
        || (group != 0) != (op == 4)
    {
        return INVALID;
    }
    let mut masks = [0u64; 4];
    for index in 0..count {
        let bit = 1 << index;
        let readiness = (present & bit != 0).then_some(ready & bit != 0);
        let link = if mismatch & bit != 0 {
            2
        } else {
            u8::from(undisclosed & bit != 0)
        };
        let Some(observed) = sync_inventory_policy::observation(readiness, link) else {
            return INVALID;
        };
        masks[usize::from(observed.state)] |= bit;
        if observed.exact {
            masks[3] |= bit;
        }
    }
    match op {
        0..=3 => masks[op as usize],
        4 => u64::from(group & masks[3] == group),
        _ => INVALID,
    }
}

const HOLD: u64 = u64::MAX - 1;

/// Ordinary retained upload evidence, with all provider observations reduced
/// to their stable ordinal. Zero membership is an observed non-match, not an
/// absent provider list. No input bytes, allocation, addresses or I/O.
#[unsafe(no_mangle)]
pub extern "C" fn memory_inventory_recover_v1(
    count: u64,
    exact_unclaimed: u64,
    exact_claimed: u64,
    unreadable: u64,
) -> u64 {
    if count > 50 {
        return INVALID;
    }
    let all = (1u64 << count) - 1;
    if (exact_unclaimed | exact_claimed | unreadable) & !all != 0
        || (exact_unclaimed & exact_claimed) | ((exact_unclaimed | exact_claimed) & unreadable) != 0
    {
        return INVALID;
    }
    if exact_claimed | unreadable != 0 || !exact_unclaimed.is_power_of_two() {
        return HOLD;
    }
    u64::from(exact_unclaimed.trailing_zeros())
}

/// One bounded, stateless reconciliation session over full inventory ordinals.
/// Phase 0 returns the inspection mask; phase 1 requires a complete inspection
/// of that same mask and returns the existing retained-source receipt ordinal.
/// No caller memory, retained global state, identities, or provider operations.
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub extern "C" fn memory_inventory_reconcile_v1(
    phase: u64,
    count: u64,
    prior: u64,
    excluded: u64,
    title_matches: u64,
    inspected: u64,
    exact: u64,
    claimed: u64,
    unreadable: u64,
) -> u64 {
    if count > 50 {
        return INVALID;
    }
    let all = (1u64 << count) - 1;
    if (prior | excluded | title_matches) & !all != 0 {
        return INVALID;
    }
    let candidates = title_matches & !(prior | excluded);
    match phase {
        0 if (inspected | exact | claimed | unreadable) == 0 => candidates,
        1 if inspected == candidates && (exact | claimed | unreadable) & !inspected == 0 => {
            // Every other inspected ordinal is an explicit content non-match.
            // Reuse the existing exact/claimed/unreadable disjointness policy.
            memory_inventory_recover_v1(count, exact, claimed, unreadable)
        }
        _ => INVALID,
    }
}

#[test]
fn reconciliation_session_covers_complete_inventory_and_existing_evidence() {
    let title = 7 | (1u64 << 49);
    let mask = 4 | (1u64 << 49);
    let run = |phase, inspected, exact, claimed, unreadable| {
        memory_inventory_reconcile_v1(
            phase, 50, 1, 2, title, inspected, exact, claimed, unreadable,
        )
    };
    assert_eq!(run(0, 0, 0, 0, 0), mask);
    assert_eq!(run(1, mask, 4, 0, 0), 2);
    assert_eq!(run(1, mask, 1 << 49, 0, 0), 49);
    assert_eq!(run(1, mask, 0, 0, 0), HOLD);
    assert_eq!(run(1, mask, mask, 0, 0), HOLD);
    assert_eq!(run(1, mask, 4, 1 << 49, 0), HOLD);
    assert_eq!(run(1, mask, 4, 0, 1 << 49), HOLD);
    assert_eq!(run(1, 4, 4, 0, 0), INVALID);
    assert_eq!(run(1, mask | 1, 4, 0, 0), INVALID);
    assert_eq!(run(1, mask, 1, 0, 0), INVALID);
    assert_eq!(run(1, mask, 4, 4, 0), INVALID);
    assert_eq!(run(0, mask, 0, 0, 0), INVALID);
    assert_eq!(run(2, 0, 0, 0, 0), INVALID);
    assert_eq!(memory_inventory_reconcile_v1(0, 0, 0, 0, 0, 0, 0, 0, 0), 0);
    assert_eq!(memory_inventory_reconcile_v1(1, 0, 0, 0, 0, 0, 0, 0, 0), HOLD);
    assert_eq!(memory_inventory_reconcile_v1(0, 51, 0, 0, 0, 0, 0, 0, 0), INVALID);
    assert_eq!(memory_inventory_reconcile_v1(0, 50, 1 << 50, 0, 0, 0, 0, 0, 0), INVALID);
}

// Bit flags: registered=1, changed=2, explicit manual review=4, hold=8.
#[unsafe(no_mangle)]
pub extern "C" fn memory_inventory_dispatch_v1(
    stage: u64,
    now_bits: u64,
    deadline_bits: u64,
    flags: u64,
) -> u64 {
    use sync_queue::{Dispatch, Stage::*};
    let Ok(index) = usize::try_from(stage) else {
        return INVALID;
    };
    let Some(&stage) = [
        Pending, Blocked, Uploading, Uncertain, Registered, Processing, Ready, Cleanup,
    ]
    .get(index) else {
        return INVALID;
    };
    if flags > 15 {
        return INVALID;
    }
    let now = f64::from_bits(now_bits);
    let deadline = f64::from_bits(deadline_bits);
    if !deadline.is_finite() || deadline < 0.0 {
        return INVALID;
    }
    match sync_queue::dispatch(
        stage,
        now,
        if flags & 4 != 0 { now } else { deadline },
        flags & 1 != 0,
        flags & 2 != 0,
        flags & 8 != 0,
    ) {
        Ok(Dispatch::Skip | Dispatch::Deferred) => 0,
        Ok(_) => 1,
        Err(_) => INVALID,
    }
}

// The action and (if retrying) IEEE754 deadline are independent scalars.
// SQLite owns attempts, error code, and all mutations.
#[unsafe(no_mangle)]
pub extern "C" fn memory_inventory_journal_v1(
    selector: u64,
    disposition: u64,
    now_bits: u64,
    attempts: u64,
) -> u64 {
    if disposition == 0 && selector == 0 {
        return 0; // Explicit manual review consumes neither clock nor retry.
    }
    if !(1..=2).contains(&disposition) {
        return INVALID;
    }
    let Ok(attempts) = i64::try_from(attempts) else {
        return INVALID;
    };
    let Ok(next) = sync_queue::retry(f64::from_bits(now_bits), attempts) else {
        return INVALID;
    };
    match selector {
        0 => disposition,
        1 => next.next_attempt.to_bits(),
        _ => INVALID,
    }
}

/// Rank already ID-ordered ordinals, not jobs or provider identifiers.
#[unsafe(no_mangle)]
pub extern "C" fn memory_inventory_queue_rank_v1(
    selector: u64,
    count: u64,
    eligible: u64,
    recovery: u64,
    parent: u64,
) -> u64 {
    if count > 50 || selector > 2 {
        return INVALID;
    }
    let all = (1u64 << count) - 1;
    if (eligible | recovery | parent) & !all != 0 {
        return INVALID;
    }
    match selector {
        0 => eligible & recovery,
        1 => eligible & !recovery & parent,
        _ => eligible & !(recovery | parent),
    }
}

fn hold_graph(nodes: u64, roots: u64, edges: u64, words: [u64; 10]) -> Option<u64> {
    if !(1..=50).contains(&nodes) || edges > 50 || roots >> nodes != 0 {
        return None;
    }
    let mut children = [0u64; 50];
    for (chunk, mut packed) in words.into_iter().enumerate() {
        for slot in 0..5 {
            let edge = packed & 0xfff;
            packed >>= 12;
            if (chunk * 5 + slot) as u64 >= edges {
                if edge != 0 {
                    return None;
                }
                continue;
            }
            let from = edge & 63;
            let to = edge >> 6;
            if from >= nodes || to >= nodes {
                return None;
            }
            children[from as usize] |= 1u64 << to;
        }
        if packed != 0 {
            return None;
        }
    }
    let mut held = roots;
    let mut pending = roots;
    while pending != 0 {
        let from = pending.trailing_zeros() as usize;
        pending &= pending - 1;
        let newly_held = children[from] & !held;
        held |= newly_held;
        pending |= newly_held;
    }
    Some(held)
}

// A direction-preserving batch of up to fifty local ancestry edges. No
// pointers or provider data. Each word holds five 6+6-bit ordinal pairs.
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub extern "C" fn memory_inventory_holds_v1(
    nodes: u64,
    roots: u64,
    edges: u64,
    w0: u64,
    w1: u64,
    w2: u64,
    w3: u64,
    w4: u64,
    w5: u64,
    w6: u64,
    w7: u64,
    w8: u64,
    w9: u64,
) -> u64 {
    hold_graph(
        nodes,
        roots,
        edges,
        [w0, w1, w2, w3, w4, w5, w6, w7, w8, w9],
    )
    .unwrap_or(INVALID)
}

/// Determine whether exact ready observations qualify for bulk refresh.
/// Witness states: 0 not observed, 1 no retained omission, 2 omission exists.
#[unsafe(no_mangle)]
pub extern "C" fn memory_inventory_ready_gate_v1(
    count: u64,
    present: u64,
    ready: u64,
    witness: u64,
) -> u64 {
    if !(1..=50).contains(&count) || witness > 2 {
        return INVALID;
    }
    let all = (1u64 << count) - 1;
    if (present | ready) & !all != 0 || ready & !present != 0 {
        return INVALID;
    }
    if ready != all || witness == 2 {
        return 0;
    }
    if witness == 0 { 1 } else { 2 }
}

/// Selected mappings are already verified unready. Choose only local queue
/// applications (new cleanup marker / reopen exact completed row).
#[unsafe(no_mangle)]
pub extern "C" fn memory_inventory_unready_v1(
    selector: u64,
    count: u64,
    existing: u64,
    done: u64,
) -> u64 {
    if !(1..=50).contains(&count) {
        return INVALID;
    }
    let all = (1u64 << count) - 1;
    if existing & !all != 0 || done & !existing != 0 {
        return INVALID;
    }
    match selector {
        0 => all & !existing,
        1 => done,
        _ => INVALID,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_and_fences_omissions_and_recovery() {
        // 0 missing/unclassified, 1 missing/done, 2 missing/cleanup,
        // 3 present/unready, 4 present+ready with saved omission.
        let input = [5, 0b11000, 0b10000, 0b00001, 0b00010, 0b00100, 0b11010];
        let outputs = [7, 8, 16, 1, 2, 4, 16];
        for (selector, value) in outputs.into_iter().enumerate() {
            let [a, b, c, d, e, f, g] = input;
            assert_eq!(
                memory_inventory_plan_v1(selector as u64, a, b, c, d, e, f, g),
                value
            );
        }
    }

    #[test]
    fn malformed_or_unsupported_ordinals_are_not_receipts() {
        assert_eq!(memory_inventory_plan_v1(7, 1, 0, 0, 0, 0, 0, 0), INVALID);
        assert_eq!(memory_inventory_plan_v1(0, 0, 0, 0, 0, 0, 0, 0), INVALID);
        assert_eq!(memory_inventory_plan_v1(0, 51, 0, 0, 0, 0, 0, 0), INVALID);
        assert_eq!(memory_inventory_plan_v1(0, 1, 2, 2, 0, 0, 0, 0), INVALID);
        assert_eq!(memory_inventory_plan_v1(0, 1, 0, 1, 0, 0, 0, 0), INVALID);
        assert_eq!(memory_inventory_plan_v1(0, 1, 0, 0, 1, 1, 0, 0), INVALID);
    }

    #[test]
    fn retained_selection_requires_exact_unique_and_entirely_readable_evidence() {
        assert_eq!(memory_inventory_recover_v1(0, 0, 0, 0), HOLD);
        assert_eq!(memory_inventory_recover_v1(50, 1 << 49, 0, 0), 49);
        assert_eq!(memory_inventory_recover_v1(50, 1 << 50, 0, 0), INVALID);
        for count in 1..=8 {
            for encoded in 0..(1 << (count * 2)) {
                let (mut exact, mut claimed, mut unknown) = (0, 0, 0);
                let mut candidates = Vec::new();
                let mut hold = false;
                for index in 0..count {
                    match (encoded >> (index * 2)) & 3 {
                        1 => {
                            exact |= 1 << index;
                            candidates.push(index);
                        }
                        2 => {
                            claimed |= 1 << index;
                            hold = true;
                        }
                        3 => {
                            unknown |= 1 << index;
                            hold = true;
                        }
                        _ => (),
                    }
                }
                let expected = if !hold && candidates.len() == 1 {
                    candidates[0]
                } else {
                    HOLD
                };
                assert_eq!(
                    memory_inventory_recover_v1(count, exact, claimed, unknown),
                    expected
                );
            }
        }
        assert_eq!(memory_inventory_recover_v1(51, 0, 0, 0), INVALID);
        assert_eq!(memory_inventory_recover_v1(1, 1, 1, 0), INVALID);
    }

    #[test]
    fn live_dispatch_flags_and_failure_scalars_preserve_fences() {
        let now = 100.0_f64.to_bits();
        let later = 110.0_f64.to_bits();
        assert_eq!(memory_inventory_dispatch_v1(0, now, later, 2), 1);
        assert_eq!(memory_inventory_dispatch_v1(0, now, later, 3), 0);
        assert_eq!(memory_inventory_dispatch_v1(3, now, later, 2), 0);
        assert_eq!(memory_inventory_dispatch_v1(3, now, later, 4), 1);
        assert_eq!(memory_inventory_dispatch_v1(3, now, later, 12), 0);
        assert_eq!(memory_inventory_dispatch_v1(8, now, later, 0), INVALID);
        assert_eq!(
            memory_inventory_dispatch_v1(0, now, f64::NAN.to_bits(), 4),
            INVALID
        );
        assert_eq!(memory_inventory_journal_v1(0, 0, f64::NAN.to_bits(), 0), 0);
        assert_eq!(memory_inventory_journal_v1(0, 2, now, 4), 2);
        assert_eq!(
            memory_inventory_journal_v1(1, 1, now, 4),
            580.0_f64.to_bits()
        );
        assert_eq!(
            memory_inventory_journal_v1(1, 1, now, i64::MAX as u64),
            INVALID
        );
    }

    #[test]
    fn pure_order_preserves_id_ranks_within_scope_without_unholding() {
        let expected = [0b00010, 0b10000, 0b00100];
        let actual = [0, 1, 2]
            .map(|slot| memory_inventory_queue_rank_v1(slot, 5, 0b10110, 0b01011, 0b11010));
        assert_eq!(actual, expected);
        assert_eq!(memory_inventory_queue_rank_v1(0, 51, 0, 0, 0), INVALID);
        assert_eq!(memory_inventory_queue_rank_v1(0, 1, 0, 2, 0), INVALID);
    }

    #[test]
    fn hold_graph_matches_the_subprocess_policy_even_for_cycles() {
        const NAMES: [&str; 6] = [
            "SEG-001", "SEG-002", "SEG-003", "SEG-004", "SEG-005", "SEG-006",
        ];
        let mut state = 1u64;
        for _ in 0..2_048 {
            let mut words = [0u64; 10];
            let mut edges = Vec::new();
            for i in 0..30 {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                let from = ((state >> 29) % 6) as usize;
                let to = ((state >> 34) % 6) as usize;
                words[i / 5] |= ((from | (to << 6)) as u64) << ((i % 5) * 12);
                edges.push((NAMES[from], NAMES[to]));
            }
            let mask = (state >> 37) & 63;
            let roots: Vec<_> = (0..6)
                .filter(|i| mask & (1 << i) != 0)
                .map(|i| NAMES[i])
                .collect();
            let expected = sync_queue::hold_lineages(&roots, &edges).unwrap();
            let result = hold_graph(6, mask, edges.len() as u64, words).unwrap();
            for (i, name) in NAMES.iter().enumerate() {
                assert_eq!(result & (1u64 << i) != 0, expected.contains(name));
            }
        }
        assert!(hold_graph(50, 1u64 << 50, 0, [0; 10]).is_none());
        assert!(hold_graph(1, 1, 51, [0; 10]).is_none());
        let mut unused = [0u64; 10];
        unused[9] = 1;
        assert!(hold_graph(50, 1, 0, unused).is_none());
    }

    #[test]
    fn exact_ready_refresh_needs_a_fresh_no_omission_witness() {
        assert_eq!(memory_inventory_ready_gate_v1(3, 7, 7, 0), 1);
        assert_eq!(memory_inventory_ready_gate_v1(3, 7, 7, 1), 2);
        assert_eq!(memory_inventory_ready_gate_v1(3, 7, 7, 2), 0);
        assert_eq!(memory_inventory_ready_gate_v1(3, 7, 5, 1), 0);
        assert_eq!(memory_inventory_ready_gate_v1(3, 3, 3, 1), 0);
        assert_eq!(memory_inventory_ready_gate_v1(3, 3, 7, 1), INVALID);
        assert_eq!(memory_inventory_ready_gate_v1(51, 0, 0, 0), INVALID);
    }

    #[test]
    fn unready_does_not_reopen_anything_but_exact_done_rows() {
        assert_eq!(memory_inventory_unready_v1(0, 5, 0b01110, 0b00010), 0b10001);
        assert_eq!(memory_inventory_unready_v1(1, 5, 0b01110, 0b00010), 0b00010);
        assert_eq!(memory_inventory_unready_v1(1, 2, 0b01, 0b10), INVALID);
        assert_eq!(memory_inventory_unready_v1(0, 51, 0, 0), INVALID);
    }
}

/// Ordered Markdown-only predecessor decisions. One output bit per input
/// ordinal preserves input order. The owner revalidates ownership and deletes
/// only when the independent provider inventory proved presence.
#[unsafe(no_mangle)]
pub extern "C" fn memory_inventory_cleanup_v1(count: u64, owned: u64, replacement: u64) -> u64 {
    if !(1..=50).contains(&count) || (owned | replacement) >> count != 0 {
        return INVALID;
    }
    let mut detach = 0;
    for ordinal in 0..count {
        let bit = 1 << ordinal;
        if sync_cleanup::should_detach(owned & bit != 0, replacement & bit != 0) {
            detach |= bit;
        }
    }
    detach
}

// The entire bounded generation is passed on every call. Each input word
// contains six 10-bit row facts; each output word contains fifteen 4-bit
// decisions. No persistent receipt, provider ID, pointer or I/O.
// Facts: active(1), observation(2), job(3), saved omission(3), attested(1).
// Observation: absent=0, present-unready=1, ready=2.
// Job: none=0, done=1, cleanup=2, missing/remote_missing=3, other=4.
// Saved: none=0, null=1, done=2, cleanup=3, other=4.
fn reconciliation_action(fact: u64) -> Option<u64> {
    if fact >= 1024 {
        return None;
    }
    let active = fact & 1 != 0;
    let remote = (fact >> 1) & 3;
    let job = (fact >> 3) & 7;
    let saved = (fact >> 6) & 7;
    let attested = fact & 512 != 0;
    if remote > 2 || job > 4 || saved > 4 {
        return None;
    }
    if !active {
        return (fact == 0).then_some(0); // retired, no mutation
    }
    Some(match remote {
        0 => match job {
            0 => 9,  // capture null, mark missing
            1 => 10, // capture done, mark missing
            2 => 11, // capture cleanup, mark missing
            _ => 8,  // preserve saved omission, mark missing
        },
        1 => match job {
            0 => 6, // unready, insert cleanup if absent
            1 => 7, // unready, reopen exact done job
            _ => 5, // unready, preserve existing job
        },
        2 if attested && job == 3 && (1..=3).contains(&saved) => 1 + saved,
        2 => 1, // ready receipt only, no authorized recovery
        _ => return None,
    })
}

#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub extern "C" fn memory_inventory_established_plan_v1(
    selector: u64, count: u64,
    w0: u64, w1: u64, w2: u64, w3: u64, w4: u64,
    w5: u64, w6: u64, w7: u64, w8: u64,
) -> u64 {
    if count > 50 || selector > 3 {
        return INVALID;
    }
    let mut result = 0u64;
    for (word_index, mut word) in [w0,w1,w2,w3,w4,w5,w6,w7,w8].into_iter().enumerate() {
        for slot in 0..6 {
            let ordinal = (word_index * 6 + slot) as u64;
            let fact = word & 1023;
            word >>= 10;
            if ordinal >= count {
                if fact != 0 { return INVALID; }
                continue;
            }
            let Some(action) = reconciliation_action(fact) else { return INVALID; };
            if ordinal / 15 == selector {
                result |= action << (4 * (ordinal % 15));
            }
        }
        if word != 0 { return INVALID; }
    }
    result
}

#[test]
fn markdown_cleanup_ordinal_matches_shared_ordered_policy() {
    use sync_cleanup::{Predecessor, Step, plan};
    for owned in 0..64 {
        for replacement in 0..64 {
            let ids: Vec<String> = (0..6).map(|i| i.to_string()).collect();
            let predecessors: Vec<_> = ids
                .iter()
                .enumerate()
                .map(|(i, id)| Predecessor {
                    id,
                    owned: owned & (1 << i) != 0,
                    replacement: replacement & (1 << i) != 0,
                    present: i % 2 == 0,
                })
                .collect();
            let planned = plan(&predecessors, &[]).unwrap();
            let detach = memory_inventory_cleanup_v1(6, owned, replacement);
            let actual: Vec<_> = predecessors
                .iter()
                .enumerate()
                .filter_map(|(i, row)| {
                    (detach & (1 << i) != 0).then_some(if row.present {
                        Step::VerifyDeleteThenDetach(row.id)
                    } else {
                        Step::DetachAbsent(row.id)
                    })
                })
                .collect();
            assert_eq!(actual, planned);
        }
    }
    assert_eq!(memory_inventory_cleanup_v1(0, 0, 0), INVALID);
    assert_eq!(memory_inventory_cleanup_v1(51, 0, 0), INVALID);
    assert_eq!(memory_inventory_cleanup_v1(50, 1 << 50, 0), INVALID);
    assert_eq!(memory_inventory_cleanup_v1(50, 0, 1 << 50), INVALID);
}

/// Job-local predispatch policy. The scalar carries no archive or provider data.
#[unsafe(no_mangle)]
pub extern "C" fn memory_inventory_predispatch_v1(
    stage: u64,
    now_bits: u64,
    deadline_bits: u64,
    flags: u64,
) -> u64 {
    use sync_queue::{Predispatch, PredispatchFacts, Stage::*, predispatch};
    if stage > 10 || flags >> 10 != 0 {
        return INVALID;
    }
    let stage = [
        Pending, Blocked, Uploading, Uncertain, Registered, Processing, Ready, Cleanup, Missing,
        Done, Superseded,
    ][stage as usize];
    let flag = |bit: u32| flags & (1 << bit) != 0;
    match predispatch(PredispatchFacts {
        stage,
        now: f64::from_bits(now_bits),
        deadline: f64::from_bits(deadline_bits),
        local_only: flag(0),
        lineage_held: flag(1),
        report_cutover: flag(2),
        automatic: flag(3),
        automatic_review: flag(4),
        review_required: flag(5),
        uncertain_doc: flag(6),
        recoverable_doc: flag(7),
        registered: flag(8),
        snapshot_changed: flag(9),
    }) {
        Ok(Predispatch::Run) => 0,
        Ok(Predispatch::Defer) => 1,
        Ok(Predispatch::ReportLocalOnly) => 2,
        Ok(Predispatch::ReportCutover) => 3,
        Err(_) => INVALID,
    }
}

#[test]
fn predispatch_abi_holds_review_and_unsent_retry() {
    let check = |stage, flags| {
        memory_inventory_predispatch_v1(stage, 50.0_f64.to_bits(), 60.0_f64.to_bits(), flags)
    };
    assert_eq!(check(0, 1), 2);
    assert_eq!(check(1, 2 | 4), 3);
    assert_eq!(check(1, 2 | 4 | 1), 2);
    assert_eq!(check(1, 1 << 9), 0);
    assert_eq!(check(1, (1 << 8) | (1 << 9)), 1);
    assert_eq!(check(3, 1 << 9), 1);
    assert_eq!(check(3, (1 << 6) | (1 << 7)), 0);
    assert_eq!(check(3, (1 << 3) | (1 << 6) | (1 << 7)), 1);
    assert_eq!(check(4, (1 << 3) | (1 << 4) | (1 << 5)), 1);
    assert_eq!(check(8, 1 << 5), 1);
    assert_eq!(check(11, 0), INVALID);
    assert_eq!(check(0, 1 << 10), INVALID);
}
