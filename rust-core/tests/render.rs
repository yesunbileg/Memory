use memory_rust_catalog::render::*;
use std::ops::Range;

fn clean(input: &str) -> MaskedText {
    mask_for_upload(input, |_| Ok(vec![]), |_| Ok(false))
}

#[test]
fn spans_are_code_points_and_preserve_crlf() {
    let input = "pre: 😀ж\r\n🙂x :post";
    let masked = mask_for_upload(
        input,
        |_| Ok(vec![8..10, 5..9, 10..11]),
        |text| Ok(text.contains('😀') || text.contains('🙂')),
    );
    assert_eq!(masked.as_str(), "pre: **\r\n** :post");
    assert_eq!(input, "pre: 😀ж\r\n🙂x :post");
}

#[test]
fn failure_and_residue_are_closed_and_lines_match_python_splitlines() {
    let input = "public\r\nprivate 😀\u{2028}safe\rfinal";
    let detector = |_: &str| Ok(Vec::<Range<usize>>::new());
    let masked = mask_for_upload(input, detector, |text| Ok(text.contains("private")));
    assert_eq!(masked.as_str(), "public\r\n**********safe\rfinal");
    for bad in [
        std::iter::once(0..999).collect(),
        std::iter::once(999..999).collect(),
        vec![Range { start: 3, end: 2 }],
    ] {
        let masked = mask_for_upload(input, |_| Ok(bad), detector_result_clear);
        assert_eq!(masked.as_str(), "***");
    }
    assert_eq!(
        mask_for_upload(input, |_| Err(OracleFailure), detector_result_clear).as_str(),
        "***"
    );
    assert_eq!(
        mask_for_upload(input, detector, |_| Err(OracleFailure)).as_str(),
        "***"
    );
    assert_eq!(
        mask_for_upload(input, detector, |text| Ok(
            text.contains("public\r\nprivate")
        ))
        .as_str(),
        "***",
        "a finding crossing lines must not leak through the independent post-check"
    );
}

fn detector_result_clear(_: &str) -> Result<bool, OracleFailure> {
    Ok(false)
}

const RECEIPT: &str = "d09f95ea28e1b97b4487ec0e4618ad3222d8b1a31234e2afc436c31d7e991052";

fn sample(schema: OutboundSchema) -> OutboundSegment {
    let first = ConversationMeta {
        id: "CG-0123456789ABCDEF".into(),
        platform: Some(clean("chatgpt")),
        title: Some(clean("Сайн уу \"x\"")),
        models: vec![clean("fixture"), clean("Модел")],
        created_at: None,
        updated_at: None,
    };
    let second = ConversationMeta {
        id: "CX-0123456789ABCDEF".into(),
        platform: Some(clean("codex")),
        title: Some(clean("Другой")),
        models: vec![],
        created_at: None,
        updated_at: None,
    };
    let head = |v1, v2| clean(if schema == OutboundSchema::V1 { v1 } else { v2 });
    OutboundSegment {
        schema,
        segment_id: "SEG-007".into(),
        receipt: RECEIPT.into(),
        max_bytes: 128 * 1024,
        metadata: vec![first, second],
        messages: vec![
            OutboundMessage {
                conversation_id: "CG-0123456789ABCDEF".into(),
                sequence: 2,
                heading: head(
                    "### CG-0123456789ABCDEF · 0002 · Assistant · Thinking Summary · 2026-01-02T11:23:00Z",
                    "### ChatGPT Thinking | 01-02 19:23",
                ),
                body: mask_for_upload(
                    "password=\"demo-for-test\"\r\nэнд",
                    |_| Ok(std::iter::once(10..23).collect()),
                    |v| Ok(v.contains("demo-for-test")),
                ),
            },
            OutboundMessage {
                conversation_id: "CX-0123456789ABCDEF".into(),
                sequence: 1,
                heading: head(
                    "### CX-0123456789ABCDEF · 0001 · Assistant · Progress · Unknown",
                    "### Codex Progress",
                ),
                body: clean("mid \u{2028} text"),
            },
            OutboundMessage {
                conversation_id: "CG-0123456789ABCDEF".into(),
                sequence: 1,
                heading: head(
                    "### CG-0123456789ABCDEF · 0001 · User · 2026-01-01T11:23:00Z",
                    "### User | 01-01 19:23",
                ),
                body: clean("Сайн байна уу?\r\nhello"),
            },
        ],
    }
}

const CG: &str = concat!(
    "## CG-0123456789ABCDEF\n\n```yaml\n",
    "conversation_id: \"CG-0123456789ABCDEF\"\n",
    "platform: \"chatgpt\"\n",
    "title: \"Сайн уу \\\"x\\\"\"\n",
    "models: [\"fixture\", \"Модел\"]\n",
    "created_at: null\nupdated_at: null\n```\n\n",
);
const CX: &str = concat!(
    "## CX-0123456789ABCDEF\n\n```yaml\n",
    "conversation_id: \"CX-0123456789ABCDEF\"\n",
    "platform: \"codex\"\n",
    "title: \"Другой\"\n",
    "models: []\n",
    "created_at: null\nupdated_at: null\n```\n\n",
);

#[test]
fn exact_schema_1_and_2_bytes_match_segment_builder_oracle() {
    // Oracle: render_outbound for position order [CG-0123456789ABCDEF #2, CX-0123456789ABCDEF #1, CG-0123456789ABCDEF #1],
    // receipt key 32 zero bytes, revision 4. Timestamps/headings passed from Python.
    let prefix = |schema| {
        format!(
            "---\nschema: {schema}\nsegment_id: SEG-007\nmasking_policy: 3\narchive_receipt: {RECEIPT}\ntimezone: Asia/Ulaanbaatar\n---\n\n# SEG-007\n\n"
        )
    };
    let v1 = format!(
        "{}{CG}### CG-0123456789ABCDEF · 0001 · User · 2026-01-01T11:23:00Z\n\nСайн байна уу?\r\nhello\n\n---\n\n{CX}### CX-0123456789ABCDEF · 0001 · Assistant · Progress · Unknown\n\nmid \u{2028} text\n\n---\n\n{CG}### CG-0123456789ABCDEF · 0002 · Assistant · Thinking Summary · 2026-01-02T11:23:00Z\n\npassword=\"*************\"\r\nэнд\n\n---\n",
        prefix(1),
    );
    let v2 = format!(
        "{}{CG}### User | 01-01 19:23\n\nСайн байна уу?\r\nhello\n\n{CX}### Codex Progress\n\nmid \u{2028} text\n\n{CG}### ChatGPT Thinking | 01-02 19:23\n\npassword=\"*************\"\r\nэнд\n",
        prefix(2),
    );
    assert_eq!(
        render_outbound(&sample(OutboundSchema::V1))
            .unwrap()
            .as_bytes(),
        v1.as_bytes()
    );
    assert_eq!(
        render_outbound(&sample(OutboundSchema::V2))
            .unwrap()
            .as_bytes(),
        v2.as_bytes()
    );
}

#[test]
fn rejects_missing_duplicate_or_injected_structure_and_honors_output_limit() {
    let mut segment = sample(OutboundSchema::V2);
    segment.max_bytes = 100;
    assert_eq!(render_outbound(&segment), Err(RenderError::OutputTooLarge));
    segment.max_bytes = 4_096;
    segment.messages[0].conversation_id = "missing".into();
    assert_eq!(render_outbound(&segment), Err(RenderError::MissingMetadata));
    segment.messages[0].conversation_id = "CG-0123456789ABCDEF".into();
    segment.messages[0].sequence = 1;
    assert_eq!(
        render_outbound(&segment),
        Err(RenderError::DuplicateSequence)
    );
    segment.messages[0].sequence = 2;
    segment.segment_id = "SEG-007\narchive_receipt: other".into();
    assert_eq!(
        render_outbound(&segment),
        Err(RenderError::InvalidStructure)
    );
}

#[test]
fn capacity_word_count_agrees_with_python_str_split() {
    assert_eq!(
        python_word_count("  a\x1cb\x1fc\u{85}d\u{2003}e\r\nf\u{200b}g "),
        6
    );
    assert_eq!(python_word_count("\x1c\x1f\u{a0} \r\n"), 0);
    assert_eq!(python_word_count("Сайн уу"), 2);
}

#[test]
fn assignment_plan_preserves_source_budget_and_prevalidates_oversize() {
    use Assignment::{Append, Open};
    let limits = SegmentLimits {
        target_words: 3,
        max_words: 5,
        max_active: 2,
    };
    let plan = plan_assignments(limits, 1, Some(2), &[1, 2, 1, 1]).unwrap();
    assert_eq!(plan.actions, [Append, Open, Append]);
    assert!(plan.seal_after_last && plan.budget_exhausted);
    // Small/empty existing groups may accept an over-target single message.
    let plan = plan_assignments(limits, 1, Some(0), &[5]).unwrap();
    assert_eq!(plan.actions, [Append]);
    assert!(!plan.budget_exhausted);
    assert_eq!(
        plan_assignments(limits, 0, None, &[1, 6]),
        Err(PlanError::OversizedMessage)
    );
    assert_eq!(
        plan_assignments(limits, 0, Some(1), &[1]),
        Err(PlanError::InvalidInput)
    );
    let plan = plan_assignments(limits, 2, Some(3), &[1]).unwrap();
    assert!(plan.actions.is_empty() && plan.seal_after_last && plan.budget_exhausted);
}

#[test]
fn oversized_field_does_not_offer_raw_content_to_the_oracle() {
    let input = "x".repeat(8 * 1024 * 1024 + 1);
    let masked = mask_for_upload(
        &input,
        |_| panic!("detector should not execute over the fixed bound"),
        |_| panic!("verifier should not execute over the fixed bound"),
    );
    assert_eq!(masked.as_str(), "***");
}

#[test]
fn structural_conversation_ids_must_be_owner_generated() {
    let mut segment = sample(OutboundSchema::V2);
    for not_an_archive_id in [
        "synthetic-external-id-not-for-export",
        "ZZ-0123456789ABCDEF",
        "CG-0123456789abcdef",
        "CG-0123456789ABCDE",
        "CG-0123456789ABCDEF0",
    ] {
        let previous = std::mem::replace(&mut segment.metadata[0].id, not_an_archive_id.into());
        for message in &mut segment.messages {
            if message.conversation_id == previous {
                message.conversation_id = not_an_archive_id.into();
            }
        }
        assert_eq!(
            render_outbound(&segment),
            Err(RenderError::InvalidStructure),
            "raw structural context accepts pass-through external identifiers"
        );
    }
}

#[test]
fn empty_plan_checks_the_original_slice_before_copying() {
    let original = "Монгол 😀\r\nbefore\u{85}after\u{2028}last".to_owned();
    let mut checks = 0;
    let masked = mask_for_upload(
        &original,
        |text| {
            assert!(std::ptr::eq(text, original.as_str()));
            Ok(vec![])
        },
        |text| {
            checks += 1;
            assert_eq!(text, original);
            assert!(std::ptr::eq(text, original.as_str()));
            Ok(false)
        },
    );
    assert_eq!(checks, 1);
    assert_eq!(masked.as_str(), original);
    drop(original);
    assert_eq!(
        masked.as_str(),
        "Монгол 😀\r\nbefore\u{85}after\u{2028}last"
    );
}

#[test]
fn empty_plan_still_requires_residual_check_and_masks_its_finding() {
    let original = "public\r\nfixture-tag 😀\u{2028}safe";
    let mut calls = Vec::new();
    let masked = mask_for_upload(
        original,
        |_| Ok(vec![]),
        |text| {
            calls.push(text.to_owned());
            Ok(text.contains("fixture-tag"))
        },
    );
    assert_eq!(
        calls,
        [
            original,
            "public\r\n",
            "fixture-tag 😀\u{2028}",
            "safe",
            "public\r\n**************safe",
        ]
    );
    assert_eq!(masked.as_str(), "public\r\n**************safe");
}

#[test]
fn native_detector_bytes_match_python_style_masking_after_unicode_prefix() {
    use memory_rust_catalog::detector::{Category, scan_explicit};

    let input = "Монгол ?token=утга🙂\r\nsee &sig=xy\u{2003}tail";
    let masked = mask_for_upload_with_utf8_byte_spans(
        input,
        |field| {
            Ok(scan_explicit(field)
                .map_err(|_| OracleFailure)?
                .candidates()
                .iter()
                .filter(|part| part.category() == Category::CredentialQuery)
                .map(|part| part.byte_range())
                .collect())
        },
        |field| Ok(field.contains("утга") || field.contains("xy")),
    );
    assert_eq!(
        masked.as_str(),
        "Монгол ?token=*****\r\nsee &sig=**\u{2003}tail"
    );
}

#[test]
fn byte_spans_agree_with_codepoint_oracle_on_overlapping_unicode_and_crlf() {
    let input = "p🦀a\r\nᠮ\u{301} bÉq";
    let positions: Vec<_> = input
        .char_indices()
        .map(|(index, _)| index)
        .chain(std::iter::once(input.len()))
        .collect();
    let spans = vec![5..10, 3..7, 1..4, 2..3, 11..11];
    let expected = mask_for_upload(input, |_| Ok(spans.clone()), detector_result_clear);
    let actual = mask_for_upload_with_utf8_byte_spans(
        input,
        |_| {
            Ok(spans
                .into_iter()
                .map(|span| positions[span.start]..positions[span.end])
                .collect())
        },
        detector_result_clear,
    );
    assert_eq!(expected.as_str(), "p**\r\n*****q");
    assert_eq!(actual.as_str(), expected.as_str());
}

#[test]
fn invalid_byte_boundaries_bounds_and_caps_fail_before_residual_check() {
    let original = "X😀Y";
    let check_must_not_see_original = |_: &str| panic!("cannot verify a malformed plan");
    for span in [
        0..3,
        2..5,
        3..3,
        Range { start: 5, end: 1 },
        0..(original.len() + 1),
        usize::MAX..usize::MAX,
    ] {
        assert_eq!(
            mask_for_upload_with_utf8_byte_spans(
                original,
                |_| Ok(std::iter::once(span).collect()),
                check_must_not_see_original,
            )
            .as_str(),
            "***"
        );
    }
    assert_eq!(
        mask_for_upload_with_utf8_byte_spans(
            original,
            |_| Ok(vec![0..0; 100_001]),
            check_must_not_see_original,
        )
        .as_str(),
        "***"
    );
}

#[test]
fn byte_plan_never_bypasses_residual_authority() {
    let original = "header\r\nМонгол остаток 😀\r\nend";
    let result = mask_for_upload_with_utf8_byte_spans(
        original,
        |_| Ok(vec![]),
        |field| Ok(field.contains("остаток")),
    );
    assert_eq!(result.as_str(), "header\r\n****************\r\nend");
    assert_eq!(
        mask_for_upload_with_utf8_byte_spans(original, |_| Ok(vec![]), |_| Err(OracleFailure),)
            .as_str(),
        "***"
    );
}
