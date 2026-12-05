use memory_rust_catalog::render::*;
use serde_json::Value;
use sha2::{Digest, Sha256};

fn clean(input: &str) -> MaskedText {
    mask_for_upload(input, |_| Ok(vec![]), |_| Ok(false))
}

#[test]
fn rust_prepares_compact_headings_and_renders_python_segment_byte_for_byte() {
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/render_compact_python_oracle.json")).unwrap();
    let metadata: Vec<_> = fixture["metadata"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| ConversationMeta {
            id: item["id"].as_str().unwrap().into(),
            platform: item["platform"].as_str().map(clean),
            title: item["title"].as_str().map(clean),
            models: item["models"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| clean(m.as_str().unwrap()))
                .collect(),
            created_at: item["created_at"].as_str().map(clean),
            updated_at: item["updated_at"].as_str().map(clean),
        })
        .collect();
    let messages = fixture["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            let id = row["conversation_id"].as_str().unwrap();
            let platform = metadata
                .iter()
                .find(|item| item.id == id)
                .and_then(|item| item.platform.as_ref())
                .unwrap()
                .as_str();
            let clock = row["clock"].as_array().map(|parts| {
                let part = |index: usize| parts[index].as_u64().unwrap().try_into().unwrap();
                CompactClock {
                    month: part(0),
                    day: part(1),
                    hour: part(2),
                    minute: part(3),
                }
            });
            let heading = compact_message_heading(
                row["role"].as_str().unwrap(),
                platform,
                row["kind"].as_str().unwrap(),
                clock,
                |_| Ok(vec![]),
                |_| Ok(false),
            )
            .unwrap();
            OutboundMessage {
                conversation_id: id.into(),
                sequence: row["sequence"].as_u64().unwrap(),
                heading,
                body: clean(row["body"].as_str().unwrap()),
            }
        })
        .collect();
    let segment = OutboundSegment {
        schema: OutboundSchema::V2,
        segment_id: fixture["segment_id"].as_str().unwrap().into(),
        receipt: fixture["receipt"].as_str().unwrap().into(),
        max_bytes: 32 * 1024,
        metadata,
        messages,
    };
    let rendered = render_outbound(&segment).unwrap();
    assert_eq!(
        format!("{:x}", Sha256::digest(rendered.as_bytes())),
        fixture["sha256"].as_str().unwrap(),
    );
    assert_eq!(
        rendered.as_bytes(),
        fixture["markdown"].as_str().unwrap().as_bytes()
    );
}

#[test]
fn compact_heading_still_applies_authoritative_mask_and_rejects_malformed_clock() {
    let checked = compact_message_heading(
        "assistant",
        "unknown",
        "irrelevant",
        None,
        |raw| {
            assert_eq!(raw, "### Assistant");
            Ok(std::iter::once(4..13).collect())
        },
        |candidate| Ok(candidate.contains("Assistant")),
    )
    .unwrap();
    assert_eq!(checked.as_str(), "### *********");
    assert!(matches!(
        compact_message_heading(
            "assistant",
            "codex",
            "text",
            Some(CompactClock {
                month: 4,
                day: 31,
                hour: 1,
                minute: 2
            }),
            |_| panic!("invalid structure never reaches masking"),
            |_| panic!("invalid structure never reaches verification"),
        ),
        Err(RenderError::InvalidStructure),
    ));
}
