#![forbid(unsafe_code)]
use memory_rust_catalog::{
    detector, privacy,
    sync_engine::{SyncPayload, SyncProvider, UploadOutcome},
};

#[derive(Default)]
struct Fake(Vec<SyncPayload>);
impl SyncProvider for Fake {
    fn upload_segment(&mut self, payload: &SyncPayload) -> UploadOutcome {
        self.0.push(payload.clone());
        UploadOutcome::Confirmed {
            remote_id: "synthetic".into(),
        }
    }
}

// New policy-4 preparation boundary; not the legacy SyncEngine dispatcher.
#[test]
fn raw_policy4_payload_reaches_fake_provider_with_original_digest() {
    let mut fake = Fake::default();
    let input = "START 🧪é\r\npassword = synthetic123\r\nSID=fixture\nEND ж";
    let prepared = privacy::prepare_raw_outbound(input);
    assert_eq!(prepared.content.as_ptr(), input.as_ptr());
    assert_eq!(prepared.content.as_bytes(), input.as_bytes());
    assert_eq!(prepared.content_sha256, privacy::snapshot_sha256(input));
    let payload = SyncPayload {
        job_id: 1,
        segment_id: "SEG-001".into(),
        content: prepared.content.to_owned(),
        content_sha256: prepared.content_sha256,
    };
    assert!(matches!(
        fake.upload_segment(&payload),
        UploadOutcome::Confirmed { .. }
    ));
    assert_eq!(fake.0[0].content.as_bytes(), input.as_bytes());
    assert_eq!(fake.0[0].content_sha256, privacy::snapshot_sha256(input));
}

#[test]
fn policy4_ignores_detector_grammar_and_scan_budgets() {
    let oversized = "x".repeat(detector::MAX_INPUT_BYTES + 1);
    let many = "0123456789GHIJKL0123456789GHIJKL ".repeat(10_001);
    for input in [
        "\"password\":\n  default: \"synthetic phrase\"\n",
        "password = f\"{config}\"",
        "password = \"\"\"unterminated fixture",
        &many,
        &oversized,
    ] {
        let prepared = privacy::prepare_raw_outbound(input);
        assert_eq!(prepared.content.as_ptr(), input.as_ptr());
        assert_eq!(prepared.content.as_bytes(), input.as_bytes());
        assert_eq!(prepared.content_sha256, privacy::snapshot_sha256(input));
    }
}
