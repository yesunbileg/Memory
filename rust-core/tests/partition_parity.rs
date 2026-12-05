use memory_rust_catalog::partition::*;
use memory_rust_catalog::render::SegmentLimits;
use serde_json::{Value, json};

const FRESH: PartitionContext = PartitionContext {
    mode: PartitionMode::FreshOrdinaryMarkdown,
    existing_segment_rows: 0,
    existing_memberships: 0,
};

#[test]
fn fresh_partition_matches_real_python_segment_builder() {
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/partition_python_oracle.json")).unwrap();
    for case in fixture.as_array().unwrap() {
        let limit = |index: usize| case["limits"][index].as_u64().unwrap().try_into().unwrap();
        let limits = SegmentLimits {
            target_words: limit(0),
            max_words: limit(1),
            max_active: limit(2),
        };
        let messages: Vec<_> = case["inputs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                let field = |index: usize| row[index].as_u64().unwrap();
                PendingMessage {
                    arrival_ordinal: field(0),
                    conversation_ordinal: field(1).try_into().unwrap(),
                    sequence: field(2),
                    body_words: field(3).try_into().unwrap(),
                }
            })
            .collect();
        let plan = plan_fresh_partition(FRESH, limits, &messages).unwrap();
        let parts: Vec<_> = plan
            .parts
            .into_iter()
            .map(|part| {
                json!({
                    "membership": part.membership.collect::<Vec<_>>(),
                    "render_order": part.render_order,
                    "words": part.words,
                    "sealed": part.sealed,
                })
            })
            .collect();
        let actual = json!({"parts": parts, "deferred": plan.deferred.collect::<Vec<_>>()});
        assert_eq!(
            actual,
            json!({"parts": case["parts"], "deferred": case["deferred"]}),
            "{}",
            case["name"]
        );
    }
}

#[test]
fn fresh_partition_refuses_nonfresh_retention_and_invalid_order() {
    let limits = SegmentLimits {
        target_words: 3,
        max_words: 5,
        max_active: 2,
    };
    let pending = PendingMessage {
        arrival_ordinal: 1,
        conversation_ordinal: 1,
        sequence: 1,
        body_words: 2,
    };
    for context in [
        PartitionContext {
            mode: PartitionMode::UnsupportedOrUnknown,
            ..FRESH
        },
        PartitionContext {
            existing_segment_rows: 1,
            ..FRESH
        },
        PartitionContext {
            existing_memberships: 1,
            ..FRESH
        },
    ] {
        assert_eq!(
            plan_fresh_partition(context, limits, &[pending]),
            Err(PartitionError::UnsupportedContext)
        );
    }
    assert_eq!(
        plan_fresh_partition(FRESH, limits, &[pending, pending]),
        Err(PartitionError::InvalidInput)
    );
    assert_eq!(
        plan_fresh_partition(
            FRESH,
            limits,
            &[
                pending,
                PendingMessage {
                    arrival_ordinal: 2,
                    ..pending
                }
            ]
        ),
        Err(PartitionError::InvalidInput)
    );
    assert_eq!(
        plan_fresh_partition(
            FRESH,
            limits,
            &[PendingMessage {
                body_words: 6,
                ..pending
            }]
        ),
        Err(PartitionError::OversizedMessage)
    );
    assert_eq!(
        plan_fresh_partition(FRESH, limits, &[]).unwrap(),
        Partition {
            parts: vec![],
            deferred: 0..0
        }
    );
}
