//! Exact visible projection for an explicit, closed Codex JSONL file.
//! Source witnesses and writer admission remain separate from parsing.
use super::{
    DetachedImportError, Result,
    codex_first_rollout::{capture_closed_rollout, sealed_archive_packet},
    opencode_json_decode::{iso, scalar},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::HashSet, path::PathBuf};

const NO: DetachedImportError = DetachedImportError::RequiresReconciliation;
const MAX_RECORDS: usize = 4096;

// Admit canonical UTC seconds or milliseconds in the verified epoch range.
fn clock(value: &str) -> Result<u64> {
    let bytes = value.as_bytes();
    if !(bytes.len() == 20 || bytes.len() == 24) || bytes.last() != Some(&b'Z') {
        return Err(NO);
    }
    for (i, ch) in bytes.iter().copied().enumerate() {
        if i == bytes.len() - 1 {
            continue;
        }
        let valid = match i {
            4 | 7 => ch == b'-',
            10 => ch == b'T',
            13 | 16 => ch == b':',
            19 => ch == b'.',
            _ => ch.is_ascii_digit(),
        };
        if !valid {
            return Err(NO);
        }
    }
    let micros = crate::storage::aware_timestamp_micros(value).ok_or(NO)?;
    let milliseconds = u64::try_from(micros / 1000).map_err(|_| NO)?;
    iso(milliseconds)?;
    Ok(milliseconds)
}

// ECMAScript WhiteSpace + LineTerminator.
fn js_whitespace(ch: char) -> bool {
    matches!(ch,
        '\u{9}'..='\u{d}' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' |
        '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}'
    )
}

fn title(text: &str) -> Option<String> {
    let collapsed = text
        .split(js_whitespace)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if collapsed.chars().count() > 80 {
        Some(collapsed.chars().take(77).chain("...".chars()).collect())
    } else {
        scalar(Some(collapsed))
    }
}

fn identity(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 256
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

fn ambiguous_bootstrap(text: &str) -> bool {
    [
        "<INSTRUCTIONS",
        "<environment_context",
        "<permissions instructions",
        "<available_deferred_tools",
        "<available_skills",
        "<SYSTEM_PROMPT",
        "<codex_internal_context",
        "# AGENTS.md",
    ]
    .iter()
    .any(|prefix| text.contains(prefix))
}

fn hidden(value: &Value) -> bool {
    value.get("visibility").and_then(Value::as_str) == Some("hidden")
        || value.get("synthetic").and_then(Value::as_bool) == Some(true)
        || value.get("ignored").and_then(Value::as_bool) == Some(true)
}

fn optional_string(value: &Value, field: &str) -> Result<Option<String>> {
    match value.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(scalar(Some(s.clone()))),
        _ => Err(NO),
    }
}

fn body(value: &Value, field: &str, summary: bool) -> Result<String> {
    let parts = match value.get(field) {
        None | Some(Value::Null) => return Ok(String::new()),
        Some(Value::Array(parts)) => parts,
        _ => return Err(NO),
    };
    let mut text = String::new();
    for part in parts {
        if hidden(part) {
            continue;
        }
        let kind = part.get("type").and_then(Value::as_str);
        if (summary && kind == Some("summary_text"))
            || (!summary && matches!(kind, Some("input_text" | "output_text" | "text")))
        {
            if let Some(s) = part.get("text").and_then(Value::as_str) {
                text.push_str(s);
            }
        }
    }
    Ok(text)
}

pub(super) fn decode(raw: &[u8]) -> Result<Vec<Value>> {
    let text = std::str::from_utf8(raw).map_err(|_| NO)?;
    let mut meta = None;
    let mut current_model = None::<String>;
    let mut latest = None;
    let mut first_user = None::<String>;
    let mut models = Vec::new();
    let mut messages = Vec::new();
    let mut ids = HashSet::new();
    let mut count = 0;
    for line in text.lines() {
        if line.trim_matches(js_whitespace).is_empty() {
            continue;
        }
        count += 1;
        if count > MAX_RECORDS {
            return Err(NO);
        }
        let record: Value = serde_json::from_str(line).map_err(|_| NO)?;
        let Some(kind) = record.get("type").and_then(Value::as_str) else {
            // The adapter ignores records with no type.
            continue;
        };
        let seconds = clock(record.get("timestamp").and_then(Value::as_str).ok_or(NO)?)?;
        latest = latest.max(Some(seconds));
        let payload = &record["payload"];
        match kind {
            "session_meta" if count == 1 => {
                let session = payload
                    .get("meta")
                    .filter(|v| !v.is_null())
                    .unwrap_or(payload);
                if !session
                    .get("id")
                    .and_then(Value::as_str)
                    .is_some_and(identity)
                {
                    return Err(NO);
                }
                // Subagent sessions are not independent user transcripts.
                if session
                    .get("source")
                    .and_then(Value::as_object)
                    .is_some_and(|source| source.contains_key("subagent"))
                {
                    return Err(NO);
                }
                meta = Some(session.clone());
            }
            "session_meta" => return Err(NO),
            "turn_context" if meta.is_some() => {
                if let Some(model) = optional_string(payload, "model")? {
                    current_model = Some(model);
                }
            }
            "response_item" if meta.is_some() => {
                if hidden(payload) {
                    continue;
                }
                let (role, kind, text) = match payload.get("type").and_then(Value::as_str) {
                    Some("message") => {
                        let Some(role @ ("user" | "assistant")) =
                            payload.get("role").and_then(Value::as_str)
                        else {
                            continue;
                        };
                        let channel = optional_string(payload, "channel")?;
                        let recipient = optional_string(payload, "recipient")?;
                        if channel
                            .as_deref()
                            .is_some_and(|v| !matches!(v, "final" | "commentary"))
                            || recipient.as_deref().is_some_and(|v| v != "all")
                        {
                            continue;
                        }
                        let text = body(payload, "content", false)?;
                        let kind = if channel.as_deref() == Some("commentary") {
                            "progress"
                        } else {
                            "text"
                        };
                        (role, kind, text)
                    }
                    Some("reasoning")
                        if payload.get("visibility").and_then(Value::as_str) == Some("ui") =>
                    {
                        (
                            "assistant",
                            "thinking_summary",
                            body(payload, "summary", true)?,
                        )
                    }
                    // These are tool, private reasoning, compaction or routing records,
                    // not visible transcript messages. The adapter nevertheless uses
                    // their record timestamp for the conversation's updated_at.
                    _ => continue,
                };
                if text.is_empty() {
                    continue;
                }
                if role == "user" && ambiguous_bootstrap(&text) {
                    // Context wrappers need a separate parity qualification.
                    return Err(NO);
                }
                let id = payload
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| identity(s))
                    .ok_or(NO)?;
                if !ids.insert(id.to_owned()) {
                    return Err(NO);
                }
                if role == "user" && first_user.is_none() {
                    first_user = Some(text.clone());
                }
                let mut row = json!({"native_id":id,"sequence":messages.len()+1,
                    "role":role,"kind":kind,"text":text,"timestamp":iso(seconds)?});
                if let Some(model) = &current_model {
                    if !models.contains(model) {
                        models.push(model.clone());
                    }
                    row["model"] = json!(model);
                }
                messages.push(row);
            }
            "event_msg" if meta.is_some() => {
                // Visible event mirrors need identity reconciliation; do not
                // silently drop or duplicate them in the current writer.
                if !hidden(payload)
                    && matches!(
                        payload.get("type").and_then(Value::as_str),
                        Some("agent_message" | "user_message")
                    )
                    && optional_string(payload, "channel")?
                        .as_deref()
                        .is_none_or(|v| matches!(v, "final" | "commentary"))
                    && payload
                        .get("message")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty())
                {
                    return Err(NO);
                }
            }
            // Other event types are ignored by the adapter.
            _ if meta.is_some() => {}
            _ => return Err(NO),
        }
    }
    let session = meta.ok_or(NO)?;
    if messages.is_empty() {
        return Err(NO);
    }
    if let Some(model) = current_model {
        if !models.contains(&model) {
            models.push(model);
        }
    }
    let created = optional_string(&session, "timestamp")?
        .as_deref()
        .map(clock)
        .transpose()?
        .map(iso)
        .transpose()?;
    let updated = latest.map(iso).transpose()?;
    Ok(vec![
        json!({"platform":"codex","account":"local","external_id":session["id"],
        "title":first_user.as_deref().and_then(title),"project":optional_string(&session,"cwd")?,
        "models":models,"created_at":created,"updated_at":updated,"source_url":null,"messages":messages}),
    ])
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    source: PathBuf,
    fingerprint: String,
    content_sha256: String,
}

pub fn run_private_decode(fd: &str) -> std::result::Result<Value, &'static str> {
    let inner = || -> Result<Value> {
        let wire = sealed_archive_packet(fd, "memory-codex-decode-packet")?;
        let packet: Request = serde_json::from_slice(&wire).map_err(|_| NO)?;
        if packet.version != 1 {
            return Err(NO);
        }
        let (binding, raw) = capture_closed_rollout(packet.source)?;
        if binding != (packet.fingerprint, packet.content_sha256) {
            return Err(NO);
        }
        Ok(json!({"version":1,"normalized":decode(&raw)?}))
    };
    inner().map_err(|_| "codex_decode_legacy")
}
