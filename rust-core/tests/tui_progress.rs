use memory_rust_catalog::tui_progress::render_progress;
use serde_json::{Value, json};

#[test]
fn python_view_goldens() {
    let cases: Value = serde_json::from_str(include_str!("fixtures/tui_progress.json")).unwrap();
    for case in cases.as_array().unwrap() {
        let result = render_progress(
            &case["activity"],
            case["compact"].as_bool().unwrap(),
            case["show_batch"].as_bool().unwrap(),
        );
        assert_eq!(
            json!(result.phase_label),
            case["phase_label"],
            "{}",
            case["name"]
        );
        assert_eq!(json!(result.metrics), case["metrics"], "{}", case["name"]);
    }
}

#[test]
fn only_validated_publication_telemetry_reaches_the_view() {
    let untrusted = json!({
       "phase":"some unknown phase", "segment_id":"\u{1b}[2J PRIVATE",
       "password":"synthetic secret", "answer":"synthetic transcript",
       "tasks_processed":true,"tasks_total":3, "upload_bytes_acknowledged": 120,
       "upload_seconds": "1", "docs_write_bytes_acknowledged": 120,
       "docs_write_seconds":0,
    });
    let result = render_progress(&untrusted, false, true);
    assert_eq!(result.phase_label, "NotebookLM sync явагдаж байна");
    assert!(result.metrics.is_empty());
}
