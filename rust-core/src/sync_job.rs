//! Ordinary sync job entry routing. The host supplies validated job facts and
//! owns snapshots, network effects, and all journal writes.

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Pending,
    Blocked,
    Uploading,
    Uncertain,
    Registered,
    Processing,
    Ready,
    Cleanup,
}

impl Stage {
    fn from_wire(value: u64) -> Option<Self> {
        Some(match value {
            0 => Self::Pending,
            1 => Self::Blocked,
            2 => Self::Uploading,
            3 => Self::Uncertain,
            4 => Self::Registered,
            5 => Self::Processing,
            6 => Self::Ready,
            7 => Self::Cleanup,
            _ => return None,
        })
    }
}

#[repr(u8)]
enum Action {
    CleanupOnly = 0,
    ValidateSnapshotThenFresh = 1,
    ValidateSnapshotThenObserveUncertain = 2,
    ValidateSnapshotExistingSourceNoSend = 3,
    CheckExistingRegistration = 4,
}

const HAS_SOURCE: u64 = 1;
const PHASE_FINALIZE_UNCERTAIN: u64 = 2;
const ADOPTED: u64 = 4;
const OUTPUT_FINALIZE_UNCERTAIN: u64 = 0x100;

struct Facts {
    stage: Stage,
    has_source: bool,
    finalize_uncertain: bool,
    adopted: bool,
}

impl Facts {
    fn from_wire(stage: u64, flags: u64) -> Option<Self> {
        if flags & !(HAS_SOURCE | PHASE_FINALIZE_UNCERTAIN | ADOPTED) != 0
            || flags & (HAS_SOURCE | ADOPTED) == ADOPTED
        {
            return None;
        }
        let stage = Stage::from_wire(stage)?;
        let has_source = flags & HAS_SOURCE != 0;
        let finalize_uncertain = flags & PHASE_FINALIZE_UNCERTAIN != 0;
        // A persisted finalize uncertainty proves a prior attempt. A stale
        // pending/blocked stage must not grant a fresh send without a source.
        if matches!(stage, Stage::Pending | Stage::Blocked) && !has_source && finalize_uncertain {
            return None;
        }
        Some(Self {
            stage,
            has_source,
            finalize_uncertain,
            adopted: flags & ADOPTED != 0,
        })
    }

    fn route(self) -> (Action, bool) {
        use Action::*;
        use Stage::*;

        let action = match (self.stage, self.has_source) {
            (Cleanup, _) => CleanupOnly,
            (Registered | Processing | Ready, _) => CheckExistingRegistration,
            (Pending | Blocked | Uploading | Uncertain, true) => {
                ValidateSnapshotExistingSourceNoSend
            }
            (Pending | Blocked, false) => ValidateSnapshotThenFresh,
            (Uploading | Uncertain, false) => ValidateSnapshotThenObserveUncertain,
        };
        let finalize_uncertain = self.stage != Cleanup
            && self.has_source
            && (self.finalize_uncertain
                || self.adopted
                || matches!(self.stage, Uploading | Uncertain | Ready));
        (action, finalize_uncertain)
    }
}

pub(super) fn route_wire(stage: u64, flags: u64) -> Option<u64> {
    let (action, finalize_uncertain) = Facts::from_wire(stage, flags)?.route();
    let indicator = if finalize_uncertain {
        OUTPUT_FINALIZE_UNCERTAIN
    } else {
        0
    };
    Some(u64::from(action as u8) | indicator)
}

#[cfg(test)]
mod tests {
    use super::route_wire;

    #[test]
    fn ordinary_job_wire_exact_stage_flag_matrix() {
        let expected = [
            [1, 3, -1, 0x103, -1, 0x103, -1, 0x103],
            [1, 3, -1, 0x103, -1, 0x103, -1, 0x103],
            [2, 0x103, 2, 0x103, -1, 0x103, -1, 0x103],
            [2, 0x103, 2, 0x103, -1, 0x103, -1, 0x103],
            [4, 4, 4, 0x104, -1, 0x104, -1, 0x104],
            [4, 4, 4, 0x104, -1, 0x104, -1, 0x104],
            [4, 0x104, 4, 0x104, -1, 0x104, -1, 0x104],
            [0, 0, 0, 0, -1, 0, -1, 0],
        ];
        for (stage, row) in expected.into_iter().enumerate() {
            for (flags, wire) in row.into_iter().enumerate() {
                let result = route_wire(stage as u64, flags as u64);
                assert_eq!(
                    result,
                    u64::try_from(wire).ok(),
                    "stage={stage}, flags={flags}"
                );
                if matches!(stage, 2 | 3) {
                    assert_ne!(result.map(|word| word & 0xff), Some(1));
                }
            }
        }

        assert_eq!(route_wire(8, 0), None);
        assert_eq!(route_wire(u64::MAX, 0), None);
        assert_eq!(route_wire(0, 8), None);
        assert_eq!(route_wire(7, 1 << 63), None);
    }
}
