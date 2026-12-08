use std::{
    io::{ErrorKind, Write},
    process::{Command, Output, Stdio},
};

use serde_json::{Value, json};

fn run_wire(input: &[u8], extra: &[&str]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_memory-rust-sync-clock"))
        .arg("--plan-cleanup")
        .args(extra)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    if let Err(error) = child.stdin.take().unwrap().write_all(input) {
        assert_eq!(error.kind(), ErrorKind::BrokenPipe);
    }
    child.wait_with_output().unwrap()
}

fn request(predecessors: Vec<Value>, drive_links: Vec<Value>) -> Value {
    json!({"predecessors": predecessors, "drive_links": drive_links})
}

fn old(id: &str, present: bool, owned: bool, replacement: bool) -> Value {
    json!({"id": id, "present": present, "owned": owned, "replacement": replacement})
}

fn assert_answer(input: Value, expected: Value) {
    let output = run_wire(&serde_json::to_vec(&input).unwrap(), &[]);
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result, expected);
}

fn assert_rejected(input: &[u8], extra: &[&str]) {
    let output = run_wire(input, extra);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(output.stderr.is_empty());
}

#[test]
fn ordered_cleanup_receipt_is_exact() {
    assert_answer(
        request(
            vec![
                old("absent", false, true, false),
                old("protected", true, false, false),
                old("previous", true, true, false),
                old("previous", true, true, false),
                old("replacement", true, true, true),
            ],
            vec![json!({
                "source_id": "replacement",
                "expected_document_id": "exact",
                "observed_document_id": "exact"
            })],
        ),
        json!({"status":"ok","steps":[
            {"kind":"detach_absent","id":"absent"},
            {"kind":"verify_delete_then_detach","id":"previous"},
        ]}),
    );
}

#[test]
fn hold_never_contains_partial_detach_steps() {
    for link in [
        json!({"source_id":"new","expected_document_id":"doc"}),
        json!({"source_id":"new","expected_document_id":"doc","observed_document_id":null}),
        json!({"source_id":"new","expected_document_id":"doc","observed_document_id":"other"}),
    ] {
        assert_answer(
            request(
                vec![
                    old("absent", false, true, false),
                    old("old", true, true, false),
                ],
                vec![link],
            ),
            json!({"status":"hold","reason":"unverified_replacement_link"}),
        );
    }
    assert_answer(
        request(
            vec![
                old("same", false, true, false),
                old("same", true, true, false),
            ],
            vec![],
        ),
        json!({"status":"hold","reason":"invalid_observation"}),
    );
}

#[test]
fn rejects_malformed_ambiguous_and_extra_input() {
    for input in [
        r#"{"predecessors":[]}"#,
        r#"{"predecessors":[],"drive_links":[],"private":"x"}"#,
        r#"{"predecessors":[],"drive_links":[],"drive_links":[]}"#,
        r#"{"predecessors":[],"drive_links":[]} {}"#,
        r#"{"predecessors":[{"id":"","owned":true,"present":true,"replacement":false}],"drive_links":[]}"#,
        r#"{"predecessors":[{"id":"x","owned":true,"owned":false,"present":true,"replacement":false}],"drive_links":[]}"#,
        r#"{"predecessors":[{"id":"x\u0000","owned":true,"present":true,"replacement":false}],"drive_links":[]}"#,
        r#"{"predecessors":[{"id":"x","owned":1,"present":true,"replacement":false}],"drive_links":[]}"#,
        r#"{"predecessors":[["x",true,true,false]],"drive_links":[]}"#,
        r#"{"predecessors":[],"drive_links":[["x",null,null]]}"#,
        r#"{"predecessors":[],"drive_links":[{"source_id":"x","observed_document_id":17}]}"#,
        r#"{"predecessors":[],"drive_links":[{"source_id":"x","observed_document_id":null,"observed_document_id":null}]}"#,
        r#"[[], []]"#,
    ] {
        assert_rejected(input.as_bytes(), &[]);
    }
    assert_rejected(b"\xff", &[]);
    assert_rejected(b"{}", &["extra"]);
}

#[test]
fn enforces_byte_id_and_record_bounds() {
    let input = request(vec![old(&"é".repeat(129), true, true, false)], vec![]);
    assert_rejected(&serde_json::to_vec(&input).unwrap(), &[]);
    let input = request(vec![old("x", true, true, false); 1025], vec![]);
    assert_rejected(&serde_json::to_vec(&input).unwrap(), &[]);
    let input = request(vec![], vec![json!({"source_id":"new"}); 1025]);
    assert_rejected(&serde_json::to_vec(&input).unwrap(), &[]);
    let mut bytes = serde_json::to_vec(&request(vec![], vec![])).unwrap();
    bytes.resize(1024 * 1024 + 1, b' ');
    assert_rejected(&bytes, &[]);
}
