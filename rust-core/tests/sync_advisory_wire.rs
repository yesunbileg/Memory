use serde_json::{Value, json};
use std::io::Write;
use std::process::{Command, Output, Stdio};

fn request() -> Value {
    json!({
        "version": 1, "mode": "automatic", "now": 1000.0, "archive": "readable",
        "local_status": "pending", "unassigned_messages": 1, "pending_conversations": 1,
        "pending_jobs": 0, "eligible_sources": 0, "recovery": "none", "import_failures": 2,
        "binding": "bound", "opted_in": true, "auto_due": 0.0, "manual_due": "unknown",
        "notebook_access": "unknown", "docs_access": "not_needed",
    })
}

fn wire(bytes: &[u8], args: &[&str]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_memory-rust-sync-advisory"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _ = child.stdin.take().unwrap().write_all(bytes);
    child.wait_with_output().unwrap()
}

fn advisory(request: Value) -> Value {
    let result = wire(request.to_string().as_bytes(), &[]);
    assert!(result.status.success(), "{:?}", result.stderr);
    assert!(result.stderr.is_empty());
    serde_json::from_slice(&result.stdout).unwrap()
}

fn rejected(bytes: &[u8], args: &[&str], expected: &str) {
    let result = wire(bytes, args);
    assert_eq!(result.status.code(), Some(2));
    assert!(result.stdout.is_empty());
    assert_eq!(
        serde_json::from_slice::<Value>(&result.stderr).unwrap(),
        json!({"version":1,"error":expected})
    );
    assert_eq!(result.stderr.iter().filter(|&&b| b == b'\n').count(), 1);
}

#[test]
fn pending_local_backlog_is_not_provider_authorization() {
    assert_eq!(
        advisory(request()),
        json!({
            "version":1, "advisory_only":true, "action":"unknown", "reason":"notebook_access_unknown",
            "local_need":"pending", "next_at":null, "eligible_sources":0, "import_failures":2,
        })
    );
}

#[test]
fn dispositions_preserve_scope_and_local_evidence() {
    let mut value = request();
    value["auto_due"] = json!(1040);
    let result = advisory(value.clone());
    assert_eq!(result["action"], "no_op");
    assert_eq!(result["reason"], "retry_later");
    assert_eq!(result["next_at"], 1040.0);
    value["opted_in"] = json!(false);
    assert_eq!(advisory(value.clone())["reason"], "not_opted_in");
    value["opted_in"] = json!(true);
    value["auto_due"] = Value::Null;
    value["pending_jobs"] = json!(1);
    value["unassigned_messages"] = json!(0);
    value["recovery"] = json!("missing_only");
    let result = advisory(value.clone());
    assert_eq!(result["action"], "reconcile");
    assert_eq!(result["reason"], "missing_hold");
    value["archive"] = json!("busy");
    assert_eq!(advisory(value)["eligible_sources"], Value::Null);
}

#[test]
fn malformed_or_untrusted_fields_are_not_echoed_or_accepted() {
    let raw = request().to_string();
    let duplicate = raw.replacen(
        r#""opted_in":true"#,
        r#""opted_in":false,"opted_in":true"#,
        1,
    );
    rejected(duplicate.as_bytes(), &[], "invalid_request");
    rejected(
        raw.as_bytes(),
        &["/private/not-a-wire-argument"],
        "invalid_arguments",
    );
    rejected(b"{\"sentinel-private-chat\"::}", &[], "invalid_request");
    rejected(format!("{raw} {raw}").as_bytes(), &[], "invalid_request");
    rejected(&[b' '; 4097], &[], "request_too_large");
    let mut value = request();
    value["secret_path"] = json!("/private/restricted");
    rejected(value.to_string().as_bytes(), &[], "invalid_request");
    let mut value = request();
    value["version"] = json!(2);
    rejected(value.to_string().as_bytes(), &[], "unsupported_version");
    let mut value = request();
    value["notebook_access"] = json!("verified");
    rejected(value.to_string().as_bytes(), &[], "untrusted_access_claim");
    value["notebook_access"] = json!("unknown");
    value["docs_access"] = json!("verified");
    rejected(value.to_string().as_bytes(), &[], "untrusted_access_claim");
    value["docs_access"] = json!("not_needed");
    value["now"] = json!(-1);
    rejected(value.to_string().as_bytes(), &[], "invalid_sync_clock");
    value["now"] = json!(1000);
    value["local_status"] = json!("up_to_date");
    rejected(value.to_string().as_bytes(), &[], "inconsistent_sync_facts");
}

#[test]
fn exact_request_limit_accepts_whitespace_but_a_hidden_extra_byte_fails() {
    let mut request = request().to_string().into_bytes();
    request.resize(4096, b' ');
    let result = wire(&request, &[]);
    assert!(result.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&result.stdout).unwrap()["local_need"],
        "pending"
    );
    request.push(b' ');
    rejected(&request, &[], "request_too_large");
}

#[test]
fn retry_mode_preserves_float_bits_and_refuses_nonarithmetic_input() {
    let mode = &["--retry-receipt"];
    let now = 1_756_303_408.193_887_f64;
    for (attempts, delay) in [(0, 30.0), (6, 1920.0), (7, 3600.0), (35, 3600.0)] {
        let request = json!({"version":1,"now_bits":now.to_bits(),"attempts":attempts});
        let result = wire(request.to_string().as_bytes(), mode);
        assert!(result.status.success());
        assert!(result.stderr.is_empty());
        assert_eq!(
            serde_json::from_slice::<Value>(&result.stdout).unwrap(),
            json!({"version":1,"attempts":attempts+1,"next_bits":(now+delay).to_bits()})
        );
    }
    for (bits, attempts, error) in [
        (f64::NAN.to_bits(), 1, "invalid_sync_clock"),
        (now.to_bits(), -1, "invalid_sync_attempts"),
        (now.to_bits(), i64::MAX, "invalid_sync_attempts"),
    ] {
        let input = json!({"version":1,"now_bits":bits,"attempts":attempts});
        rejected(input.to_string().as_bytes(), mode, error);
    }
    rejected(
        br#"{"version":1,"now_bits":0,"attempts":2,"attempts":3}"#,
        mode,
        "invalid_request",
    );
    rejected(
        br#"{"version":1,"now_bits":0,"attempts":2,"secret":"PRIVATE"}"#,
        mode,
        "invalid_request",
    );
}

#[test]
fn manual_access_gate_preserves_only_a_coherent_pending_local_retry() {
    let mut value = request();
    value["mode"] = json!("manual");
    value["auto_due"] = json!(9999);
    value["manual_due"] = json!(1040);
    value["pending_jobs"] = json!(1);
    value["unassigned_messages"] = json!(0);
    let result = advisory(value.clone());
    assert_eq!(result["action"], "unknown");
    assert_eq!(result["reason"], "notebook_access_unknown");
    assert_eq!(result["local_need"], "pending");
    assert_eq!(result["next_at"], 1040.0);

    value["unassigned_messages"] = json!(1);
    assert!(advisory(value.clone())["next_at"].is_null());
    value["unassigned_messages"] = json!(0);
    value["pending_jobs"] = json!(0);
    assert!(advisory(value.clone())["next_at"].is_null());
    value["pending_jobs"] = json!(1);
    value["manual_due"] = json!(1000);
    assert!(advisory(value)["next_at"].is_null());
}

#[test]
fn publication_hold_is_transitive_bounded_and_provider_free() {
    let result = wire(
        br#"{"version":1,"roots":["SEG-001"],"edges":[
            ["SEG-003","SEG-001"],["SEG-001","SEG-002"],["SEG-002","SEG-003"],
            ["SEG-004","SEG-005"]]}"#,
        &["--upload-holds"],
    );
    assert!(result.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&result.stdout).unwrap(),
        json!({"version":1,"held":["SEG-001", "SEG-002", "SEG-003"]})
    );
    rejected(
        br#"{"version":1,"roots":["private-text"],"edges":[]}"#,
        &["--upload-holds"],
        "invalid_sync_segment",
    );
    rejected(
        br#"{"version":1,"roots":["SEG-001"],"edges":[],"roots":[]}"#,
        &["--upload-holds"],
        "invalid_request",
    );
    rejected(
        json!({"version":1,"roots":["SEG-001"],"edges":vec![["SEG-001","SEG-002"];2049]})
            .to_string()
            .as_bytes(),
        &["--upload-holds"],
        "sync_hold_limit",
    );
}

#[test]
fn uncertain_recovery_receipt_requires_one_exact_unclaimed_candidate() {
    for (evidence, expected) in [
        (vec![0, 1, 0], json!(1)),
        (vec![1, 1], Value::Null),
        (vec![1, 2], Value::Null),
        (vec![1, 3], Value::Null),
        (vec![0], Value::Null),
    ] {
        let response = wire(
            json!({"version":1,"evidence":evidence})
                .to_string()
                .as_bytes(),
            &["--reconcile-receipt"],
        );
        assert!(response.status.success());
        assert_eq!(
            serde_json::from_slice::<Value>(&response.stdout).unwrap(),
            json!({"version":1,"candidate":expected})
        );
    }
    rejected(
        br#"{"version":1,"evidence":["source-id"]}"#,
        &["--reconcile-receipt"],
        "invalid_request",
    );
    rejected(
        json!({"version":1,"evidence":vec![0;51]})
            .to_string()
            .as_bytes(),
        &["--reconcile-receipt"],
        "sync_recovery_evidence_limit",
    );
}
