use memory_rust_catalog::sync_cleanup::{DriveLink, Hold, Predecessor, Step, plan};
use serde_json::{Value, json};

fn old(id: &str) -> Predecessor<'_> {
    Predecessor {
        id,
        present: true,
        owned: true,
        replacement: false,
    }
}

#[test]
fn preserves_predecessor_order_and_skips_protected_sources() {
    let mut missing = old("missing");
    missing.present = false;
    let mut foreign = old("foreign");
    foreign.owned = false;
    let mut replacement = old("replacement");
    replacement.replacement = true;
    assert_eq!(
        plan(
            &[
                old("second"),
                foreign,
                missing,
                old("first"),
                old("second"),
                replacement
            ],
            &[]
        ),
        Ok(vec![
            Step::VerifyDeleteThenDetach("second"),
            Step::DetachAbsent("missing"),
            Step::VerifyDeleteThenDetach("first")
        ])
    );
}

#[test]
fn only_explicit_matching_drive_identity_permits_removal() {
    let full = DriveLink {
        source_id: "new",
        expected_document_id: Some("doc"),
        observed_document_id: Some("doc"),
    };
    let omitted = DriveLink {
        source_id: "other-part",
        expected_document_id: Some("doc2"),
        observed_document_id: None,
    };
    let mismatch = DriveLink {
        observed_document_id: Some("someone-else"),
        ..full
    };
    let absent = Predecessor {
        present: false,
        ..old("previous")
    };
    assert_eq!(
        plan(&[old("previous")], &[full]),
        Ok(vec![Step::VerifyDeleteThenDetach("previous")])
    );
    assert_eq!(
        plan(&[old("previous")], &[full, omitted]),
        Err(Hold::UnverifiedReplacementLink)
    );
    assert_eq!(
        plan(&[old("previous")], &[mismatch]),
        Err(Hold::UnverifiedReplacementLink)
    );
    assert_eq!(
        plan(&[absent], &[full, omitted]),
        Ok(vec![Step::DetachAbsent("previous")])
    );
}

#[test]
fn contradictory_predecessor_or_link_evidence_never_partially_sends() {
    let on = old("previous");
    let off = Predecessor {
        present: false,
        ..on
    };
    assert_eq!(plan(&[on, off], &[]), Err(Hold::InvalidObservation));
    let one = DriveLink {
        source_id: "new",
        expected_document_id: Some("first"),
        observed_document_id: Some("first"),
    };
    let two = DriveLink {
        expected_document_id: Some("second"),
        observed_document_id: Some("second"),
        ..one
    };
    assert_eq!(plan(&[on], &[one, two]), Err(Hold::InvalidObservation));
}

#[test]
#[ignore = "requires Python environment with Memory dependencies"]
fn replay_production_cleanup_with_fake_provider() {
    use std::{path::Path, process::Command};

    let python = std::env::var_os("AI_MEMORY_SYNC_CLEANUP_TEST_PYTHON")
        .expect("set AI_MEMORY_SYNC_CLEANUP_TEST_PYTHON to Python with Memory test dependencies");
    let core = Path::new(env!("CARGO_MANIFEST_DIR"));
    let output = Command::new(python)
        .arg(core.join("tests/fixtures/sync_cleanup_oracle.py"))
        .env("PYTHONPATH", core.parent().unwrap().join("src"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let records: Value = serde_json::from_slice(&output.stdout).unwrap();
    let records = records.as_array().unwrap();
    assert_eq!(records.len(), 105);
    let mut held = 0;
    let mut deleted = 0;
    let mut detached = 0;
    for pair in records {
        let input = &pair[0];
        let expected = &pair[1];
        let inventory = input["inventory"].as_array().unwrap();
        let observe = |id: &str| inventory.iter().find(|entry| entry["id"] == id);
        let old = input["old"]
            .as_array()
            .unwrap()
            .iter()
            .map(|id| {
                let id = id.as_str().unwrap();
                Predecessor {
                    id,
                    owned: input["owned"].as_array().unwrap().iter().any(|s| s == id),
                    present: observe(id).is_some(),
                    replacement: input["replacement"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|s| s == id),
                }
            })
            .collect::<Vec<_>>();
        let links = input["links"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                let id = row[0].as_str().unwrap();
                DriveLink {
                    source_id: id,
                    expected_document_id: row[1].as_str(),
                    observed_document_id: observe(id).and_then(|v| v["drive_document_id"].as_str()),
                }
            })
            .collect::<Vec<_>>();
        let actual = match plan(&old, &links) {
            Ok(steps) => {
                let mut remote = Vec::new();
                let mut local = Vec::new();
                for step in steps {
                    match step {
                        Step::VerifyDeleteThenDetach(id) => {
                            remote.push(id);
                            local.push(id);
                            deleted += 1;
                        }
                        Step::DetachAbsent(id) => {
                            local.push(id);
                            detached += 1;
                        }
                    }
                }
                local.sort_unstable();
                json!({"reason":null,"deleted":remote,"unmapped":local,"stage":"done"})
            }
            Err(Hold::UnverifiedReplacementLink) => {
                held += 1;
                json!({"reason":"docs_web_link_uncertain","deleted":[],"unmapped":[],"stage":"cleanup"})
            }
            Err(Hold::InvalidObservation) => panic!("invalid fixture: {}", input["name"]),
        };
        assert_eq!(&actual, expected, "{}", input["name"]);
    }
    assert!(held > 0 && deleted > 0 && detached > 0);
}
