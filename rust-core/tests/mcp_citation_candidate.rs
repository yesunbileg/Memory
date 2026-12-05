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
