use memory_rust_catalog::{
    sync_batch::{BatchJob, Inventory, MAX_BATCH_JOBS, PlanEntry, plan},
    sync_queue::Stage,
    sync_recovery::{Action, Checkpoint, Registration, Remote, Revision, Snapshot},
};
use serde_json::Value;

fn row(id: i64, segment: &str, stage: Stage) -> BatchJob<'_> {
    BatchJob {
        id,
        segment,
        has_parent: false,
        stage,
        retry_at: 0.,
        snapshot: Snapshot::Verified,
        revision: Revision::Current,
        registration: Registration::None,
        remote: Remote::Unchecked,
        checkpoint: Checkpoint::Unmapped,
        has_pre_upload_inventory: false,
    }
}

fn stage(name: &str) -> Stage {
    match name {
        "pending" => Stage::Pending,
        "blocked" => Stage::Blocked,
        "uploading" => Stage::Uploading,
        "uncertain" => Stage::Uncertain,
        "registered" => Stage::Registered,
        "processing" => Stage::Processing,
        "ready" => Stage::Ready,
        "cleanup" => Stage::Cleanup,
        "done" => Stage::Done,
        "superseded" => Stage::Superseded,
        "missing" => Stage::Missing,
        _ => panic!("unknown fixture stage"),
    }
}

#[test]
fn matches_the_real_python_queue_order_and_omits_held_siblings() {
    let oracle: Value =
        serde_json::from_str(include_str!("sync_queue_python_oracle.json")).unwrap();
    let mut jobs: Vec<_> = oracle["queue"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row_data| BatchJob {
            has_parent: row_data[3].as_bool().unwrap(),
            // Queue ordering oracle has no revision field; its missing sibling
            // is historical, so model it as stale rather than a second current row.
            revision: if row_data[0].as_i64() == Some(3) {
                Revision::Stale
            } else {
                Revision::Current
            },
            ..row(
                row_data[0].as_i64().unwrap(),
                row_data[1].as_str().unwrap(),
                stage(row_data[2].as_str().unwrap()),
            )
        })
        .collect();
    jobs.reverse();
    for fixture in oracle["orders"].as_array().unwrap() {
        let scope = fixture["scope"]
            .as_array()
            .map(|rows| rows.iter().map(|r| r.as_str().unwrap()).collect::<Vec<_>>());
        let batch = plan(1000.25, Inventory::Complete, &jobs, scope.as_deref()).unwrap();
        let expected_ids: Vec<_> = fixture["ids"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r.as_i64().unwrap())
            .collect();
        assert_eq!(
            batch.ordered.iter().map(|r| r.id).collect::<Vec<_>>(),
            expected_ids
        );
        let held = if scope.as_ref().is_none_or(|s| s.contains(&"E")) {
            vec![3, 4]
        } else {
            vec![]
        };
        assert_eq!(batch.held_ids, held);
    }
}

#[test]
fn a_recovery_batch_preserves_the_common_clock_keeps_unknowns_and_reviews_stale_rows() {
    let batch = plan(
        10.,
        Inventory::Complete,
        &[
            BatchJob {
                has_pre_upload_inventory: true,
                remote: Remote::ConfirmedAbsent,
                ..row(7, "contradictory", Stage::Pending)
            },
            BatchJob {
                registration: Registration::Verified,
                remote: Remote::Ready,
                checkpoint: Checkpoint::MappedAndAttested,
                ..row(3, "retire", Stage::Cleanup)
            },
            BatchJob {
                retry_at: 20.,
                ..row(1, "retry", Stage::Uncertain)
            },
            BatchJob {
                has_parent: true,
                revision: Revision::Stale,
                retry_at: 20.,
                ..row(5, "stale", Stage::Pending)
            },
            row(11, "new", Stage::Pending),
        ],
        None,
    )
    .unwrap();
    assert_eq!(
        batch.ordered,
        [
            PlanEntry {
                id: 1,
                action: Action::Deferred { until: 20. }
            },
            PlanEntry {
                id: 3,
                action: Action::ReviewCleanup
            },
            PlanEntry {
                id: 5,
                action: Action::ReviewSuperseded
            },
            PlanEntry {
                id: 7,
                action: Action::HoldAmbiguous
            },
            PlanEntry {
                id: 11,
                action: Action::PrepareUnsent
            },
        ]
    );
    assert!(batch.held_ids.is_empty());
}

#[test]
fn a_batch_cannot_represent_a_truncated_inventory_or_malformed_rows() {
    use Inventory::{Complete, Partial};
    assert_eq!(
        plan(0., Partial, &[], None).unwrap_err(),
        "sync_batch_requires_complete_inventory"
    );
    assert_eq!(
        plan(f64::NAN, Complete, &[], None).unwrap_err(),
        "invalid_sync_clock"
    );
    assert_eq!(
        plan(
            0.,
            Complete,
            &[row(1, "s", Stage::Pending), row(1, "t", Stage::Missing)],
            None
        )
        .unwrap_err(),
        "invalid_sync_job_id"
    );
    assert_eq!(
        plan(0., Complete, &[row(0, "s", Stage::Pending)], None).unwrap_err(),
        "invalid_sync_job_id"
    );
    assert_eq!(
        plan(0., Complete, &[row(1, "", Stage::Pending)], None).unwrap_err(),
        "invalid_sync_segment"
    );
    let long_name = "s".repeat(129);
    assert_eq!(
        plan(0., Complete, &[row(1, &long_name, Stage::Pending)], None).unwrap_err(),
        "invalid_sync_segment"
    );
    assert_eq!(
        plan(
            0.,
            Complete,
            &[BatchJob {
                retry_at: f64::INFINITY,
                ..row(1, "s", Stage::Done)
            }],
            Some(&[])
        )
        .unwrap_err(),
        "invalid_sync_clock"
    );
    let jobs = vec![row(1, "s", Stage::Pending); MAX_BATCH_JOBS + 1];
    assert_eq!(
        plan(0., Complete, &jobs, None).unwrap_err(),
        "sync_batch_limit"
    );
    let scope = vec!["s"; MAX_BATCH_JOBS + 1];
    assert_eq!(
        plan(0., Complete, &[], Some(&scope)).unwrap_err(),
        "sync_batch_limit"
    );
}

#[test]
fn fake_python_provider_golden_restart_outcomes_are_safe_in_one_batch() {
    let oracle: Value =
        serde_json::from_str(include_str!("fixtures/sync_batch_python.json")).unwrap();
    let fixtures = oracle.as_array().unwrap();
    let mut jobs = fixtures
        .iter()
        .enumerate()
        .map(|(index, case)| BatchJob {
            remote: match case["remote"].as_str().unwrap() {
                "unchecked" => Remote::Unchecked,
                "processing" => Remote::Processing,
                "ready" => Remote::Ready,
                "absent" => Remote::ConfirmedAbsent,
                _ => panic!("unknown fixture remote state"),
            },
            registration: match case["registration"].as_str().unwrap() {
                "verified" => Registration::Verified,
                "unverified" => Registration::Unverified,
                "none" => Registration::None,
                _ => panic!("unknown fixture registration"),
            },
            checkpoint: match case["checkpoint"].as_str().unwrap() {
                "mapped" => Checkpoint::MappedAndAttested,
                "unmapped" => Checkpoint::Unmapped,
                _ => panic!("unknown fixture checkpoint"),
            },
            has_pre_upload_inventory: case["prior_inventory"].as_bool().unwrap(),
            snapshot: if case["snapshot_verified"] == true {
                Snapshot::Verified
            } else {
                Snapshot::Unchecked
            },
            revision: if case["revision_current"] == true {
                Revision::Current
            } else {
                Revision::Stale
            },
            ..row(
                index as i64 + 1,
                case["name"].as_str().unwrap(),
                stage(case["stage"].as_str().unwrap()),
            )
        })
        .collect::<Vec<_>>();
    jobs.reverse();
    let actual = plan(1000., Inventory::Complete, &jobs, None).unwrap();
    assert_eq!(actual.ordered.len() + actual.held_ids.len(), fixtures.len());
    for (index, fixture) in fixtures.iter().enumerate() {
        let id = index as i64 + 1;
        let after = fixture["python_stage_after"].as_str().unwrap();
        let operations: Vec<_> = fixture["python_operations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|operator| operator.as_str().unwrap())
            .collect();
        assert!(!operations.contains(&"upload"));
        let planned = actual.ordered.iter().find(|entry| entry.id == id);
        match fixture["name"].as_str().unwrap() {
            "reconcile_matching_registration" => {
                assert_eq!(planned.unwrap().action, Action::ReconcileFromSnapshot);
                assert_eq!((after, operations.as_slice()), ("done", &["ready"][..]));
            }
            "reconcile_without_exact_match" => {
                assert_eq!(planned.unwrap().action, Action::ReconcileFromSnapshot);
                assert_eq!((after, operations.as_slice()), ("uncertain", &[][..]));
            }
            "poll_known_registration" => {
                assert_eq!(planned.unwrap().action, Action::CheckReadiness);
                assert_eq!((after, operations.as_slice()), ("done", &["ready"][..]));
            }
            "record_after_ready_checkpoint_failure" => {
                assert_eq!(planned.unwrap().action, Action::RecordLocalPublication);
                assert_eq!((after, operations.as_slice()), ("done", &[][..]));
            }
            "resume_cleanup_with_ready_replacement" => {
                assert_eq!(planned.unwrap().action, Action::ReviewCleanup);
                assert_eq!((after, operations.as_slice()), ("done", &["delete"][..]));
            }
            "preserve_missing_hold" => {
                assert!(planned.is_none() && actual.held_ids.contains(&id));
                assert_eq!((after, operations.as_slice()), ("missing", &[][..]));
            }
            name => panic!("unrecognized golden case: {name}"),
        }
    }
}

#[test]
fn unresolved_old_attempt_holds_fresh_sibling_even_when_old_retry_is_not_due() {
    let old = BatchJob {
        retry_at: 30.,
        revision: Revision::Stale,
        has_pre_upload_inventory: true,
        ..row(1, "same-lineage", Stage::Uncertain)
    };
    let fresh = row(2, "same-lineage", Stage::Pending);
    let out = plan(10., Inventory::Complete, &[fresh, old], None).unwrap();
    assert!(out.ordered.contains(&PlanEntry {
        id: 1,
        action: Action::Deferred { until: 30. }
    }));
    assert!(out.ordered.contains(&PlanEntry {
        id: 2,
        action: Action::HoldAmbiguous
    }));
}

#[test]
fn two_current_rows_for_the_same_segment_are_not_a_coherent_inventory() {
    let jobs = [
        row(1, "same-lineage", Stage::Pending),
        row(2, "same-lineage", Stage::Pending),
    ];
    assert_eq!(
        plan(10., Inventory::Complete, &jobs, None).unwrap_err(),
        "incoherent_current_revision"
    );
}
