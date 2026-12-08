//! Ordinary plain sync phase selection. The host owns all effects and reports
//! only the typed outcome of the last action.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u64)]
enum Action {
    Start = 0,
    PrepareBuild = 1,
    ReconcileEnqueue = 2,
    DrainInitial = 3,
    MergeQuota = 4,
    MergeCapacity = 5,
    DrainAfterMerge = 6,
    BuildEnqueue = 7,
    DrainFinal = 8,
    Finish = 9,
    ReportQuotaFinish = 10,
    PrepareReport = 11,
}

impl Action {
    fn from_wire(value: u64) -> Option<Self> {
        Some(match value {
            0 => Self::Start,
            1 => Self::PrepareBuild,
            2 => Self::ReconcileEnqueue,
            3 => Self::DrainInitial,
            4 => Self::MergeQuota,
            5 => Self::MergeCapacity,
            6 => Self::DrainAfterMerge,
            7 => Self::BuildEnqueue,
            8 => Self::DrainFinal,
            9 => Self::Finish,
            10 => Self::ReportQuotaFinish,
            11 => Self::PrepareReport,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Outcome {
    Ok,
    Complete,
    Merge,
    Stopped,
}

impl Outcome {
    fn from_wire(value: u64) -> Option<Self> {
        Some(match value {
            0 => Self::Ok,
            1 => Self::Complete,
            2 => Self::Merge,
            3 => Self::Stopped,
            _ => return None,
        })
    }
}

const GROWTH_NEEDED: u64 = 1;
const COLD_PLAN_EXISTS: u64 = 2;
const INITIAL_LOCAL_PREP_NEEDED: u64 = 4;

fn step(last: Action, outcome: Outcome, flags: u64) -> Option<Action> {
    use Action::*;
    use Outcome::{Complete, Merge, Ok, Stopped};

    let allowed_flags = match last {
        Start => INITIAL_LOCAL_PREP_NEEDED,
        DrainInitial => GROWTH_NEEDED | COLD_PLAN_EXISTS,
        _ => 0,
    };
    if flags & !allowed_flags != 0 {
        return None;
    }

    Some(match (last, outcome) {
        (Start, Ok) if flags & INITIAL_LOCAL_PREP_NEEDED != 0 => PrepareBuild,
        (Start, Ok) => PrepareReport,
        (PrepareBuild | PrepareReport, Ok) => ReconcileEnqueue,
        (ReconcileEnqueue, Ok) => DrainInitial,
        (DrainInitial, Complete) if flags == GROWTH_NEEDED => MergeCapacity,
        (DrainInitial, Merge) if flags & COLD_PLAN_EXISTS == 0 => MergeQuota,
        (DrainInitial, Complete | Merge | Stopped) => Finish,
        (MergeQuota | MergeCapacity, Ok) => DrainAfterMerge,
        (DrainAfterMerge, Complete) => BuildEnqueue,
        (DrainAfterMerge, Merge | Stopped) => Finish,
        (BuildEnqueue, Ok) => DrainFinal,
        (DrainFinal, Merge) => ReportQuotaFinish,
        (DrainFinal, Complete | Stopped) => Finish,
        _ => return None,
    })
}

pub(super) fn step_wire(last: u64, outcome: u64, flags: u64) -> Option<u64> {
    let last = Action::from_wire(last)?;
    let outcome = Outcome::from_wire(outcome)?;
    step(last, outcome, flags).map(|next| next as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_cycle_wire_ordinary_and_capacity_paths() {
        assert_eq!(step_wire(0, 0, 4), Some(1));
        assert_eq!(step_wire(0, 0, 0), Some(11));
        for prepare in [1, 11] {
            assert_eq!(step_wire(prepare, 0, 0), Some(2));
        }
        assert_eq!(step_wire(2, 0, 0), Some(3));
        assert_eq!(step_wire(3, 1, 0), Some(9));
        assert_eq!(step_wire(3, 1, 1), Some(5));
        assert_eq!(step_wire(3, 1, 2), Some(9));
        assert_eq!(step_wire(3, 1, 3), Some(9));
        assert_eq!(step_wire(3, 2, 0), Some(4));
        assert_eq!(step_wire(3, 2, 2), Some(9));
    }

    #[test]
    fn sync_cycle_wire_one_merge_and_fail_closed() {
        for merge in [4, 5] {
            assert_eq!(step_wire(merge, 0, 0), Some(6));
        }
        assert_eq!(step_wire(6, 1, 0), Some(7));
        assert_eq!(step_wire(6, 2, 0), Some(9));
        assert_eq!(step_wire(7, 0, 0), Some(8));
        assert_eq!(step_wire(8, 1, 0), Some(9));
        assert_eq!(step_wire(8, 2, 0), Some(10));
        for drain in [3, 6, 8] {
            assert_eq!(step_wire(drain, 3, 0), Some(9));
            assert_eq!(step_wire(drain, 0, 0), None);
        }
        for last in [0, 1, 2, 4, 5, 7, 11] {
            assert_eq!(step_wire(last, 3, 0), None);
        }
        for terminal in [9, 10] {
            for outcome in 0..=3 {
                assert_eq!(step_wire(terminal, outcome, 0), None);
            }
        }
        assert_eq!(step_wire(12, 0, 0), None);
        assert_eq!(step_wire(3, 4, 0), None);
        assert_eq!(step_wire(0, 0, 1), None);
        assert_eq!(step_wire(0, 0, 2), None);
        assert_eq!(step_wire(0, 0, 8), None);
        assert_eq!(step_wire(3, 1, 4), None);
        assert_eq!(step_wire(6, 1, 1), None);
        assert_eq!(step_wire(8, 2, 2), None);
    }
}
