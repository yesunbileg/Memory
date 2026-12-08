use memory_rust_catalog::detector::{Category, scan_explicit};
use serde_json::{Value, json};

#[test]
fn scoped_raw_credential_spans_match_production_python() {
    let oracle: Value =
        serde_json::from_str(include_str!("fixtures/legacy_password_python_oracle.json")).unwrap();
    for case in oracle.as_array().unwrap() {
        let input = case[1].as_str().unwrap();
        let result = scan_explicit(input).unwrap();
        assert!(result.requires_python_verification());
        for (name, category) in [
            ("command_password", Category::CommandPassword),
            ("pgpass", Category::Pgpass),
        ] {
            let spans: Vec<_> = result
                .candidates()
                .iter()
                .filter(|item| item.category() == category)
                .map(|item| {
                    let bounds = item.byte_range();
                    assert!(
                        input.is_char_boundary(bounds.start) && input.is_char_boundary(bounds.end)
                    );
                    [bounds.start, bounds.end]
                })
                .collect();
            assert_eq!(json!(spans), case[2][name], "{} / {name}", case[0]);
        }
    }
}
