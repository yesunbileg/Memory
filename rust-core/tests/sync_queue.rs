use memory_rust_catalog::sync_queue::{Dispatch, Job, Stage, dispatch, order, retry};

#[test]
fn queue_prioritizes_reconciliation_parent_replacements_and_stable_ids() {
    use Stage::*;
    let jobs = [
        Job {
            id: 8,
            segment: "A",
            stage: Pending,
            has_parent: false,
        },
        Job {
            id: 7,
            segment: "B",
            stage: Pending,
            has_parent: true,
        },
        Job {
            id: 9,
            segment: "C",
            stage: Uncertain,
            has_parent: false,
        },
        Job {
            id: 6,
            segment: "D",
            stage: Cleanup,
            has_parent: true,
        },
        Job {
            id: 4,
            segment: "E",
            stage: Processing,
            has_parent: false,
        },
        Job {
            id: 3,
            segment: "E",
            stage: Missing,
            has_parent: false,
        },
        Job {
            id: 2,
            segment: "F",
            stage: Done,
            has_parent: false,
        },
        Job {
            id: 1,
            segment: "G",
            stage: Superseded,
            has_parent: false,
        },
        Job {
            id: 10,
            segment: "H",
            stage: Blocked,
            has_parent: false,
        },
    ];
    assert_eq!(order(&jobs, None), [6, 9, 7, 8, 10]);
    assert_eq!(order(&jobs, Some(&["A", "E", "C"])), [9, 8]);
    assert!(order(&jobs, Some(&[])).is_empty());
}

#[test]
fn due_does_not_authorize_retrying_an_uncertain_create() {
    use Dispatch::*;
    use Stage::*;
    assert_eq!(
        dispatch(Uploading, 25., 25., false, false, false),
        Ok(ReconcileUncertain)
    );
    assert_eq!(
        dispatch(Uncertain, 25., 26., false, true, false),
        Ok(Deferred)
    );
    assert_eq!(
        dispatch(Uncertain, 26., 26., false, false, false),
        Ok(ReconcileUncertain)
    );
    assert_eq!(
        dispatch(Registered, 26., 26., true, false, false),
        Ok(ResumeExisting)
    );
    assert_eq!(
        dispatch(Cleanup, 26., 25., true, false, false),
        Ok(ResumeExisting)
    );
    assert_eq!(
        dispatch(Pending, 26., 27., false, true, false),
        Ok(ReviewPending)
    );
    assert_eq!(dispatch(Blocked, 26., 27., true, true, false), Ok(Deferred));
    assert_eq!(
        dispatch(Pending, 26., 25., true, false, false),
        Ok(ResumeExisting)
    );
    assert_eq!(dispatch(Ready, 26., 25., true, false, true), Ok(Skip));
    assert_eq!(dispatch(Missing, 26., 25., false, false, false), Ok(Skip));
    assert!(dispatch(Pending, f64::NAN, 0., false, false, false).is_err());
}

#[test]
fn retry_matches_python_capped_exponential_deadline() {
    for (previous, delay) in [
        (0, 30.),
        (1, 60.),
        (2, 120.),
        (6, 1920.),
        (7, 3600.),
        (8, 3600.),
        (500, 3600.),
    ] {
        let plan = retry(1_000.25, previous).unwrap();
        assert_eq!(plan.attempts, previous + 1);
        assert_eq!(plan.next_attempt, 1_000.25 + delay);
    }
    assert!(retry(0., -1).is_err());
    assert!(retry(0., i64::MAX).is_err());
    assert!(retry(f64::INFINITY, 2).is_err());
}

#[test]
fn replay_fixture_generated_by_python_sync_engine() {
    use Stage::*;
    use serde_json::Value;
    fn stage(name: &str) -> Stage {
        match name {
            "pending" => Pending,
            "blocked" => Blocked,
            "uploading" => Uploading,
            "uncertain" => Uncertain,
            "registered" => Registered,
            "processing" => Processing,
            "ready" => Ready,
            "cleanup" => Cleanup,
            "done" => Done,
            "superseded" => Superseded,
            "missing" => Missing,
            _ => panic!("unrecognized fixture stage"),
        }
    }
    let fixture: Value =
        serde_json::from_str(include_str!("sync_queue_python_oracle.json")).unwrap();
    let jobs: Vec<_> = fixture["queue"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| Job {
            id: row[0].as_i64().unwrap(),
            segment: row[1].as_str().unwrap(),
            stage: stage(row[2].as_str().unwrap()),
            has_parent: row[3].as_bool().unwrap(),
        })
        .collect();
    for case in fixture["orders"].as_array().unwrap() {
        let scope = case["scope"].as_array().map(|parts| {
            parts
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect::<Vec<_>>()
        });
        let expected: Vec<i64> = serde_json::from_value(case["ids"].clone()).unwrap();
        assert_eq!(order(&jobs, scope.as_deref()), expected);
    }
    for row in fixture["dispatches"].as_array().unwrap() {
        let proposed = dispatch(
            stage(row[0].as_str().unwrap()),
            row[1].as_f64().unwrap(),
            row[2].as_f64().unwrap(),
            row[3].as_bool().unwrap(),
            row[4].as_bool().unwrap(),
            false,
        )
        .unwrap();
        let actual = match proposed {
            Dispatch::Skip => "skip",
            Dispatch::Deferred => "defer",
            _ => "process",
        };
        assert_eq!(actual, row[5].as_str().unwrap(), "{row:?}");
    }
    for row in fixture["retries"].as_array().unwrap() {
        let proposed = retry(row[0].as_f64().unwrap(), row[1].as_i64().unwrap()).unwrap();
        assert_eq!(proposed.next_attempt, row[2].as_f64().unwrap(), "{row:?}");
        assert_eq!(proposed.attempts, row[3].as_i64().unwrap(), "{row:?}");
    }
}
