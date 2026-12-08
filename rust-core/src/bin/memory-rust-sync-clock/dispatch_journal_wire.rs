// Ordinal state only: no provider details, archive path, or content.
use std::io::{Read, Write};

use memory_rust_catalog::sync_queue::{
    Dispatch, DrainContinuation, DrainOutcome, Predispatch, PredispatchFacts, ProcessingFailure,
    Stage, dispatch, drain_continuation, predispatch, processing_failure, retry,
};
use serde::Deserialize;
use serde_json::{Value, json};

const MAX_BYTES: usize = 512;

#[derive(Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Dispatch {
        version: u8,
        stage: u8,
        now_bits: u64,
        deadline_bits: u64,
        registered: bool,
        changed: bool,
        review: bool,
        hold: bool,
    },
    Predispatch {
        version: u8,
        stage: u8,
        now_bits: u64,
        deadline_bits: u64,
        local_only: bool,
        lineage_held: bool,
        report_cutover: bool,
        automatic: bool,
        automatic_review: bool,
        review_required: bool,
        uncertain_doc: bool,
        recoverable_doc: bool,
        registered: bool,
        snapshot_changed: bool,
    },
    ProcessingFailure {
        version: u8,
        has_source: bool,
        owned: bool,
        mapped: bool,
        processing: bool,
        finalize_uncertain: bool,
    },
    DrainContinuation {
        version: u8,
        outcome: u8,
        changed: bool,
        outbound_conflict: bool,
    },
    Failure {
        version: u8,
        disposition: u8,
        now_bits: u64,
        attempts: i64,
    },
}

fn plan(request: Request) -> Option<Value> {
    use Stage::*;
    match request {
        Request::Dispatch {
            version: 1,
            stage,
            now_bits,
            deadline_bits,
            registered,
            changed,
            review,
            hold,
        } => {
            let stage = *[
                Pending, Blocked, Uploading, Uncertain, Registered, Processing, Ready, Cleanup,
            ]
            .get(usize::from(stage))?;
            let now = f64::from_bits(now_bits);
            let deadline = f64::from_bits(deadline_bits);
            if !deadline.is_finite() || deadline < 0.0 {
                return None;
            }
            let status = dispatch(
                stage,
                now,
                if review { now } else { deadline },
                registered,
                changed,
                hold,
            )
            .ok()?;
            let action = match status {
                Dispatch::Skip | Dispatch::Deferred => "defer",
                _ => "run",
            };
            Some(json!({"version": 1, "action": action}))
        }
        Request::Predispatch {
            version: 1,
            stage,
            now_bits,
            deadline_bits,
            local_only,
            lineage_held,
            report_cutover,
            automatic,
            automatic_review,
            review_required,
            uncertain_doc,
            recoverable_doc,
            registered,
            snapshot_changed,
        } => {
            let stage = *[
                Pending, Blocked, Uploading, Uncertain, Registered, Processing, Ready, Cleanup,
                Missing, Done, Superseded,
            ]
            .get(usize::from(stage))?;
            let decision = predispatch(PredispatchFacts {
                stage,
                local_only,
                lineage_held,
                report_cutover,
                automatic,
                automatic_review,
                review_required,
                uncertain_doc,
                recoverable_doc,
                registered,
                snapshot_changed,
                now: f64::from_bits(now_bits),
                deadline: f64::from_bits(deadline_bits),
            })
            .ok()?;
            let action = match decision {
                Predispatch::Run => "run",
                Predispatch::Defer => "defer",
                Predispatch::ReportLocalOnly => "report_local_only",
                Predispatch::ReportCutover => "report_cutover",
            };
            Some(json!({"version": 1, "action": action}))
        }
        Request::ProcessingFailure {
            version: 1,
            has_source,
            owned,
            mapped,
            processing,
            finalize_uncertain,
        } => {
            let action =
                match processing_failure(has_source, owned, mapped, processing, finalize_uncertain)
                {
                    ProcessingFailure::Preserve => "preserve",
                    ProcessingFailure::HoldUncertain => "hold_uncertain",
                    ProcessingFailure::Cleanup => "cleanup",
                };
            Some(json!({"version": 1, "action": action}))
        }
        Request::DrainContinuation {
            version: 1,
            outcome,
            changed,
            outbound_conflict,
        } => {
            let outcome = *[
                DrainOutcome::Complete,
                DrainOutcome::Blocked,
                DrainOutcome::Merge,
                DrainOutcome::Hold,
                DrainOutcome::RetryStop,
            ]
            .get(usize::from(outcome))?;
            let action = match drain_continuation(outcome, changed, outbound_conflict) {
                DrainContinuation::Finish => "finish",
                DrainContinuation::DeferChanged => "defer_changed",
                DrainContinuation::RebuildChanged => "rebuild_changed",
            };
            Some(json!({"version": 1, "action": action}))
        }
        Request::Failure {
            version: 1,
            disposition,
            now_bits,
            attempts,
        } => {
            if disposition == 0 {
                // Required human reconciliation updates the observation without
                // consuming a retry or modifying the persisted provider stage.
                return Some(json!({"version": 1, "action": "review"}));
            }
            let action = match disposition {
                1 => "retry_continue",
                2 => "retry_stop",
                _ => return None,
            };
            let next = retry(f64::from_bits(now_bits), attempts).ok()?;
            Some(json!({
                "version": 1, "action": action, "attempts": next.attempts,
                "next_bits": next.next_attempt.to_bits(),
            }))
        }
        _ => None,
    }
}

pub(super) fn run(input: impl Read, mut output: impl Write) -> Option<()> {
    let mut bytes = Vec::new();
    input
        .take((MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_BYTES || bytes.iter().find(|c| !c.is_ascii_whitespace()) != Some(&b'{') {
        return None;
    }
    let receipt = plan(serde_json::from_slice(&bytes).ok()?)?;
    writeln!(output, "{receipt}").ok()?;
    output.flush().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_priority_prefers_holds_and_exact_unsent_dirty_bypass() {
        let receipt = |stage, registered, changed, review, hold| {
            plan(Request::Dispatch {
                version: 1,
                stage,
                now_bits: 10.0_f64.to_bits(),
                deadline_bits: 20.0_f64.to_bits(),
                registered,
                changed,
                review,
                hold,
            })
            .unwrap()["action"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        assert_eq!(receipt(0, false, true, false, false), "run");
        assert_eq!(receipt(0, true, true, false, false), "defer");
        assert_eq!(receipt(3, false, true, false, false), "defer");
        assert_eq!(receipt(3, false, false, true, false), "run");
        assert_eq!(receipt(3, false, false, true, true), "defer");
    }

    #[test]
    fn journal_does_not_consume_manual_review_and_caps_backoff() {
        for (disposition, expected) in [(0, "review"), (1, "retry_continue"), (2, "retry_stop")] {
            let reply = plan(Request::Failure {
                version: 1,
                disposition,
                now_bits: 1.25_f64.to_bits(),
                attempts: 70,
            })
            .unwrap();
            assert_eq!(reply["action"], expected);
            if disposition == 0 {
                assert!(reply.get("attempts").is_none());
                assert!(reply.get("next_bits").is_none());
            } else {
                assert_eq!(reply["attempts"], 71);
                assert_eq!(reply["next_bits"], 3601.25_f64.to_bits());
            }
        }
    }

    #[test]
    fn processing_failure_never_cleans_mapped_unowned_or_ambiguous_sources() {
        for mask in 0_u8..32 {
            let [has_source, owned, mapped, processing, finalize_uncertain] =
                [0, 1, 2, 3, 4].map(|bit| mask & (1 << bit) != 0);
            let expected = if has_source && owned && !mapped && processing {
                if finalize_uncertain {
                    "hold_uncertain"
                } else {
                    "cleanup"
                }
            } else {
                "preserve"
            };
            let request = json!({
                "phase": "processing_failure", "version": 1,
                "has_source": has_source, "owned": owned, "mapped": mapped,
                "processing": processing, "finalize_uncertain": finalize_uncertain,
            });
            let mut out = Vec::new();
            assert!(run(request.to_string().as_bytes(), &mut out).is_some());
            assert_eq!(
                serde_json::from_slice::<Value>(&out).unwrap(),
                json!({"version": 1, "action": expected})
            );
        }
        for raw in [
            br#"{"phase":"processing_failure","version":1,"has_source":true,"owned":true,"mapped":false,"processing":true}"#.as_slice(),
            br#"{"phase":"processing_failure","version":1,"has_source":true,"owned":1,"mapped":false,"processing":true,"finalize_uncertain":false}"#,
            br#"{"phase":"processing_failure","version":2,"has_source":true,"owned":true,"mapped":false,"processing":true,"finalize_uncertain":false}"#,
        ] {
            let mut out = Vec::new();
            assert!(run(raw, &mut out).is_none());
            assert!(out.is_empty());
        }
    }

    #[test]
    fn drain_continuation_preserves_batch_stop_and_revisits_only_once() {
        for outcome in 0_u8..5 {
            for changed in [false, true] {
                for conflict in [false, true] {
                    let expected = if !changed || conflict || outcome == 3 {
                        "finish"
                    } else if outcome == 2 || outcome == 4 {
                        "defer_changed"
                    } else {
                        "rebuild_changed"
                    };
                    let request = json!({
                        "phase": "drain_continuation", "version": 1,
                        "outcome": outcome, "changed": changed, "outbound_conflict": conflict,
                    });
                    let mut out = Vec::new();
                    assert!(run(request.to_string().as_bytes(), &mut out).is_some());
                    assert_eq!(
                        serde_json::from_slice::<Value>(&out).unwrap(),
                        json!({"version": 1, "action": expected})
                    );
                }
            }
        }
        for raw in [
            br#"{"phase":"drain_continuation","version":1,"outcome":5,"changed":true,"outbound_conflict":false}"#.as_slice(),
            br#"{"phase":"drain_continuation","version":1,"outcome":4,"changed":1,"outbound_conflict":false}"#,
            br#"{"phase":"drain_continuation","version":1,"outcome":4,"changed":true,"outbound_conflict":false,"extra":0}"#,
            br#"{"phase":"drain_continuation","version":2,"outcome":4,"changed":true,"outbound_conflict":false}"#,
        ] {
            let mut out = Vec::new();
            assert!(run(raw, &mut out).is_none());
            assert!(out.is_empty());
        }
    }

    #[test]
    fn invalid_or_oversized_requests_have_no_receipt() {
        for raw in [
            br#"[1,0]"#.as_slice(),
            br#"{"phase":"failure","version":1,"disposition":2,"now_bits":0,"attempts":0,"extra":0}"#,
            br#"{"phase":"failure","version":1,"disposition":2,"now_bits":0,"attempts":0,"attempts":1}"#,
            br#"{"phase":"failure","version":1,"disposition":9,"now_bits":0,"attempts":0}"#,
            br#"{"phase":"failure","version":1,"disposition":1,"now_bits":0,"attempts":9223372036854775807}"#,
            br#"{"phase":"failure","version":1,"disposition":1,"now_bits":9218868437227405312,"attempts":0}"#,
        ] {
            let mut out = Vec::new();
            assert!(run(raw, &mut out).is_none());
            assert!(out.is_empty());
        }
        let mut out = Vec::new();
        assert!(run(vec![b' '; MAX_BYTES + 1].as_slice(), &mut out).is_none());
        assert!(out.is_empty());
    }
}
