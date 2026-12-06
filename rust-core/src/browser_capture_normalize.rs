//! Stateless normalization for ordinary stable-ID ChatGPT/Claude browser
//! captures and the bounded visible Dot room projection. Unsupported records decline the entire batch before any writer
//! comes into play. The caller still checks the legacy oracle before commit.

use crate::native_discovery_envelope::capture_accounts;
use serde_json::{Value, json};
use std::collections::HashSet;

const MAX_RECORDS: usize = 100;
const MAX_NORMALIZED_ROWS: usize = 20_000;
const MAX_SMALL_VALUE_BYTES: usize = 1024;
const MAX_PARTS_PER_MESSAGE: usize = 4096;

fn string(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

fn at<'a>(record: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    record.and_then(|object| object.get(key))
}

fn text_is(value: Option<&Value>, text: &str) -> bool {
    value.and_then(Value::as_str) == Some(text)
}

fn nullable_string(value: Option<&Value>) -> bool {
    value.is_none_or(|value| value.is_null() || value.is_string())
}

// This scope admits only integer milliseconds in 1900..=2100, where
// CPython's double division plus datetime's microsecond rounding preserves
// every millisecond exactly. Other numeric dates retain compatibility.
fn timestamp(value: Option<&Value>) -> Option<Option<String>> {
    let Some(value) = value.filter(|value| value.is_number()) else {
        return Some(None);
    };
    let ms = value.as_i64()?;
    if !(-2_208_988_800_000..=4_102_444_800_000).contains(&ms) {
        return None;
    }
    let seconds = ms.div_euclid(1000);
    let micros = ms.rem_euclid(1000);
    let day_seconds = seconds.rem_euclid(86_400);
    let z = seconds.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_code = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_code + 2) / 5 + 1;
    let month = if month_code < 10 {
        month_code + 3
    } else {
        month_code - 9
    };
    let year = year + i64::from(month <= 2);
    let (hours, minutes, sec) = (day_seconds / 3600, day_seconds / 60 % 60, day_seconds % 60);
    Some(Some(format!(
        "{year:04}-{month:02}-{day:02}T{hours:02}:{minutes:02}:{sec:02}.{micros:03}Z"
    )))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Text,
    Progress,
    Thinking,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Progress => "progress",
            Self::Thinking => "thinking_summary",
        }
    }
    fn index(self) -> usize {
        self as usize
    }
}

struct Group {
    kind: Kind,
    text: String,
    update: Option<String>,
}

fn groups(message: &Value, meta: Option<&Value>) -> Option<Vec<Group>> {
    let mut groups: Vec<Group> = Vec::new();
    if let Some(parts) = message
        .get("parts")
        .and_then(Value::as_array)
        .filter(|value| !value.is_empty())
    {
        for part in parts {
            if text_is(part.get("visibility"), "hidden")
                || part.get("synthetic").and_then(Value::as_bool) == Some(true)
                || part.get("ignored").and_then(Value::as_bool) == Some(true)
            {
                continue;
            }
            let Some(text) = string(part.get("text")) else {
                continue;
            };
            let kind = match part.get("type").and_then(Value::as_str) {
                Some("text") if text_is(at(meta, "kind"), "progress") => Kind::Progress,
                Some("text") => Kind::Text,
                Some("thinking") if text_is(part.get("visibility"), "ui") => Kind::Thinking,
                _ => continue,
            };
            let update = timestamp(part.get("updatedAt"))?;
            if let Some(previous) = groups.last_mut().filter(|previous| previous.kind == kind) {
                previous.text.push_str(text);
                if update > previous.update {
                    previous.update = update;
                }
            } else {
                groups.push(Group {
                    kind,
                    text: text.to_owned(),
                    update,
                });
            }
        }
    } else if let Some(content) = string(message.get("content")) {
        let kind = match at(meta, "kind") {
            None => Some(Kind::Text),
            Some(value) if value.as_str() == Some("text") => Some(Kind::Text),
            Some(value) if value.as_str() == Some("progress") => Some(Kind::Progress),
            Some(value)
                if value.as_str() == Some("thinking_summary")
                    && text_is(at(meta, "visibility"), "ui") =>
            {
                Some(Kind::Thinking)
            }
            Some(value) if value.is_array() || value.is_object() => return None,
            _ => None,
        };
        if let Some(kind) = kind {
            groups.push(Group {
                kind,
                text: content.to_owned(),
                update: None,
            });
        }
    }
    Some(groups)
}

fn emit_messages(
    raw: &Value,
    messages: &mut Vec<Value>,
    models: &mut Vec<String>,
    remaining: usize,
) -> Option<()> {
    let items = raw.get("messages")?.as_array()?;
    if items.len() > MAX_NORMALIZED_ROWS {
        return None;
    }
    let mut emitted = HashSet::new();
    for message in items {
        let meta = message.get("metadata").filter(|value| !value.is_null());
        let parts = message.get("parts").filter(|value| !value.is_null());
        // Validation precedes all visibility checks, including excluded roles.
        if !message.is_object()
            || !nullable_string(message.get("content"))
            || meta.is_some_and(|value| !value.is_object())
            || parts.is_some_and(|value| {
                value.as_array().is_none_or(|p| {
                    p.len() > MAX_PARTS_PER_MESSAGE
                        || p.iter()
                            .any(|part| !part.is_object() || !nullable_string(part.get("text")))
                })
            })
        {
            return None;
        }
        let role = match message.get("role") {
            Some(value) if value.is_array() || value.is_object() => return None,
            Some(value) if matches!(value.as_str(), Some("user" | "assistant")) => {
                value.as_str()?
            }
            _ => continue,
        };
        if text_is(at(meta, "visibility"), "hidden")
            || text_is(at(meta, "source"), "response_item.agent_message")
        {
            continue;
        }
        let channel = at(meta, "channel");
        if channel.is_some_and(|value| value.is_array() || value.is_object()) {
            return None;
        }
        if matches!(
            channel.and_then(Value::as_str),
            Some("analysis" | "justify" | "confidence")
        ) {
            continue;
        }
        let model = string(message.get("model"));
        let native_id = string(message.get("clientId"))
            .or_else(|| string(at(meta, "id")))
            .or_else(|| string(message.get("id")))?;
        if native_id.len() > MAX_SMALL_VALUE_BYTES
            || model.is_some_and(|value| value.len() > MAX_SMALL_VALUE_BYTES)
        {
            return None;
        }
        let mut ordinals = [0; 3];
        for group in groups(message, meta)? {
            if messages.len() == remaining {
                return None;
            }
            let ordinal = &mut ordinals[group.kind.index()];
            let label = group.kind.label();
            let group_id = if *ordinal == 0
                && (group.kind != Kind::Thinking || text_is(at(meta, "kind"), label))
            {
                native_id.to_owned()
            } else {
                format!("{native_id}:{label}:{ordinal}")
            };
            *ordinal += 1;
            if !emitted.insert(group_id.clone()) {
                return None;
            }
            let mut row = json!({
                "native_id":group_id, "sequence":messages.len()+1, "role":role,
                "kind":label, "text":group.text, "timestamp":timestamp(message.get("createdAt"))?,
            });
            if let Some(updated) = timestamp(message.get("updatedAt"))?.max(group.update) {
                row["updated_at"] = Value::String(updated);
            }
            if let Some(model) = model {
                row["model"] = json!(model);
                if !models.iter().any(|item| item == model) {
                    models.push(model.to_owned());
                }
            }
            messages.push(row);
        }
    }
    Some(())
}

fn opaque_dot_id(id: &str) -> bool {
    let segment = |value: &str| {
        !value.is_empty()
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    };
    !id.is_empty()
        && id.len() <= 256
        && match id.split_once('~') {
            Some((left, right)) => segment(left) && segment(right),
            None => segment(id),
        }
}

/// Admit the provider's visibleText() projection rather than a raw room
/// payload. capture_accounts() separately verifies the canonical room
/// namespace, exact room URL, and the verified account/principal binding.
fn canonical_dot_projection(raw: &Value) -> bool {
    let principal = raw
        .get("metadata")
        .and_then(|metadata| metadata.get("capturePrincipal"))
        .and_then(Value::as_array);
    if !text_is(raw.get("provider"), "openai")
        || !raw.get("model").is_none_or(Value::is_null)
        || !principal.is_some_and(|pair| {
            pair.len() == 2
                && pair.iter().all(|entry| {
                    entry
                        .as_str()
                        .is_some_and(|text| !text.is_empty() && text.len() <= 160)
                })
        })
    {
        return false;
    }
    raw.get("messages")
        .and_then(Value::as_array)
        .is_some_and(|messages| {
            messages.iter().all(|message| {
                message.as_object().is_some_and(|fields| {
                    fields.keys().all(|key| {
                        matches!(
                            key.as_str(),
                            "role" | "content" | "createdAt" | "updatedAt" | "model" | "metadata"
                        )
                    })
                }) && matches!(
                    message.get("role").and_then(Value::as_str),
                    Some("user" | "assistant")
                ) && string(message.get("content")).is_some()
                    && message
                        .get("createdAt")
                        .and_then(Value::as_i64)
                        .is_some_and(|ms| ms >= 0)
                    && message.get("updatedAt").is_none_or(|value| {
                        value.is_null() || value.as_i64().is_some_and(|ms| ms >= 0)
                    })
                    && message.get("model").is_none_or(Value::is_null)
                    && message
                        .get("metadata")
                        .and_then(Value::as_object)
                        .is_some_and(|metadata| {
                            metadata.len() == 1
                                && metadata
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .is_some_and(opaque_dot_id)
                        })
            })
        })
}

// A second parser for the narrower no-Python write route. Unlike the
// compatibility parser, this normal serde DTO rejects duplicate named
// fields and does not accept any unknown or role/privacy-bearing extension.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)] // These types are checked by serde, not read afterwards.
struct DirectDotPacket {
    source: String,
    adapter: String,
    account: Option<String>,
    archive_instance_id: String,
    conversations: Vec<DirectDotConversation>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[allow(dead_code)]
struct DirectDotConversation {
    external_id: String,
    title: Option<String>,
    created_at: Option<i64>,
    updated_at: Option<i64>,
    model: Option<String>,
    provider: String,
    metadata: DirectDotConversationMetadata,
    messages: Vec<DirectDotMessage>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[allow(dead_code)]
struct DirectDotConversationMetadata {
    url: String,
    account_id: String,
    capture_principal: [String; 2],
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[allow(dead_code)]
struct DirectDotMessage {
    role: String,
    content: String,
    created_at: i64,
    updated_at: Option<i64>,
    model: Option<String>,
    metadata: DirectDotMessageMetadata,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct DirectDotMessageMetadata {
    id: String,
}

/// Explicitly recognized visible Dot wire messages only. The general
/// normalizer additionally proves namespace, exact room URL, principal,
/// stable source IDs, capture size and duplicate-message rejection.
pub fn normalize_direct_dot_capture(body: &[u8]) -> Option<Vec<Value>> {
    let shape: DirectDotPacket = serde_json::from_slice(body).ok()?;
    if shape.adapter != "dot-web" || shape.source != "dot-web" {
        return None;
    }
    normalize_basic_capture(&serde_json::from_slice(body).ok()?)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct DirectChatGptPacket {
    source: String,
    adapter: String,
    account: Option<String>,
    archive_instance_id: String,
    conversations: Vec<DirectChatGptConversation>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[allow(dead_code)]
struct DirectChatGptConversation {
    external_id: String,
    title: Option<String>,
    created_at: Option<i64>,
    updated_at: Option<i64>,
    model: Option<String>,
    provider: String,
    metadata: DirectDotConversationMetadata,
    messages: Vec<DirectChatGptMessage>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[allow(dead_code)]
struct DirectChatGptMessage {
    role: String,
    content: String,
    created_at: Option<i64>,
    model: Option<String>,
    metadata: DirectChatGptMessageMetadata,
    parts: Vec<DirectChatGptTextPart>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DirectChatGptMessageMetadata {
    id: String,
    kind: Option<String>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DirectChatGptTextPart {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    text: String,
}

fn stable_ascii_id(value: &str) -> bool {
    (1..=256).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn canonical_part_id(value: &str) -> bool {
    value.strip_prefix("p-").is_some_and(|counter| {
        (1..=24).contains(&counter.len())
            && !counter.starts_with('0')
            && counter.bytes().all(|byte| byte.is_ascii_digit())
    })
}

/// Simple ordinary ChatGPT adapter output: native stable ID, exact /c/ URL,
/// verified account and plain ordered visible parts only. Reasoning, unknown
/// visibility metadata, derived IDs and workspace source variants do not
/// select this direct writer path.
pub fn normalize_direct_chatgpt_capture(body: &[u8]) -> Option<Vec<Value>> {
    let shape: DirectChatGptPacket = serde_json::from_slice(body).ok()?;
    if shape.adapter != "chatgpt-web"
        || shape.source != "chatgpt-web"
        || shape.conversations.is_empty()
        || shape.conversations.len() > MAX_RECORDS
    {
        return None;
    }
    for record in &shape.conversations {
        if record.provider != "openai"
            || !stable_ascii_id(&record.external_id)
            || record.metadata.url != format!("https://chatgpt.com/c/{}", record.external_id)
            || record.messages.is_empty()
            || record.messages.len() > MAX_NORMALIZED_ROWS
            || record.model.as_deref()
                != record
                    .messages
                    .iter()
                    .rev()
                    .find_map(|message| message.model.as_deref().filter(|model| !model.is_empty()))
        {
            return None;
        }
        for message in &record.messages {
            if !matches!(message.role.as_str(), "user" | "assistant")
                || !stable_ascii_id(&message.metadata.id)
                || !matches!(message.metadata.kind.as_deref(), None | Some("progress"))
                || message.content.is_empty()
                || message.parts.is_empty()
                || message.parts.len() > MAX_PARTS_PER_MESSAGE
                || message.parts.iter().any(|part| {
                    part.kind != "text" || part.text.is_empty() || !canonical_part_id(&part.id)
                })
                || !message
                    .content
                    .bytes()
                    .eq(message.parts.iter().flat_map(|part| part.text.bytes()))
            {
                return None;
            }
        }
    }
    // The general normalizer checks verified principal/account, message ID
    // uniqueness and compatibility of source clocks before any write.
    normalize_basic_capture(&serde_json::from_slice(body).ok()?)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct DirectClaudePacket {
    source: String,
    adapter: String,
    account: Option<String>,
    archive_instance_id: String,
    conversations: Vec<DirectClaudeConversation>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[allow(dead_code)]
struct DirectClaudeConversation {
    external_id: String,
    title: Option<String>,
    created_at: Option<i64>,
    updated_at: Option<i64>,
    model: Option<String>,
    provider: String,
    metadata: DirectClaudeConversationMetadata,
    messages: Vec<DirectClaudeMessage>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[allow(dead_code)]
struct DirectClaudeConversationMetadata {
    url: String,
    org_id: String,
    capture_principal: [String; 2],
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[allow(dead_code)]
struct DirectClaudeMessage {
    role: String,
    content: String,
    created_at: Option<i64>,
    model: Option<String>,
    metadata: DirectDotMessageMetadata,
    parts: Vec<DirectChatGptTextPart>,
}

fn claude_group_matches(source: &str, org: &str) -> bool {
    if source == "claude-web" {
        return true;
    }
    let Some(suffix) = source.strip_prefix("claude-web-") else {
        return false;
    };
    // Provider common.js shortId(): remove every non-ASCII alphanumeric,
    // keep the first eight, and lowercase. The routing label is not an
    // archive account identity; the verified principal remains authoritative.
    let expected: String = org
        .bytes()
        .filter(u8::is_ascii_alphanumeric)
        .take(8)
        .map(|value| char::from(value.to_ascii_lowercase()))
        .collect();
    !expected.is_empty() && suffix == expected
}

/// Canonical Claude API plain-text projection. Provider toMs() has already
/// converted dates to integral wire milliseconds (or null for unknown);
/// readings from DOM/incomplete, reasoning or noncanonical captures keep compatibility.
/// Multiple ordinary text parts are admitted only with their original
/// contiguous adapter counter and exact contents in source order.
pub fn normalize_direct_claude_capture(body: &[u8]) -> Option<Vec<Value>> {
    let shape: DirectClaudePacket = serde_json::from_slice(body).ok()?;
    if shape.adapter != "claude-web"
        || shape.conversations.is_empty()
        || shape.conversations.len() > MAX_RECORDS
    {
        return None;
    }
    for record in &shape.conversations {
        if record.provider != "anthropic"
            || !claude_group_matches(&shape.source, &record.metadata.org_id)
            || !stable_ascii_id(&record.external_id)
            || record.metadata.url != format!("https://claude.ai/chat/{}", record.external_id)
            || record.messages.is_empty()
            || record.messages.len() > MAX_NORMALIZED_ROWS
        {
            return None;
        }
        let mut seen_parts = HashSet::new();
        for message in &record.messages {
            if !matches!(message.role.as_str(), "user" | "assistant")
                || !stable_ascii_id(&message.metadata.id)
                || message.content.is_empty()
                || message.parts.is_empty()
                || message.parts.len() > MAX_PARTS_PER_MESSAGE
                || !message
                    .content
                    .bytes()
                    .eq(message.parts.iter().flat_map(|part| part.text.bytes()))
            {
                return None;
            }
            let mut previous_part = None::<u128>;
            for part in &message.parts {
                if part.kind != "text"
                    || part.text.is_empty()
                    || !canonical_part_id(&part.id)
                    || !seen_parts.insert(part.id.as_str())
                {
                    return None;
                }
                // textPart() assigns p-N synchronously within a message.
                // Refuse any unexplained gap or reordering in this visible
                // projection; early provider privacy filtering is unchanged.
                let current = part.id.strip_prefix("p-")?.parse::<u128>().ok()?;
                if previous_part.is_some_and(|last| last.checked_add(1) != Some(current)) {
                    return None;
                }
                previous_part = Some(current);
            }
        }
    }
    // Existing verifier binds the already projected account and marks
    // duplicate IDs, incompatibly ranged clocks and malformed rows out of scope.
    normalize_basic_capture(&serde_json::from_slice(body).ok()?)
}

/// Basic Rust-normalized records, or compatibility-only when an independent
/// scope fence does not cover source IDs, timestamps, adapter or shapes.
pub fn normalize_basic_capture(packet: &Value) -> Option<Vec<Value>> {
    let adapter = packet.get("adapter")?.as_str()?;
    let platform = match adapter {
        "chatgpt-web" | "dot-web" => "chatgpt",
        "claude-web" => "claude",
        _ => return None,
    };
    let source = packet.get("source")?.as_str()?;
    if !(1..=128).contains(&source.len())
        || ((adapter == "dot-web") != (source == "dot-web"))
        || source
            .bytes()
            .any(|b| !b.is_ascii_alphanumeric() && !matches!(b, b'_' | b'-'))
    {
        return None;
    }
    let raw = packet
        .get("conversations")?
        .as_array()
        .filter(|records| records.len() <= MAX_RECORDS)?;
    let accounts = capture_accounts(packet)?;
    let mut normalized = Vec::with_capacity(raw.len());
    let mut remaining = MAX_NORMALIZED_ROWS;
    for (raw, (slot, principal)) in raw.iter().zip(accounts) {
        if !raw.is_object()
            || ["title", "workspace", "externalId"]
                .iter()
                .any(|&key| !nullable_string(raw.get(key)))
        {
            return None;
        }
        if adapter == "dot-web" && !canonical_dot_projection(raw) {
            return None;
        }
        let metadata = raw.get("metadata");
        let account = match principal {
            Some(hash) => format!("browser-principal-v1:{hash}"),
            None => [
                at(metadata, "accountId"),
                at(metadata, "orgId"),
                raw.get("account"),
                packet.get("account"),
                packet.get("source"),
            ][slot]?
                .as_str()?
                .to_owned(),
        };
        let mut messages = Vec::new();
        let mut models = Vec::new();
        emit_messages(raw, &mut messages, &mut models, remaining)?;
        remaining -= messages.len();
        if let Some(model) =
            string(raw.get("model")).filter(|model| !models.iter().any(|item| item == model))
        {
            models.push(model.to_owned());
        }
        normalized.push(json!({
            "platform": platform, "account": account,
            "external_id": string(raw.get("externalId"))?, "title": string(raw.get("title")),
            "project": string(raw.get("workspace")), "models": models,
            "created_at": timestamp(raw.get("createdAt"))?, "updated_at": timestamp(raw.get("updatedAt"))?,
            "source_url": string(at(metadata, "url")), "messages": messages,
        }));
    }
    Some(normalized)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamp_covers_leap_date_and_pre_epoch_milliseconds() {
        assert_eq!(
            timestamp(Some(&json!(951_782_400_123i64))),
            Some(Some("2000-02-29T00:00:00.123Z".into()))
        );
        assert_eq!(
            timestamp(Some(&json!(-1))),
            Some(Some("1969-12-31T23:59:59.999Z".into()))
        );
        assert_eq!(timestamp(Some(&json!(1.25))), None);
    }

    #[test]
    fn stable_ids_redaction_groups_and_replay() {
        let packet = json!({
            "adapter":"chatgpt-web", "source":"browser",
            "conversations":[{"externalId":"one", "model":"header-model", "messages":[
                {"id":"source-id", "role":"assistant", "model":"shown-model", "metadata":{"id":"correct-id"},
                 "createdAt":0,"updatedAt":25,"parts":[
                    {"type":"text","text":"uno\u{0000}","updatedAt":24},
                    {"type":"thinking","text":"secret"},
                    {"type":"text","text":"Монгол","updatedAt":26},
                    {"type":"thinking","text":"visible","visibility":"ui"},
                    {"type":"text","text":" end "}]},
                {"role":"assistant","content":"secret","metadata":{"channel":"analysis"}}
            ]}]
        });
        let normalized = normalize_basic_capture(&packet).unwrap();
        let rows = normalized[0]["messages"].as_array().unwrap();
        assert_eq!(normalized[0]["account"], "browser");
        assert_eq!(
            normalized[0]["models"],
            json!(["shown-model", "header-model"])
        );
        assert_eq!(rows[0]["text"], "uno\u{0000}Монгол");
        assert_eq!(rows[0]["native_id"], "correct-id");
        assert_eq!(rows[0]["updated_at"], "1970-01-01T00:00:00.026Z");
        assert_eq!(rows[1]["native_id"], "correct-id:thinking_summary:0");
        assert_eq!(rows[2]["native_id"], "correct-id:text:1");
        assert_eq!(normalize_basic_capture(&packet).unwrap(), normalized);
    }

    #[test]
    fn incomplete_or_unsupported_batch_declines_as_a_unit() {
        let base = json!({
            "adapter":"claude-web", "source":"browser",
            "conversations":[{"externalId":"one", "messages":[
                {"id":"stable","role":"assistant","content":"visible"}
            ]}]
        });
        assert!(normalize_basic_capture(&base).is_some());
        let mut invalid = base.clone();
        invalid["conversations"][0]["messages"][0]["id"] = Value::Null;
        assert!(normalize_basic_capture(&invalid).is_none());
        invalid = base.clone();
        invalid["conversations"][0]["messages"][0]["createdAt"] = json!(1.2);
        assert!(normalize_basic_capture(&invalid).is_none());
        invalid = base;
        invalid["adapter"] = json!("dot-web");
        assert!(normalize_basic_capture(&invalid).is_none());
    }
    #[test]
    fn dot_scope_requires_exact_room_binding_and_visible_stable_projection() {
        let room = format!("{}~{}", "a".repeat(64), "b".repeat(32));
        let base = json!({
            "adapter":"dot-web", "source":"dot-web", "archive_instance_id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "conversations":[{"externalId":format!("dot:{room}"), "provider":"openai",
                "metadata":{"url":format!("https://chatgpt.com/dots/{room}"),
                    "accountId":"account","capturePrincipal":["user","account"]},
                "messages":[{"role":"assistant","createdAt":1,"updatedAt":null,"model":null,
                    "content":"Visible Dot text","metadata":{"id":"stable~source"}}]}]
        });
        let plan = normalize_basic_capture(&base).unwrap();
        let bytes = serde_json::to_vec(&base).unwrap();
        assert_eq!(normalize_direct_dot_capture(&bytes).unwrap(), plan);
        let duplicate = String::from_utf8(bytes).unwrap().replacen(
            r#""adapter":"dot-web""#,
            r#""adapter":"dot-web","adapter":"dot-web""#,
            1,
        );
        assert!(normalize_direct_dot_capture(duplicate.as_bytes()).is_none());
        let mut unknown = base.clone();
        unknown["conversations"][0]["metadata"]["unrecognized"] = json!(true);
        assert!(normalize_direct_dot_capture(&serde_json::to_vec(&unknown).unwrap()).is_none());

        assert_eq!(plan[0]["platform"], "chatgpt");
        assert_eq!(plan[0]["messages"][0]["native_id"], "stable~source");
        assert!(
            plan[0]["account"]
                .as_str()
                .unwrap()
                .starts_with("browser-principal-v1:")
        );
        for key in ["url", "capturePrincipal", "accountId"] {
            let mut invalid = base.clone();
            invalid["conversations"][0]["metadata"][key] = json!("forged");
            assert!(normalize_basic_capture(&invalid).is_none());
        }
        for invalid_id in ["derived:fake:0", "double~separator~id", "not stable"] {
            let mut invalid = base.clone();
            invalid["conversations"][0]["messages"][0]["metadata"]["id"] = json!(invalid_id);
            assert!(normalize_basic_capture(&invalid).is_none());
        }
        let mut raw = base;
        raw["conversations"][0]["messages"][0]["metadata"]["visibility"] = json!("hidden");
        assert!(normalize_basic_capture(&raw).is_none());
    }
    #[test]
    fn direct_chatgpt_rejects_unsupported_scope_before_authenticating_a_write() {
        let base = json!({
            "adapter":"chatgpt-web","source":"chatgpt-web","archive_instance_id":"a".repeat(32),
            "conversations":[{
                "externalId":"chat-id","provider":"openai","model":"visible-model",
                "metadata":{"url":"https://chatgpt.com/c/chat-id","accountId":"account",
                    "capturePrincipal":["user","account"]},
                "messages":[{"role":"assistant","content":"Hey!","model":"visible-model","createdAt":12,
                    "metadata":{"id":"stable-1"},
                    "parts":[{"type":"text","text":"Hey","id":"p-1"},{"type":"text","text":"!","id":"p-2"}]}]
            }]
        });
        let admit =
            |packet: &Value| normalize_direct_chatgpt_capture(&serde_json::to_vec(packet).unwrap());
        let result = admit(&base).unwrap();
        assert_eq!(result[0]["messages"][0]["native_id"], "stable-1");
        assert_eq!(result[0]["messages"][0]["text"], "Hey!");
        for (path, value) in [
            ("/source", json!("chatgpt-web-workspace")),
            (
                "/conversations/0/metadata/url",
                json!("https://chatgpt.com/c/different"),
            ),
            ("/conversations/0/metadata/accountId", json!("wrong")),
            ("/conversations/0/messages/0/metadata/id", json!("record:1")),
            (
                "/conversations/0/messages/0/parts/0/type",
                json!("thinking"),
            ),
            ("/conversations/0/messages/0/content", json!("different")),
            ("/conversations/0/messages/0/createdAt", json!(12.5)),
        ] {
            let mut altered = base.clone();
            *altered.pointer_mut(path).unwrap() = value;
            assert!(admit(&altered).is_none());
        }
        let mut hidden = base.clone();
        hidden["conversations"][0]["messages"][0]["metadata"]["visibility"] = json!("hidden");
        assert!(admit(&hidden).is_none());
        let mut duplicates = base;
        let first = duplicates["conversations"][0]["messages"][0].clone();
        duplicates["conversations"][0]["messages"]
            .as_array_mut()
            .unwrap()
            .push(first);
        assert!(admit(&duplicates).is_none());
    }
    #[test]
    fn direct_claude_preserves_org_clock_and_rejects_incomplete_or_richer_projection() {
        let base = json!({
            "adapter":"claude-web","source":"claude-web","archive_instance_id":"a".repeat(32),
            "conversations":[{
                "externalId":"claude-stable-chat","provider":"anthropic","model":null,
                "createdAt":1700000000123i64,"updatedAt":1700000000456i64,
                "metadata":{"url":"https://claude.ai/chat/claude-stable-chat","orgId":"org-verified",
                    "capturePrincipal":["user","org-verified"]},
                "messages":[{"role":"assistant","content":"Visible answer","model":"claude-a",
                    "createdAt":1700000000123i64,"metadata":{"id":"native-1"},
                    "parts":[{"type":"text","text":"Visible answer","id":"p-1"}]}]
            }]
        });
        let admit =
            |packet: &Value| normalize_direct_claude_capture(&serde_json::to_vec(packet).unwrap());
        let record = &admit(&base).unwrap()[0];
        assert_eq!(record["created_at"], "2023-11-14T22:13:20.123Z");
        assert_eq!(record["updated_at"], "2023-11-14T22:13:20.456Z");
        assert_eq!(record["messages"][0]["native_id"], "native-1");
        assert_eq!(record["models"], json!(["claude-a"]));
        let mut grouped = base.clone();
        grouped["source"] = json!("claude-web-oRgVerIF");
        assert!(admit(&grouped).is_none());
        grouped["source"] = json!("claude-web-orgverif");
        assert_eq!(&admit(&grouped).unwrap()[0], record);
        grouped["conversations"][0]["metadata"]["orgId"] = json!("AnotherOrg");
        assert!(admit(&grouped).is_none());

        for (path, value) in [
            ("/source", json!("claude-web-workspace")),
            (
                "/conversations/0/metadata/url",
                json!("https://claude.ai/chat/another"),
            ),
            ("/conversations/0/metadata/orgId", json!("wrong")),
            ("/conversations/0/metadata/capturePrincipal", Value::Null),
            ("/conversations/0/messages/0/metadata/id", json!("record:1")),
            (
                "/conversations/0/messages/0/createdAt",
                json!("2023-11-14T22:13:20.123Z"),
            ),
            ("/conversations/0/messages/0/createdAt", json!(5.5)),
            (
                "/conversations/0/messages/0/parts",
                json!([{"type":"text","id":"p-1","text":"Visible "},{"type":"text","id":"p-3","text":"answer"}]),
            ),
            (
                "/conversations/0/messages/0/parts/0/type",
                json!("thinking"),
            ),
        ] {
            let mut altered = base.clone();
            *altered.pointer_mut(path).unwrap() = value;
            assert!(admit(&altered).is_none());
        }
        let mut multipart = base.clone();
        multipart["conversations"][0]["messages"][0]["parts"] = json!([
            {"type":"text","id":"p-1","text":"Visible "},
            {"type":"text","id":"p-2","text":"answer"},
        ]);
        assert_eq!(&admit(&multipart).unwrap()[0], record);
        for (key, value) in [
            ("visibility", json!("hidden")),
            ("synthetic", json!(true)),
            ("ignored", json!(true)),
        ] {
            let mut enriched = multipart.clone();
            enriched["conversations"][0]["messages"][0]["parts"][0][key] = value;
            assert!(admit(&enriched).is_none());
        }
        multipart["conversations"][0]["messages"][0]["parts"][1]["id"] = json!("p-1");
        assert!(admit(&multipart).is_none());
        let mut incomplete_dom = base.clone();
        incomplete_dom["conversations"][0]["incomplete"] = json!(true);
        assert!(admit(&incomplete_dom).is_none());
        let mut unknown_clock = base;
        unknown_clock["conversations"][0]["messages"][0]["createdAt"] = Value::Null;
        assert!(admit(&unknown_clock).unwrap()[0]["messages"][0]["timestamp"].is_null());
    }
    #[test]
    fn gemini_native_and_positional_fallback_ids_remain_compatibility_only() {
        let mut packet = json!({
            "adapter":"gemini", "source":"gemini-web", "archive_instance_id":"a".repeat(32),
            "conversations":[{"externalId":"sample", "provider":"google",
                "metadata":{"url":"https://gemini.google.com/app/sample","accountId":"gemini-session-synthetic"},
                "messages":[{"role":"user","content":"Visible input","createdAt":null,
                    "metadata":{"id":"record:1:user"},
                    "parts":[{"id":"p-1","type":"text","text":"Visible input"}]}]}]
        });
        for id in ["record:1:user", "opaque-native-turn:user"] {
            packet["conversations"][0]["messages"][0]["metadata"]["id"] = json!(id);
            let body = serde_json::to_vec(&packet).unwrap();
            assert!(normalize_direct_chatgpt_capture(&body).is_none());
            assert!(normalize_direct_claude_capture(&body).is_none());
            assert!(normalize_direct_dot_capture(&body).is_none());
        }
    }
}
