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
    assert_eq!(cases.len(), 5);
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
