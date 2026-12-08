//! Read-only readiness outcome policy. The authenticated SDK owns provider
//! polling and its typed exceptions; this policy owns the outer wait budget
//! and the evidence required to accept a completed observation.
use serde::Deserialize;

// Allow the existing SDK to report its own source-processing timeout before
// the outer safety deadline. The Python boundary enforces this budget using
// a monotonic clock; the Rust helper performs no provider IO.
const WAIT_MS: u64 = 125_000;

#[derive(Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Readiness {
    Start {
        valid_source: bool,
    },
    Observed {
        same_source: bool,
        // None means an absent or non-boolean SDK field, never readiness.
        ready: Option<bool>,
        expired: bool,
    },
}

pub(super) fn decision(request: Readiness) -> String {
    match request {
        Readiness::Start { valid_source: true } => format!("wait|{WAIT_MS}\n"),
        Readiness::Start {
            valid_source: false,
        } => "invalid\n".into(),
        Readiness::Observed { expired: true, .. } => "timeout\n".into(),
        Readiness::Observed {
            same_source: true,
            ready: Some(true),
            ..
        } => "ready\n".into(),
        Readiness::Observed {
            same_source: true,
            ready: Some(false),
            ..
        } => "not_ready\n".into(),
        Readiness::Observed { .. } => "invalid\n".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_readiness_and_deadline() {
        assert_eq!(
            decision(Readiness::Start { valid_source: true }),
            "wait|125000\n"
        );
        assert_eq!(
            decision(Readiness::Start {
                valid_source: false
            }),
            "invalid\n"
        );
        for (same_source, ready, expired, expected) in [
            (true, Some(true), false, "ready\n"),
            (true, Some(false), false, "not_ready\n"),
            (false, Some(true), false, "invalid\n"),
            (true, None, false, "invalid\n"),
            (true, Some(true), true, "timeout\n"),
            (false, None, true, "timeout\n"),
        ] {
            assert_eq!(
                decision(Readiness::Observed {
                    same_source,
                    ready,
                    expired
                }),
                expected
            );
        }
    }
}
