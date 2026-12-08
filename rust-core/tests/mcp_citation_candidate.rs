#[path = "../src/mcp_citation_candidate.rs"]
mod candidate;

use serde_json::Value;

const FIXTURE: &str = include_str!("fixtures/mcp_citation_python_oracle.json");

#[test]
fn projected_heading_citations_and_refusals_match_the_python_mcp_oracle() {
    let cases: Vec<Value> = serde_json::from_str(FIXTURE).unwrap();
    for case in &cases {
        let expected = (!case["expected"].is_null()).then(|| case["expected"].clone());
        assert_eq!(candidate::project(case), expected, "{}", case["name"]);
    }
}

#[test]
fn oversized_provider_fields_and_oversized_trusted_proofs_defer_to_python() {
    let cases: Vec<Value> = serde_json::from_str(FIXTURE).unwrap();
    let original = &cases[0];
    for (field, value) in [
        ("answer", Value::String("x".repeat(32 * 1024 + 1))),
        (
            "references",
            Value::Array(vec![original["provider"]["references"][0].clone(); 65]),
        ),
    ] {
        let mut case = original.clone();
        case["provider"][field] = value;
        assert!(candidate::project(&case).is_none(), "{field}");
    }
    let mut case = original.clone();
    case["provider"]["references"][0]["cited_text"] = Value::String("x".repeat(8193));
    assert!(candidate::project(&case).is_none());
    let mut case = original.clone();
    let row = original["segments"]["SEG-001"]["rows"][0].clone();
    case["segments"]["SEG-001"]["rows"] = Value::Array(vec![row; 1025]);
    assert!(candidate::project(&case).is_none());
}

#[test]
fn expanded_output_and_ambiguous_json_numbers_defer_instead_of_returning_partial_results() {
    let cases: Vec<Value> = serde_json::from_str(FIXTURE).unwrap();
    let mut case = cases[0].clone();
    let mut reference = case["provider"]["references"][0].clone();
    let headings = reference["cited_text"].as_str().unwrap();
    reference["cited_text"] = Value::String(format!("{headings}\n{}", "x".repeat(4096)));
    case["provider"]["references"] = Value::Array(vec![reference; 40]);
    assert!(candidate::project(&case).is_none());

    let mut case = cases[0].clone();
    case["provider"]["references"][0]["citation_number"] =
        serde_json::from_str("18446744073709551616").unwrap();
    assert!(candidate::project(&case).is_none());
}

#[test]
fn absent_or_untrusted_passage_proofs_never_promote_message_ids() {
    let cases: Vec<Value> = serde_json::from_str(FIXTURE).unwrap();
    let good = cases
        .iter()
        .find(|v| v["name"] == "compact_exact_passage_with_python_whitespace")
        .unwrap();
    let mut source_only = good["expected"].clone();
    let entry = source_only["sources"][0].as_object_mut().unwrap();
    entry.remove("message_ids");
    entry.remove("conversation_id");

    let mut case = good.clone();
    case["segments"]["SEG-001"]["outbound"] = Value::Null;
    assert_eq!(candidate::project(&case), Some(source_only.clone()));
    let mut case = good.clone();
    case["segments"]["SEG-001"]["rows"][0]["passage"]["masked_body"] =
        Value::String("Generated words for an isolated test fixture only. Additional text.".into());
    assert_eq!(candidate::project(&case), Some(source_only));

    let mut case = good.clone();
    case["segments"]["SEG-001"]
        .as_object_mut()
        .unwrap()
        .remove("outbound");
    assert!(
        candidate::project(&case).is_none(),
        "projection unavailable"
    );
    for (key, value) in [
        ("revision", Value::from(999)),
        ("hex", Value::from("not-hex")),
        ("hex", Value::from("00".repeat(64 * 1024 + 1))),
    ] {
        let mut case = good.clone();
        case["segments"]["SEG-001"]["outbound"][key] = value;
        assert!(candidate::project(&case).is_none(), "{key}");
    }
}

#[test]
fn contradictory_heading_or_message_identity_defers_the_entire_projection() {
    let cases: Vec<Value> = serde_json::from_str(FIXTURE).unwrap();
    let original = &cases[0];
    // These are conflicting rows in a locally supplied proof, not merely
    // repeated provider references. No one of their IDs is safe to bless.
    for field in ["heading", "message_id"] {
        let mut case = original.clone();
        let rows = case["segments"]["SEG-001"]["rows"].as_array_mut().unwrap();
        rows[1][field] = rows[0][field].clone();
        assert!(
            candidate::project(&case).is_none(),
            "contradictory {field} produced a citation"
        );
    }
}

#[test]
#[ignore = "requires Python 3.12 Memory and MCP SDK dependencies"]
fn rust_projection_matches_citations_and_refusals_from_real_stdio_sdk() {
    use std::{env, path::Path, process::Command};

    let core = Path::new(env!("CARGO_MANIFEST_DIR"));
    let python = env::var_os("AI_MEMORY_MCP_CITATION_TEST_PYTHON")
        .expect("set AI_MEMORY_MCP_CITATION_TEST_PYTHON to a Python with SDK dependencies");
    let result = Command::new(python)
        .arg(core.join("tests/fixtures/mcp_citation_python_oracle.py"))
        .arg("--stdio-parity")
        .env("PYTHONPATH", core.parent().unwrap().join("src"))
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let cases: Vec<Value> = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(cases.len(), 7);
    for case in &cases {
        assert_eq!(
            candidate::project(case),
            Some(case["expected"].clone()),
            "{}",
            case["name"]
        );
    }
}

#[test]
fn invalid_archive_ids_and_inconsistent_heading_owner_defer_projection() {
    let cases: Vec<Value> = serde_json::from_str(FIXTURE).unwrap();
    let original = &cases[0];
    // A proof for a real structural heading may not substitute another
    // conversation ID or carry an unreviewed message ID into the result.
    for (field, value) in [
        ("conversation_id", "CG-0000000000000000"),
        ("message_id", "SYNTHETIC_PRIVATE_NON_STRUCTURAL_VALUE"),
    ] {
        let mut case = original.clone();
        case["segments"]["SEG-001"]["rows"][0][field] = Value::from(value);
        assert!(
            candidate::project(&case).is_none(),
            "unproven {field} produced a citation"
        );
    }
}

#[test]
fn digest_only_heading_projection_preserves_group_order_and_defers_ambiguous_proof() {
    let oracle: Vec<Value> = serde_json::from_str(FIXTURE).unwrap();
    let case = &oracle[0];
    let rows = case["segments"]["SEG-001"]["rows"].as_array().unwrap();
    let proof: Vec<_> = rows
        .iter()
        .enumerate()
        .map(|(index, row)| {
            serde_json::json!([
                format!("{index:064x}"),
                row["conversation_id"],
                row["message_id"],
                index
            ])
        })
        .collect();
    let quotes: Vec<_> = (0..rows.len())
        .rev()
        .map(|index| format!("{index:064x}"))
        .collect();
    let mut packet =
        serde_json::json!({"version":1,"segments":[proof],"references":[[0,quotes],null]});
    let expected = case["expected"]["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| serde_json::json!([row["conversation_id"], row["message_ids"]]))
        .collect::<Vec<_>>();
    assert_eq!(
        candidate::project_heading_digests(&packet),
        Some(serde_json::json!({"version":1,"groups":[expected,[]]}))
    );
    packet["segments"][0][1][0] = packet["segments"][0][0][0].clone();
    assert!(candidate::project_heading_digests(&packet).is_none());
}

#[test]
fn scoped_headings_require_all_selected_receipts_and_correct_source_slots() {
    let oracle: Vec<Value> = serde_json::from_str(FIXTURE).unwrap();
    let rows = oracle[0]["segments"]["SEG-001"]["rows"].as_array().unwrap();
    let witnesses = rows
        .iter()
        .enumerate()
        .map(|(i, row)| {
            serde_json::json!([
                format!("{i:064x}"),
                row["conversation_id"],
                row["message_id"],
                i
            ])
        })
        .collect::<Vec<_>>();
    let source = "a".repeat(64);
    let other_source = "b".repeat(64);
    let segment = "c".repeat(64);
    let other_segment = "d".repeat(64);
    let digest = format!("{:064x}", 0);
    let packet = serde_json::json!({
        "version":2,
        "segments":[[segment,witnesses]],
        "scope":[
            [source,source,segment,segment,false],
            [other_source,other_source,other_segment,other_segment,false],
        ],
        "references":[[0,[digest]]],
    });
    assert_eq!(
        candidate::project_scoped_headings(packet.clone()),
        Some(serde_json::json!({
            "version":1,
            "groups":[[[rows[0]["conversation_id"],[rows[0]["message_id"]]]]]
        }))
    );
    for (path, value) in [
        ("/scope/1/1", serde_json::json!("e".repeat(64))), // unreferenced selected receipt changed
        ("/scope/0/3", serde_json::json!(other_segment)),  // changed proof segment
        ("/scope/0/4", serde_json::json!(true)),           // stale cannot get message attribution
        ("/references/0/0", serde_json::json!(1)), // citation cannot use another source's proof
        ("/references/0/0", serde_json::json!(2)), // not in the selected scope
    ] {
        let mut tampered = packet.clone();
        *tampered.pointer_mut(path).unwrap() = value;
        assert!(
            candidate::project_scoped_headings(tampered).is_none(),
            "{path}"
        );
    }
}

#[test]
fn compact_body_witness_requires_linked_snapshot_unique_slice_and_boundary() {
    let oracle: Vec<Value> = serde_json::from_str(FIXTURE).unwrap();
    let row = &oracle[0]["segments"]["SEG-001"]["rows"][0];
    let snapshot = "a".repeat(64);
    let quote = "b".repeat(64);
    let heading = "c".repeat(64);
    let segment = "d".repeat(64);
    let receipt = "e".repeat(64);
    let packet = serde_json::json!({
        "version":3,
        "scope":[[receipt,receipt,segment,segment,false,snapshot,snapshot]],
        "segments":[[segment,[[heading,row["conversation_id"],row["message_id"],0]]]],
        "references":[[0,{
            "snapshot":snapshot,"quote":quote,"length":26,"words":4,
            "normalized_length":128,"snapshot_length":128,
            "matches":[[3,quote]],
            "candidates":[[heading,30,2,quote,[[16,70,"section"]]]]
        }]]
    });
    assert_eq!(
        candidate::project_scoped_headings(packet.clone()),
        Some(serde_json::json!({
            "version":1,
            "groups":[[[row["conversation_id"],[row["message_id"]]]]]
        }))
    );
    for (path, value) in [
        (
            "/references/0/1/snapshot",
            serde_json::json!("f".repeat(64)),
        ),
        (
            "/references/0/1/matches/0/1",
            serde_json::json!("f".repeat(64)),
        ),
        ("/references/0/1/candidates/0/2", serde_json::json!(25)),
        ("/references/0/1/candidates/0/4/0/1", serde_json::json!(127)),
    ] {
        let mut bad = packet.clone();
        *bad.pointer_mut(path).unwrap() = value;
        assert!(candidate::project_scoped_headings(bad).is_none(), "{path}");
    }
    let mut combined = packet.clone();
    combined["version"] = 5.into();
    combined["sync_health"] = serde_json::json!({"coverage":[[4096,4096]],"eligible":1});
    let result = candidate::project_scoped_headings(combined.clone()).unwrap();
    assert_eq!(result["sync_status"], "up_to_date");
    assert_eq!(result["groups"][0][0][1][0], row["message_id"]);
    combined["sync_health"] = serde_json::json!({"job":1});
    assert!(candidate::project_scoped_headings(combined).is_none());

    let mut not_at_boundary = packet;
    not_at_boundary["references"][0][1]["candidates"][0][4][0][2] = serde_json::json!("none");
    assert_eq!(
        candidate::project_scoped_headings(not_at_boundary),
        Some(serde_json::json!({"version":1,"groups":[[]]}))
    );
}

#[test]
fn health_metadata_is_pending_only_and_requires_a_real_witness() {
    let oracle: Vec<Value> = serde_json::from_str(FIXTURE).unwrap();
    let row = &oracle[0]["segments"]["SEG-001"]["rows"][0];
    let hash = "a".repeat(64);
    let segment = "b".repeat(64);
    let receipt = "c".repeat(64);
    let mut packet = serde_json::json!({
        "version":4,
        "scope":[[receipt,receipt,segment,segment,false]],
        "segments":[[segment,[[hash,row["conversation_id"],row["message_id"],0]]]],
        "references":[[0,[hash]]],
        "sync_health":{"job":1},
    });
    let valid = candidate::project_scoped_headings(packet.clone()).unwrap();
    assert_eq!(valid["sync_status"], "pending");
    for invalid in [
        serde_json::json!({"job":0}),
        serde_json::json!({"job":10}),
        serde_json::json!({"segment":[1,false,false,false]}),
        serde_json::json!({"segment":[0,true,false,false]}),
        serde_json::json!({"sync_status":"pending"}),
    ] {
        packet["sync_health"] = invalid;
        assert!(candidate::project_scoped_headings(packet.clone()).is_none());
    }
}

#[test]
fn coverage_health_requires_bounded_complete_non_overcounting_rows() {
    let oracle: Vec<Value> = serde_json::from_str(FIXTURE).unwrap();
    let row = &oracle[0]["segments"]["SEG-001"]["rows"][0];
    let hash = "a".repeat(64);
    let segment = "b".repeat(64);
    let receipt = "c".repeat(64);
    let mut packet = serde_json::json!({
        "version":4,
        "scope":[[receipt,receipt,segment,segment,false]],
        "segments":[[segment,[[hash,row["conversation_id"],row["message_id"],0]]]],
        "references":[[0,[hash]]],
        "sync_health":{"coverage":[[4096,4096],[7,7]],"eligible":1},
    });
    assert_eq!(
        candidate::project_scoped_headings(packet.clone()).unwrap()["sync_status"],
        "up_to_date"
    );
    packet["sync_health"]["coverage"][1][1] = 6.into();
    assert_eq!(
        candidate::project_scoped_headings(packet.clone()).unwrap()["sync_status"],
        "pending"
    );
    packet["sync_health"]["coverage"][1][1] = 8.into();
    assert!(candidate::project_scoped_headings(packet.clone()).is_none());
    packet["sync_health"]["coverage"] = serde_json::json!([[4095, 4095]]);
    assert!(candidate::project_scoped_headings(packet).is_none());
}
