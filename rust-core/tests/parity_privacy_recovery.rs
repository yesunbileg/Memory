#![forbid(unsafe_code)]
use memory_rust_catalog::{
    privacy,
    render::{
        self, ConversationMeta, OutboundMessage, OutboundSchema, OutboundSegment, RenderError,
    },
};

const RECEIPT: &str = "d09f95ea28e1b97b4487ec0e4618ad3222d8b1a31234e2afc436c31d7e991052";
const ID: &str = "CG-0123456789ABCDEF";

fn segment(body: &str) -> OutboundSegment<String> {
    OutboundSegment {
        schema: OutboundSchema::V2,
        segment_id: "SEG-001".into(),
        receipt: RECEIPT.into(),
        max_bytes: 128 * 1024,
        metadata: vec![ConversationMeta {
            id: ID.into(),
            platform: Some("chatgpt".into()),
            title: Some("password = synthetic title".into()),
            models: vec!["SID=fixture".into()],
            created_at: None,
            updated_at: None,
        }],
        messages: vec![OutboundMessage {
            conversation_id: ID.into(),
            sequence: 1,
            heading: render::compact_raw_message_heading("user", "chatgpt", "message", None)
                .unwrap(),
            body: body.into(),
        }],
    }
}

#[test]
fn replay_original_message_bytes_in_policy4_markdown() {
    let fixtures: serde_json::Value = serde_json::from_str(include_str!(
        "../../tests/fixtures/outbound_mask_replay.json"
    ))
    .unwrap();
    for row in fixtures.as_array().unwrap() {
        let input = row["text"].as_str().unwrap();
        let raw = render::render_policy4_outbound(&segment(input)).unwrap();
        assert!(raw.contains("masking_policy: 4\n"));
        assert!(raw.contains("password = synthetic title"));
        assert!(raw.contains("SID=fixture"));
        assert!(raw.contains(input));
        let prepared = privacy::prepare_raw_outbound(&raw);
        assert_eq!(prepared.content.as_bytes(), raw.as_bytes());
        let packet = serde_json::json!({
            "version": 4, "schema": 2, "segment_id": "SEG-001", "receipt": RECEIPT,
            "metadata": [{"id": ID, "platform": "chatgpt", "title": "password = synthetic title",
                "models": ["SID=fixture"], "created_at": null, "updated_at": null}],
            "messages": [{"conversation_id": ID, "sequence": 1, "heading": "### User", "body": input}]
        });
        assert_eq!(
            render::render_raw_owner_packet(&serde_json::to_vec(&packet).unwrap()).unwrap(),
            raw
        );
    }
}

#[test]
fn raw_render_does_not_recover_or_substitute_and_still_checks_structure() {
    let input = "  Монгол 🙂\r\n\rcode\npassword=\"\"\"unterminated\r\n\0  ";
    let mut request = segment(input);
    let raw = render::render_policy4_outbound(&request).unwrap();
    assert!(raw.contains(input));
    request.max_bytes = 1;
    assert_eq!(
        render::render_policy4_outbound(&request),
        Err(RenderError::OutputTooLarge)
    );
    request.max_bytes = 128 * 1024;
    request.receipt = "bad".into();
    assert_eq!(
        render::render_policy4_outbound(&request),
        Err(RenderError::InvalidStructure)
    );
    request.receipt = RECEIPT.into();
    request.metadata.clear();
    assert_eq!(
        render::render_policy4_outbound(&request),
        Err(RenderError::MissingMetadata)
    );
}
