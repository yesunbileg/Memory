use memory_rust_catalog::native_discovery_envelope::{
    AccountPlanRead, CaptureRead, DiscoveryError, MAX_DISCOVERY_BODY, admit_discovery,
    paired_account_plan_requested, paired_capture_requested, write_discovery_response,
};
use std::io::{self, Cursor, Read};

const ALLOWED: &str = "chrome-extension://abcdefghijklmnopabcdefghijklmnop/";

fn frame(body: &[u8]) -> Vec<u8> {
    let mut frame = Vec::new();
    write_discovery_response(&mut frame, body).unwrap();
    frame
}

fn admit(body: &[u8]) -> Result<(), DiscoveryError> {
    admit_discovery(ALLOWED, ALLOWED, &mut Cursor::new(frame(body)))
}

struct NeverRead;

impl Read for NeverRead {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        panic!("unauthorized origin must not read bytes");
    }
}

#[test]
fn origin_is_exact_and_checked_before_input() {
    for origin in [ALLOWED.trim_end_matches('/'), "", "https://example.test/"] {
        assert_eq!(
            admit_discovery(ALLOWED, origin, &mut NeverRead),
            Err(DiscoveryError::Unauthorized),
        );
    }
}

#[test]
fn payload_is_one_discovery_shape_with_json_semantics() {
    assert_eq!(admit(br#"{"op":"discover"}"#), Ok(()));
    assert_eq!(admit(b" { \"\\u006fp\" : \"discov\\u0065r\" }\n"), Ok(()));
    // Python's decoder and serde_json keep the last duplicate key.
    assert_eq!(admit(br#"{"op":42,"op":"discover"}"#), Ok(()));
    for invalid in [
        b"".as_slice(),
        b"{}",
        b"null",
        b"[]",
        br#"{"op":"check"}"#,
        br#"{"op":"discover","x":0}"#,
        br#"{"op":"discover","op":false}"#,
        br#"{"op":"discover"}{"op":"discover"}"#,
        b"{",
        b"{\"op\":\"\xff\"}",
    ] {
        assert_eq!(
            admit(invalid),
            Err(DiscoveryError::InvalidPayload),
            "{invalid:?}"
        );
    }
}

#[test]
fn native_length_is_bounded_and_trailing_frames_are_not_read() {
    let packet = frame(br#"{"op":"discover"}"#);
    let mut data = packet.clone();
    data.extend_from_slice(&packet);
    let mut cursor = Cursor::new(data);
    assert_eq!(admit_discovery(ALLOWED, ALLOWED, &mut cursor), Ok(()));
    assert_eq!(cursor.position(), packet.len() as u64);
    for cut in [0, 3, 4, packet.len() - 1] {
        assert_eq!(
            admit_discovery(ALLOWED, ALLOWED, &mut &packet[..cut]),
            Err(DiscoveryError::InvalidPayload)
        );
    }
    assert_eq!(
        admit_discovery(
            ALLOWED,
            ALLOWED,
            &mut &(MAX_DISCOVERY_BODY + 1).to_ne_bytes()[..]
        ),
        Err(DiscoveryError::BodyTooLarge)
    );
    let mut limit = br#"{"op":"discover"}"#.to_vec();
    limit.resize(MAX_DISCOVERY_BODY as usize, b' ');
    assert_eq!(admit(&limit), Ok(()));
}

#[test]
fn native_response_uses_exact_length_and_transport_errors_stay_distinct() {
    struct Disconnected;
    impl Read for Disconnected {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::from(io::ErrorKind::BrokenPipe))
        }
    }
    assert_eq!(
        admit_discovery(ALLOWED, ALLOWED, &mut Disconnected),
        Err(DiscoveryError::ArchiveUnavailable)
    );
    let body = br#"{"error":"invalid_payload"}"#;
    let wire = frame(body);
    assert_eq!(&wire[..4], &(body.len() as u32).to_ne_bytes());
    assert_eq!(&wire[4..], body);
}

#[test]
fn capture_frame_binds_exact_bytes_and_preserves_auth_and_size_checks() {
    use sha2::{Digest as _, Sha256};
    let raw = br#" { "archive_instance_id":"current","source":"dot-web","adapter":"dot-web","conversations":[{}] }
"#;
    let admit =
        |body: &[u8]| paired_capture_requested(ALLOWED, ALLOWED, "current", &mut &frame(body)[..]);
    assert_eq!(
        admit(raw),
        Ok(CaptureRead::Capture(format!("{:x}", Sha256::digest(raw))))
    );
    assert_eq!(
        paired_capture_requested(ALLOWED, "", "current", &mut NeverRead),
        Err(DiscoveryError::Unauthorized)
    );
    assert_eq!(
        paired_capture_requested(
            ALLOWED,
            ALLOWED,
            "current",
            &mut &(MAX_DISCOVERY_BODY + 1).to_ne_bytes()[..]
        ),
        Err(DiscoveryError::BodyTooLarge)
    );
    assert_eq!(
        admit(b"{\"extra\":\"\xff\"}"),
        Err(DiscoveryError::InvalidPayload)
    );
    assert_eq!(
        admit(br#"{"archive_instance_id":"previous"}"#),
        Ok(CaptureRead::ArchiveChanged)
    );
    for invalid in [
        br#"{"archive_instance_id":"current","op":"check"}"#.as_slice(),
        br#"{"archive_instance_id":"current","source":"dot-web","adapter":"chatgpt-web","conversations":[]}"#,
        br#"{"archive_instance_id":"current","source":"chatgpt-web","adapter":"dot-web","conversations":[]}"#,
        br#"{"archive_instance_id":"current","source":"spaces not allowed","adapter":"gemini","conversations":[]}"#,
        br#"{"archive_instance_id":"current","source":"Claude","adapter":"claude-web","conversations":[null]}"#,
    ] {
        assert_eq!(admit(invalid), Ok(CaptureRead::InvalidCapture));
    }
    let too_many = serde_json::json!({
        "archive_instance_id": "current", "adapter": "gemini-web", "source": "Gemini",
        "conversations": vec![serde_json::json!({}); 101],
    });
    assert_eq!(
        admit(too_many.to_string().as_bytes()),
        Ok(CaptureRead::InvalidCapture)
    );
}

#[test]
fn account_plan_selects_normal_browser_identity_without_returning_account_values() {
    use sha2::{Digest as _, Sha256};
    let room = format!("{}~{}", "a".repeat(64), "b".repeat(32));
    let principal = serde_json::json!(["privateUser", "privateOrg"]);
    let one = |adapter, source, raw| {
        let body = serde_json::json!({
            "archive_instance_id":"current", "adapter":adapter, "account":"packet-account",
            "source": source, "conversations":[raw],
        })
        .to_string();
        let plan = paired_account_plan_requested(
            ALLOWED,
            ALLOWED,
            "current",
            &mut &frame(body.as_bytes())[..],
        );
        (body, plan.unwrap())
    };
    let test_digest = |bytes: &[u8]| format!("{:x}", Sha256::digest(bytes));
    let expected = test_digest(br#"["privateUser","privateOrg"]"#);
    for (adapter, source, metadata, external, slot) in [
        (
            "chatgpt-web",
            "chatgpt-web",
            serde_json::json!({"accountId":"privateOrg","capturePrincipal":principal}),
            "chat".to_owned(),
            0,
        ),
        (
            "claude-web",
            "claude-web",
            serde_json::json!({"orgId":"privateOrg","capturePrincipal":principal,"accountId":""}),
            "claude".to_owned(),
            1,
        ),
        (
            "dot-web",
            "dot-web",
            serde_json::json!({"accountId":"privateOrg","capturePrincipal":principal,"url":format!("https://chatgpt.com/dots/{room}")}),
            format!("dot:{room}"),
            0,
        ),
    ] {
        let (body, got) = one(
            adapter,
            source,
            serde_json::json!({"externalId":external,"metadata":metadata}),
        );
        assert_eq!(
            got,
            AccountPlanRead::Capture {
                digest: test_digest(body.as_bytes()),
                accounts: vec![(slot, Some(expected.clone()))]
            }
        );
    }
    for (adapter, source, raw) in [
        (
            "chatgpt-web",
            "chatgpt-web",
            serde_json::json!({"externalId":format!("dot:{room}")}),
        ),
        (
            "dot-web",
            "dot-web",
            serde_json::json!({"externalId":format!("dot:{room}"),"metadata":{"url":"https://chatgpt.com/dots/else","accountId":"privateOrg","capturePrincipal":principal}}),
        ),
        (
            "gemini",
            "gemini",
            serde_json::json!({"metadata":{"accountId":"privateOrg","capturePrincipal":principal}}),
        ),
        (
            "chatgpt-web",
            "chatgpt-web",
            serde_json::json!({"metadata":{"accountId":"wrong","capturePrincipal":principal}}),
        ),
        (
            "chatgpt-web",
            "chatgpt-web",
            serde_json::json!({"account":"browser-principal-v1:forged"}),
        ),
        (
            "chatgpt-web",
            "chatgpt-web",
            serde_json::json!({"account":42}),
        ),
    ] {
        assert_eq!(one(adapter, source, raw).1, AccountPlanRead::InvalidCapture);
    }
    let (body, got) = one(
        "gemini",
        "browser",
        serde_json::json!({"account":false,"metadata":{"accountId":[],"orgId":{}}}),
    );
    assert_eq!(
        got,
        AccountPlanRead::Capture {
            digest: test_digest(body.as_bytes()),
            accounts: vec![(3, None)]
        }
    );
}

#[test]
fn isolated_host_dispatch_is_authorized_before_read_and_keeps_exact_capture_frame() {
    use memory_rust_catalog::native_discovery_envelope::{IsolatedOperation, isolated_requested};
    let expected = "current";
    let discover = br#"{"op":"discover"}"#;
    let check = br#"{"op":"check","archive_instance_id":"current"}"#;
    let capture = br#"  {"archive_instance_id" : "current", "conversations":[]}  "#;
    let run = |discovery, payload: &[u8]| {
        isolated_requested(
            discovery,
            ALLOWED,
            ALLOWED,
            expected,
            &mut &frame(payload)[..],
        )
    };
    assert_eq!(
        isolated_requested(false, ALLOWED, "", expected, &mut NeverRead),
        Err(DiscoveryError::Unauthorized),
    );
    assert_eq!(run(true, discover), Ok(IsolatedOperation::ReadIdentity));
    assert_eq!(run(true, check), Err(DiscoveryError::InvalidPayload));
    assert_eq!(run(false, check), Ok(IsolatedOperation::ReadIdentity));
    assert_eq!(run(false, discover), Ok(IsolatedOperation::ArchiveChanged));
    assert_eq!(
        run(
            false,
            br#"{"op":"discover","archive_instance_id":"current"}"#
        ),
        Ok(IsolatedOperation::InvalidPairedDiscover),
    );
    assert_eq!(
        run(false, capture),
        Ok(IsolatedOperation::Capture(capture.to_vec()))
    );
}
