use memory_rust_catalog::partition::{
    AppendSlot, PartitionError, PartitionMode, PendingMessage, plan_open_partition,
};
use memory_rust_catalog::render::{SegmentLimits, python_word_count};
use serde_json::{Value, json};

const CLEAN: PartitionMode = PartitionMode::CleanOrdinaryMarkdown;

fn read_messages(rows: &Value) -> Vec<PendingMessage> {
    rows.as_array()
        .unwrap()
        .iter()
        .map(|row| {
            let body_words = python_word_count(row[4].as_str().unwrap());
            assert_eq!(body_words as u64, row[3].as_u64().unwrap());
            PendingMessage {
                arrival_ordinal: row[0].as_u64().unwrap(),
                conversation_ordinal: row[1].as_u64().unwrap().try_into().unwrap(),
                sequence: row[2].as_u64().unwrap(),
                body_words,
            }
        })
        .collect()
}

#[test]
fn ongoing_archive_partition_preserves_sqlite_membership_and_python_render_order() {
    let fixtures: Value =
        serde_json::from_str(include_str!("fixtures/partition_append_python_oracle.json")).unwrap();
    for fixture in fixtures.as_array().unwrap() {
        let limit = |index: usize| -> usize {
            fixture["limits"][index]
                .as_u64()
                .unwrap()
                .try_into()
                .unwrap()
        };
        let limits = SegmentLimits {
            target_words: limit(0),
            max_words: limit(1),
            max_active: limit(2),
        };
        let active = fixture["active"].as_u64().unwrap().try_into().unwrap();
        let existing = read_messages(&fixture["existing"]);
        let pending = read_messages(&fixture["pending"]);
        let plan = plan_open_partition(CLEAN, limits, active, &existing, &pending)
            .unwrap_or_else(|error| panic!("{}: {error:?}", fixture["name"]));
        let render_order: Vec<_> = plan
            .continued
            .render_order
            .iter()
            .map(|slot| match slot {
                AppendSlot::Existing(position) => json!(["existing", position]),
                AppendSlot::Pending(position) => json!(["pending", position]),
            })
            .collect();
        let fresh: Vec<_> = plan
            .fresh
            .iter()
            .map(|part| {
                json!({
                    "membership": part.membership.clone().collect::<Vec<_>>(),
                    "render_order": part.render_order,
                    "words": part.words,
                    "sealed": part.sealed,
                })
            })
            .collect();
        let actual = json!({
            "continued": {
                "append": plan.continued.append.clone().collect::<Vec<_>>(),
                "render_order": render_order,
                "words": plan.continued.words,
                "sealed": plan.continued.sealed,
            },
            "fresh": fresh,
            "deferred": plan.deferred.collect::<Vec<_>>(),
            "budget_exhausted": plan.budget_exhausted,
            "budget_error_after_zero_assignments": plan.budget_exhausted
                && plan.continued.append.is_empty() && plan.fresh.is_empty()
        });
        assert_eq!(actual, fixture["result"], "{}", fixture["name"]);
    }
}

#[test]
fn unclear_owner_or_duplicate_rows_never_produce_an_append_plan() {
    let limits = SegmentLimits {
        target_words: 4,
        max_words: 6,
        max_active: 3,
    };
    let old = PendingMessage {
        arrival_ordinal: 2,
        conversation_ordinal: 1,
        sequence: 2,
        body_words: 3,
    };
    let new = PendingMessage {
        arrival_ordinal: 1,
        sequence: 1,
        ..old
    };
    // Message arrival may predate membership (e.g. a backlog after a budget
    // hold), but the same arrival position may not be planned a second time.
    assert!(plan_open_partition(CLEAN, limits, 1, &[old], &[new]).is_ok());
    let later = PendingMessage {
        arrival_ordinal: 5,
        sequence: 3,
        ..old
    };
    assert_eq!(
        plan_open_partition(CLEAN, limits, 1, &[old], &[later, new]),
        Err(PartitionError::InvalidInput)
    );
    for mode in [
        PartitionMode::FreshOrdinaryMarkdown,
        PartitionMode::UnsupportedOrUnknown,
    ] {
        assert_eq!(
            plan_open_partition(mode, limits, 1, &[old], &[new]),
            Err(PartitionError::UnsupportedContext)
        );
    }
    for (active, saved, pending) in [
        (0, old, new),
        (4, old, new),
        (
            1,
            PendingMessage {
                body_words: usize::MAX,
                ..old
            },
            new,
        ),
        (
            1,
            old,
            PendingMessage {
                arrival_ordinal: 2,
                ..new
            },
        ),
        (1, old, PendingMessage { sequence: 2, ..new }),
    ] {
        assert_eq!(
            plan_open_partition(CLEAN, limits, active, &[saved], &[pending]),
            Err(PartitionError::InvalidInput)
        );
    }
    assert_eq!(
        plan_open_partition(
            CLEAN,
            limits,
            1,
            &[old],
            &[PendingMessage {
                body_words: 7,
                ..new
            }]
        ),
        Err(PartitionError::OversizedMessage)
    );
}
