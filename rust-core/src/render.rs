//! Staged local port of deterministic rendering, not an outbound publication path.
//!
//! Credential recognition and residual verification remain the responsibility of the
//! production masking oracle. A span plan is not a detector or an upload authorization.
//! SQL membership/metadata snapshot selection, timezone conversion, receipts,
//! and revision writes remain in Python. No API in this module reads files or transmits.

mod owner_wire;
pub use owner_wire::{MAX_OWNER_PACKET, render_masked_owner_packet, render_raw_owner_packet};

use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::Range;

const MAX_FIELD_BYTES: usize = 8 * 1024 * 1024;
const MAX_SPANS: usize = 100_000;
const MAX_RENDER_BYTES: usize = 16 * 1024 * 1024;
const MAX_RENDER_ITEMS: usize = 500_000;
const MASKING_POLICY: usize = 3;

/// Sanitized marker for an unavailable or failed production oracle.
#[derive(Clone, Copy)]
pub struct OracleFailure;

/// One field masked and checked by the caller-supplied production oracle.
/// Deliberately has no raw-field constructor or Debug implementation.
pub struct MaskedText(String);

impl MaskedText {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Match privacy._mask_spans for Python Unicode code-point ranges, not bytes or UTF-16.
fn apply_codepoint_spans(text: &str, spans: Vec<Range<usize>>) -> Result<String, OracleFailure> {
    let chars = text.chars().count();
    apply_spans(text.len(), text.chars().enumerate(), spans, |i| i <= chars)
}

/// Apply a native detector's UTF-8 ranges without constructing a code-point lookup
/// table or re-scanning the prefix before every match.
fn apply_byte_spans(text: &str, spans: Vec<Range<usize>>) -> Result<String, OracleFailure> {
    apply_spans(text.len(), text.char_indices(), spans, |i| {
        text.is_char_boundary(i)
    })
}

/// Invalid evidence is rejected, never clipped to fit. CR and LF are not masked.
fn apply_spans(
    input_bytes: usize,
    indexed_chars: impl Iterator<Item = (usize, char)>,
    mut spans: Vec<Range<usize>>,
    valid_boundary: impl Fn(usize) -> bool,
) -> Result<String, OracleFailure> {
    if spans.len() > MAX_SPANS
        || spans.iter().any(|span| {
            span.start > span.end || !valid_boundary(span.start) || !valid_boundary(span.end)
        })
    {
        return Err(OracleFailure);
    }
    spans.retain(|range| !range.is_empty());
    spans.sort_unstable_by_key(|range| (range.start, range.end));
    // The farthest endpoint seen among all already-started spans handles merges
    // and overlaps without a separate copy of the plan.
    let mut ranges = spans.into_iter().peekable();
    let mut until = 0;
    let mut masked = String::with_capacity(input_bytes);
    for (index, ch) in indexed_chars {
        while ranges.peek().is_some_and(|span| span.start <= index) {
            let span = ranges.next().ok_or(OracleFailure)?;
            until = until.max(span.end);
        }
        masked.push(if index < until && !matches!(ch, '\r' | '\n') {
            '*'
        } else {
            ch
        });
    }
    Ok(masked)
}

fn is_line_break(ch: char) -> bool {
    matches!(
        ch,
        '\r' | '\n'
            | '\x0b'
            | '\x0c'
            | '\x1c'
            | '\x1d'
            | '\x1e'
            | '\u{85}'
            | '\u{2028}'
            | '\u{2029}'
    )
}

/// Mirror Python str.splitlines(keepends=True), including its non-ASCII delimiters.
fn visit_lines(
    text: &str,
    mut visit: impl FnMut(&str) -> Result<(), OracleFailure>,
) -> Result<(), OracleFailure> {
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        if !is_line_break(ch) {
            continue;
        }
        let mut end = index + ch.len_utf8();
        if ch == '\r' && chars.peek().is_some_and(|(_, next)| *next == '\n') {
            chars.next();
            end += 1;
        }
        visit(&text[start..end])?;
        start = end;
    }
    if start < text.len() {
        visit(&text[start..])?;
    }
    Ok(())
}

/// Rust application/fail-closed orchestration of the policy-3 masking result.
/// `spans` must run the production classifier on this exact field and return
/// Python Unicode code-point coordinates. `finds_secret` independently runs the
/// production detector again on the candidate (true = finding).
/// Neither callback may log content. Any reported oracle failure, bad span,
/// over-budget field, or unresolved residual finding returns a constant placeholder.
pub fn mask_for_upload(
    text: &str,
    spans: impl FnOnce(&str) -> Result<Vec<Range<usize>>, OracleFailure>,
    finds_secret: impl FnMut(&str) -> Result<bool, OracleFailure>,
) -> MaskedText {
    mask_and_verify(text, spans, finds_secret, apply_codepoint_spans)
}

/// Staged UTF-8 byte-coordinate entry point, e.g. for native detector ranges.
/// The caller still owns the production masking plan and mandatory independent
/// residual detector. A native partial scan is not a complete plan, and neither
/// an empty span list nor a successful render authorizes publication.
/// Both endpoints must be UTF-8 boundaries in this exact input.
pub fn mask_for_upload_with_utf8_byte_spans(
    text: &str,
    spans: impl FnOnce(&str) -> Result<Vec<Range<usize>>, OracleFailure>,
    finds_secret: impl FnMut(&str) -> Result<bool, OracleFailure>,
) -> MaskedText {
    mask_and_verify(text, spans, finds_secret, apply_byte_spans)
}

fn mask_and_verify(
    text: &str,
    spans: impl FnOnce(&str) -> Result<Vec<Range<usize>>, OracleFailure>,
    mut finds_secret: impl FnMut(&str) -> Result<bool, OracleFailure>,
    apply: impl FnOnce(&str, Vec<Range<usize>>) -> Result<String, OracleFailure>,
) -> MaskedText {
    let checked = || -> Result<String, OracleFailure> {
        if text.len() > MAX_FIELD_BYTES {
            return Err(OracleFailure);
        }
        let plan = spans(text)?;
        // An empty plan needs no character-index scan. The independent
        // residual detector must still inspect the original bytes first.
        let masked = if plan.is_empty() {
            Cow::Borrowed(text)
        } else {
            Cow::Owned(apply(text, plan)?)
        };
        if !finds_secret(&masked)? {
            return Ok(masked.into_owned());
        }
        let mut fallback = String::with_capacity(masked.len());
        visit_lines(&masked, |line| {
            if finds_secret(line)? {
                fallback.extend(line.chars().map(
                    |ch| {
                        if matches!(ch, '\r' | '\n') { ch } else { '*' }
                    },
                ));
            } else {
                fallback.push_str(line);
            }
            Ok(())
        })?;
        if finds_secret(&fallback)? {
            return Err(OracleFailure);
        }
        Ok(fallback)
    };
    MaskedText(checked().unwrap_or_else(|_| "***".into()))
}

/// Count the substrings used by Python's str.split() word budgets. Python
/// treats C0 U+001C through U+001F as whitespace in addition to White_Space.
pub fn python_word_count(text: &str) -> usize {
    text.split(|ch: char| ch.is_whitespace() || ('\x1c'..='\x1f').contains(&ch))
        .filter(|word| !word.is_empty())
        .count()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum OutboundSchema {
    V1,
    V2,
}

/// Owner-normalized Asia/Ulaanbaatar wall time. UTC offset conversion and
/// tzdata (including historical daylight saving) stay with the owner.
#[derive(Clone, Copy)]
pub struct CompactClock {
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
}

/// Prepare a schema-2 message heading with Python SegmentBuilder's labels,
/// including its exact fallback for an unknown role, provider or kind.
/// The heading still goes through the same required field-masking oracle.
pub fn compact_message_heading(
    role: &str,
    platform: &str,
    kind: &str,
    clock: Option<CompactClock>,
    spans: impl FnOnce(&str) -> Result<Vec<Range<usize>>, OracleFailure>,
    finds_secret: impl FnMut(&str) -> Result<bool, OracleFailure>,
) -> Result<MaskedText, RenderError> {
    let heading = compact_heading_text(role, platform, kind, clock)?;
    Ok(mask_for_upload(&heading, spans, finds_secret))
}

/// Formatting only: this result is not MaskedText or outbound authorization.
fn compact_heading_text(
    role: &str,
    platform: &str,
    kind: &str,
    clock: Option<CompactClock>,
) -> Result<String, RenderError> {
    let speaker = if role == "user" {
        "User"
    } else {
        match platform {
            "chatgpt" => "ChatGPT",
            "claude" => "Claude",
            "gemini" => "Gemini",
            "codex" => "Codex",
            "opencode" => "OpenCode",
            _ => "Assistant",
        }
    };
    let kind = match kind {
        "progress" => " Progress",
        "thinking_summary" => " Thinking",
        _ => "",
    };
    let heading = if let Some(CompactClock {
        month,
        day,
        hour,
        minute,
    }) = clock
    {
        let days = match month {
            2 => 29,
            4 | 6 | 9 | 11 => 30,
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            _ => return Err(RenderError::InvalidStructure),
        };
        if !(1..=days).contains(&day) || hour > 23 || minute > 59 {
            return Err(RenderError::InvalidStructure);
        }
        format!("### {speaker}{kind} | {month:02}-{day:02} {hour:02}:{minute:02}")
    } else {
        format!("### {speaker}{kind}")
    };
    Ok(heading)
}

pub struct ConversationMeta {
    /// Structural local ID, not an external account or provider identifier.
    pub id: String,
    pub platform: Option<MaskedText>,
    pub title: Option<MaskedText>,
    pub models: Vec<MaskedText>,
    pub created_at: Option<MaskedText>,
    pub updated_at: Option<MaskedText>,
}

pub struct OutboundMessage {
    pub conversation_id: String,
    pub sequence: u64,
    /// Checked owner heading; schema-2 callers may use compact_message_heading.
    pub heading: MaskedText,
    pub body: MaskedText,
}

pub struct OutboundSegment {
    pub schema: OutboundSchema,
    pub segment_id: String,
    /// Existing Python-produced outbound marker. Never supply the HMAC key.
    pub receipt: String,
    /// Output limit is additionally clamped by this module's fixed hard ceiling.
    pub max_bytes: usize,
    pub metadata: Vec<ConversationMeta>,
    /// In persisted segment_membership position order, not by conversation.
    pub messages: Vec<OutboundMessage>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderError {
    InvalidStructure,
    MissingMetadata,
    DuplicateSequence,
    OutputTooLarge,
}

struct Lines {
    output: String,
    max: usize,
    first: bool,
}

impl Lines {
    fn piece(&mut self, text: &str) -> Result<(), RenderError> {
        if text.len() > self.max.saturating_sub(self.output.len()) {
            return Err(RenderError::OutputTooLarge);
        }
        self.output.push_str(text);
        Ok(())
    }

    fn newline(&mut self) -> Result<(), RenderError> {
        if self.first {
            self.first = false;
        } else {
            self.piece("\n")?;
        }
        Ok(())
    }

    fn line(&mut self, text: &str) -> Result<(), RenderError> {
        self.newline()?;
        self.piece(text)
    }

    fn scalar(&mut self, text: Option<&str>) -> Result<(), RenderError> {
        if let Some(text) = text {
            // serde_json and Python ensure_ascii=False agree for UTF-8 strings.
            // Skip allocation for input that could not fit even unescaped.
            if text.len() > self.max.saturating_sub(self.output.len()) {
                return Err(RenderError::OutputTooLarge);
            }
            let quoted = serde_json::to_string(text).map_err(|_| RenderError::InvalidStructure)?;
            self.piece(&quoted)
        } else {
            self.piece("null")
        }
    }

    fn field(&mut self, key: &str, text: Option<&str>) -> Result<(), RenderError> {
        self.line(key)?;
        self.piece(": ")?;
        self.scalar(text)
    }

    fn metadata(&mut self, data: &ConversationMeta) -> Result<(), RenderError> {
        self.line("## ")?;
        self.piece(&data.id)?;
        self.line("")?;
        self.line("```yaml")?;
        self.field("conversation_id", Some(&data.id))?;
        self.field("platform", data.platform.as_ref().map(MaskedText::as_str))?;
        self.field("title", data.title.as_ref().map(MaskedText::as_str))?;
        self.line("models: [")?;
        for (index, model) in data.models.iter().enumerate() {
            if index != 0 {
                self.piece(", ")?;
            }
            self.scalar(Some(model.as_str()))?;
        }
        self.piece("]")?;
        self.field(
            "created_at",
            data.created_at.as_ref().map(MaskedText::as_str),
        )?;
        self.field(
            "updated_at",
            data.updated_at.as_ref().map(MaskedText::as_str),
        )?;
        self.line("```")?;
        self.line("")
    }
}

/// Render the common, bounded v1/v2 Markdown framing without selecting which
/// messages are authorized for outbound publication. The caller owns that proof.
/// Preserve each conversation's existing membership slots while sorting its rows
/// into canonical sequence, matching SegmentBuilder._render.
pub fn render_outbound(segment: &OutboundSegment) -> Result<String, RenderError> {
    render_outbound_framing(segment, MASKING_POLICY)
}

fn render_outbound_framing(
    segment: &OutboundSegment,
    outbound_policy: usize,
) -> Result<String, RenderError> {
    if segment.messages.len() > MAX_RENDER_ITEMS || segment.metadata.len() > MAX_RENDER_ITEMS {
        return Err(RenderError::OutputTooLarge);
    }
    if !segment
        .segment_id
        .strip_prefix("SEG-")
        .is_some_and(|digits| {
            (3..=20).contains(&digits.len()) && digits.bytes().all(|ch| ch.is_ascii_digit())
        })
        || segment.receipt.len() != 64
        || !segment
            .receipt
            .bytes()
            .all(|ch| ch.is_ascii_digit() || (b'a'..=b'f').contains(&ch))
    {
        return Err(RenderError::InvalidStructure);
    }

    let mut metadata = HashMap::new();
    for data in &segment.metadata {
        if !crate::structural_ids::canonical_conversation_id(&data.id)
            || metadata.insert(data.id.as_str(), data).is_some()
        {
            return Err(RenderError::InvalidStructure);
        }
    }
    let mut grouped = HashMap::<&str, Vec<&OutboundMessage>>::new();
    for message in &segment.messages {
        if !metadata.contains_key(message.conversation_id.as_str()) {
            return Err(RenderError::MissingMetadata);
        }
        grouped
            .entry(message.conversation_id.as_str())
            .or_default()
            .push(message);
    }
    for rows in grouped.values_mut() {
        // Consume the smallest sequence first with pop().
        rows.sort_unstable_by(|a, b| b.sequence.cmp(&a.sequence));
        if rows
            .windows(2)
            .any(|pair| pair[0].sequence == pair[1].sequence)
        {
            return Err(RenderError::DuplicateSequence);
        }
    }

    let mut lines = Lines {
        output: String::new(),
        max: segment.max_bytes.min(MAX_RENDER_BYTES),
        first: true,
    };
    lines.line("---")?;
    lines.line(match segment.schema {
        OutboundSchema::V1 => "schema: 1",
        OutboundSchema::V2 => "schema: 2",
    })?;
    lines.line("segment_id: ")?;
    lines.piece(&segment.segment_id)?;
    lines.line(&format!("masking_policy: {outbound_policy}"))?;
    lines.line("archive_receipt: ")?;
    lines.piece(&segment.receipt)?;
    lines.line("timezone: Asia/Ulaanbaatar")?;
    lines.line("---")?;
    lines.line("")?;
    lines.line("# ")?;
    lines.piece(&segment.segment_id)?;
    lines.line("")?;

    let mut previous = None;
    for slot in &segment.messages {
        let id = slot.conversation_id.as_str();
        let row = grouped
            .get_mut(id)
            .and_then(|rows| rows.pop())
            .ok_or(RenderError::InvalidStructure)?;
        if previous != Some(id) {
            lines.metadata(metadata.get(id).ok_or(RenderError::MissingMetadata)?)?;
            previous = Some(id);
        }
        lines.line(row.heading.as_str())?;
        lines.line("")?;
        lines.line(row.body.as_str())?;
        lines.line("")?;
        if segment.schema == OutboundSchema::V1 {
            lines.line("---")?;
            lines.line("")?;
        }
    }
    Ok(lines.output)
}

#[derive(Clone, Copy)]
pub struct SegmentLimits {
    pub target_words: usize,
    pub max_words: usize,
    pub max_active: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Assignment {
    Append,
    /// Open a segment; seal the previous open one first, if present.
    Open,
}

#[derive(Debug, PartialEq, Eq)]
pub struct AssignmentPlan {
    pub actions: Vec<Assignment>,
    /// An over-target open slot was closed, but no source slot was free.
    pub seal_after_last: bool,
    pub budget_exhausted: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PlanError {
    InvalidInput,
    OversizedMessage,
}

/// Plan body-word assignment only, without assigning IDs or modifying archives.
/// Python still owns row selection, rendered-source ceilings, metadata refresh,
/// rollback, retry/split, immutable snapshots, and remote source decisions.
pub fn plan_assignments(
    limits: SegmentLimits,
    mut active: usize,
    mut open_words: Option<usize>,
    pending_word_counts: &[usize],
) -> Result<AssignmentPlan, PlanError> {
    if limits.target_words == 0
        || limits.target_words > limits.max_words
        || !(2..=49).contains(&limits.max_active)
        || active > limits.max_active
        || pending_word_counts.len() > MAX_RENDER_ITEMS
        || open_words.is_some_and(|used| active == 0 || used > limits.max_words)
    {
        return Err(PlanError::InvalidInput);
    }
    if pending_word_counts
        .iter()
        .any(|&words| words > limits.max_words)
    {
        return Err(PlanError::OversizedMessage);
    }
    let mut plan = AssignmentPlan {
        actions: Vec::new(),
        seal_after_last: false,
        budget_exhausted: false,
    };
    for &words in pending_word_counts {
        let seal = open_words.is_some_and(|used| {
            used > 0 && (used > limits.target_words || words > limits.target_words - used)
        });
        if open_words.is_none() || seal {
            if active == limits.max_active {
                plan.seal_after_last = seal;
                plan.budget_exhausted = true;
                break;
            }
            active += 1;
            open_words = Some(words);
            plan.actions.push(Assignment::Open);
        } else if let Some(used) = open_words.as_mut() {
            // Fits the target, or an empty segment accepts one max-sized item.
            *used += words;
            plan.actions.push(Assignment::Append);
        }
    }
    Ok(plan)
}
