#![deny(unsafe_op_in_unsafe_fn)]

// The only public ABI is a unique versioned symbol name and scalar u64
// arguments/results. No caller memory, allocation, pointers, I/O or callbacks.
// Share the product policy with the installed subprocess. Only its pure
// timing functions are exposed through the scalar protocol.
#[allow(dead_code)]
#[path = "../../src/sync_queue.rs"]
mod sync_queue;

#[allow(dead_code)]
#[path = "../../src/sync_cleanup.rs"]
mod sync_cleanup;

const ABI: u64 = 0x4d45_4d49_4e56_0001;
const INVALID: u64 = u64::MAX;

// SAFETY: This fixed ABI symbol is unique to this dependency-free cdylib.
#[unsafe(no_mangle)]
pub extern "C" fn memory_inventory_abi_v1() -> u64 {
    ABI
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
