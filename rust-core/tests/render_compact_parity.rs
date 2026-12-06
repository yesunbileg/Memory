use memory_rust_catalog::render::*;
use serde_json::Value;
use sha2::{Digest, Sha256};

fn clean(input: &str) -> MaskedText {
    mask_for_upload(input, |_| Ok(vec![]), |_| Ok(false))
}

fn replay_python_mask(trace: &Value) -> MaskedText {
    let input = trace["input"].as_str().unwrap();
    let spans = trace["spans"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pair| {
            let endpoint = |n: usize| usize::try_from(pair[n].as_u64().unwrap()).unwrap();
            endpoint(0)..endpoint(1)
        })
        .collect();
    let mut checks = trace["checks"].as_array().unwrap().iter();
    let output = mask_for_upload(
        input,
        |_| Ok(spans),
        |candidate| {
            let expected = checks.next().expect("unexpected residual oracle call");
            assert_eq!(
                format!("{:x}", Sha256::digest(candidate.as_bytes())),
                expected[0].as_str().unwrap(),
                "residual oracle saw different UTF-8 bytes",
            );
            Ok(expected[1].as_bool().unwrap())
        },
    );
    assert!(checks.next().is_none(), "missing residual oracle call");
    assert_eq!(output.as_str(), trace["masked"].as_str().unwrap());
    output
}

fn assert_python_snapshot(schema: OutboundSchema, fixture_key: &str) {
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/render_compact_python_oracle.json")).unwrap();
    let metadata: Vec<_> = fixture["metadata"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| ConversationMeta {
            id: item["id"].as_str().unwrap().into(),
            platform: item["platform"].as_str().map(clean),
            title: Some(replay_python_mask(&item["title"])),
            models: item["models"]
                .as_array()
                .unwrap()
                .iter()
                .map(replay_python_mask)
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
            let heading = match schema {
                OutboundSchema::V1 => clean(row["legacy_heading"].as_str().unwrap()),
                OutboundSchema::V2 => compact_message_heading(
                    row["role"].as_str().unwrap(),
                    platform,
                    row["kind"].as_str().unwrap(),
                    clock,
                    |_| Ok(vec![]),
                    |_| Ok(false),
                )
                .unwrap(),
            };
            OutboundMessage {
                conversation_id: id.into(),
                sequence: row["sequence"].as_u64().unwrap(),
                heading,
                body: replay_python_mask(&row["body"]),
            }
        })
        .collect();
    let mut segment = OutboundSegment {
        schema,
        segment_id: fixture["segment_id"].as_str().unwrap().into(),
        receipt: fixture["receipt"].as_str().unwrap().into(),
        max_bytes: 32 * 1024,
        metadata,
        messages,
    };
    let rendered = render_outbound(&segment).unwrap();
    let snapshot = &fixture["snapshots"][fixture_key];
    assert_eq!(
        format!("{:x}", Sha256::digest(rendered.as_bytes())),
        snapshot["sha256"].as_str().unwrap(),
    );
    assert_eq!(
        rendered.as_bytes(),
        snapshot["markdown"].as_str().unwrap().as_bytes()
    );
    segment.max_bytes = rendered.len();
    assert_eq!(render_outbound(&segment).unwrap(), rendered);
    segment.max_bytes -= 1;
    assert_eq!(render_outbound(&segment), Err(RenderError::OutputTooLarge));
}

#[test]
fn rust_prepares_compact_headings_and_renders_python_segment_byte_for_byte() {
    assert_python_snapshot(OutboundSchema::V2, "2");
}

#[test]
fn rust_preserves_legacy_python_snapshot_bytes() {
    assert_python_snapshot(OutboundSchema::V1, "1");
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
