//! Select a readiness action from confirmed registration and observation facts.
//! The caller owns all provider effects and durable journal writes.

const CONFIRMED_REGISTRATION: u64 = 1;
const PERSISTED_READY: u64 = 2;
const FINALIZE_UNCERTAIN: u64 = 4;
const PORTABLE_READY_CHECKPOINT: u64 = 0x100;

#[repr(u64)]
enum Action {
    NoRegistration = 0,
    ObserveRecordedReady = 1,
    WaitReady = 2,
    LinkReady = 3,
    RemoteMissing = 4,
}

pub(super) fn route_wire(flags: u64, observed: u64) -> Option<u64> {
    if flags & !(CONFIRMED_REGISTRATION | PERSISTED_READY | FINALIZE_UNCERTAIN) != 0 {
        return None;
    }
    let confirmed = flags & CONFIRMED_REGISTRATION != 0;
    let persisted_ready = flags & PERSISTED_READY != 0;

    use Action::*;
    let action = match (confirmed, persisted_ready, observed) {
        (false, _, 0) => NoRegistration,
        (true, false, 0) | (true, true, 2) => WaitReady,
        (true, true, 0) => ObserveRecordedReady,
        (true, true, 1) => RemoteMissing,
        (true, true, 3) => LinkReady,
        _ => return None,
    };
    let checkpoint = if matches!(action, WaitReady) && flags & FINALIZE_UNCERTAIN == 0 {
        PORTABLE_READY_CHECKPOINT
    } else {
        0
    };
    Some(action as u64 | checkpoint)
}

#[test]
fn readiness_decision_matrix_uses_exact_v1_ordinals() {
    const X: Option<u64> = None;
    let expected = [
        [Some(0), X, X, X, X],
        [Some(0x102), X, X, X, X],
        [Some(0), X, X, X, X],
        [Some(1), Some(4), Some(0x102), Some(3), X],
        [Some(0), X, X, X, X],
        [Some(2), X, X, X, X],
        [Some(0), X, X, X, X],
        [Some(1), Some(4), Some(2), Some(3), X],
    ];
    for (flags, outcomes) in expected.into_iter().enumerate() {
        for (observed, want) in outcomes.into_iter().enumerate() {
            assert_eq!(route_wire(flags as u64, observed as u64), want);
        }
    }
    assert_eq!(route_wire(3, u64::MAX), X);
    for unknown_bit in 3..64 {
        assert_eq!(route_wire(3 | (1 << unknown_bit), 0), X);
    }
}
