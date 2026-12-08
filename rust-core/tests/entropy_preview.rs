use memory_rust_catalog::detector::{MAX_INPUT_BYTES, ScanError, scan_entropy};
use serde_json::{Value, json};

#[test]
fn v3_entropy_rule_matches_python_with_explicit_threshold_indeterminacy() {
    let oracle: Value =
        serde_json::from_str(include_str!("fixtures/entropy_python_oracle.json")).unwrap();
    for row in oracle.as_array().unwrap() {
        let input = row[1].as_str().unwrap();
        let report = scan_entropy(input).unwrap();
        assert!(report.requires_python_verification());
        let bounds = |range: &std::ops::Range<usize>| {
            assert!(input.is_char_boundary(range.start) && input.is_char_boundary(range.end));
            json!([range.start, range.end])
        };
        let confirmed: Vec<_> = report.findings().iter().map(bounds).collect();
        let indeterminate: Vec<_> = report.indeterminate().iter().map(bounds).collect();
        assert_eq!(json!(indeterminate), row[3], "{}", row[0]);
        let expected = row[2].as_array().unwrap();
        assert!(
            confirmed.iter().all(|span| expected.contains(span)),
            "{} / unexpected finding",
            row[0]
        );
        assert!(
            expected
                .iter()
                .all(|span| confirmed.contains(span) || indeterminate.contains(span)),
            "{} / missing finding",
            row[0]
        );
    }
}

#[test]
fn entropy_view_cannot_authorize_large_inputs_or_an_empty_result() {
    assert_eq!(
        scan_entropy(&" ".repeat(MAX_INPUT_BYTES + 1)).unwrap_err(),
        ScanError::InputTooLarge
    );
    let empty = scan_entropy("non-secret synthetic text").unwrap();
    assert!(empty.findings().is_empty() && empty.requires_python_verification());
}

#[test]
fn excessive_result_counts_do_not_become_an_empty_advisory() {
    let text = "0123456789GHIJKL0123456789GHIJKL ".repeat(10_001);
    assert_eq!(
        scan_entropy(&text).unwrap_err(),
        ScanError::TooManyCandidates
    );
}
