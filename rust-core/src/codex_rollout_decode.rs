//! Exact visible scalar projection for one explicit, closed Codex JSONL file.
//! Unknown, hidden, aliased and tool/context-bearing input uses the original
//! Node parser before the owner writer is ever dispatched.

use super::{
    DetachedImportError, Result,
    codex_first_rollout::{capture_closed_rollout, sealed_archive_packet},
    opencode_json_decode::{iso, no_null, scalar},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::HashSet, path::PathBuf};

const NO: DetachedImportError = DetachedImportError::RequiresReconciliation;
const MAX_RECORDS: usize = 4096;

enum Event {
    SessionMeta(Session),
    TurnContext(Context),
    ResponseItem(Response),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    timestamp: String,
    #[serde(rename = "type")]
    kind: Kind,
    payload: Box<serde_json::value::RawValue>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    SessionMeta,
    TurnContext,
    ResponseItem,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Session {
    id: String,
    timestamp: Option<String>,
    cwd: Option<String>,
    #[serde(rename = "model")]
    _ignored_legacy_model: Option<String>,
    #[serde(rename = "originator")]
    _originator: Option<String>,
    #[serde(rename = "cli_version")]
    _cli_version: Option<String>,
    #[serde(rename = "model_provider")]
    _model_provider: Option<String>,
    #[serde(rename = "source")]
    _source: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Context {
    model: String,
    #[serde(rename = "cwd")]
    _cwd: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Response {
    #[serde(rename = "type")]
    kind: String,
    role: String,
    id: String,
    content: Vec<Part>,
    channel: Option<String>,
    recipient: Option<String>,
    visibility: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Part {
    #[serde(rename = "type")]
    kind: String,
    text: String,
}

impl Record {
    fn event(&self) -> Result<Event> {
        let payload = self.payload.get();
        match self.kind {
            Kind::SessionMeta => serde_json::from_str(payload).map(Event::SessionMeta),
            Kind::TurnContext => serde_json::from_str(payload).map(Event::TurnContext),
            Kind::ResponseItem => serde_json::from_str(payload).map(Event::ResponseItem),
        }
        .map_err(|_| NO)
    }
}

// Date.parse accepts many inputs. Admit only canonical UTC seconds or
// milliseconds in the independently verified epoch range; let Node handle
// timezones, leap/rollover dates, absent clocks and unknown formats.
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

// ECMAScript WhiteSpace + LineTerminator, not Rust char::is_whitespace
// (which would collapse U+0085 and miss U+FEFF).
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
    // Avoid approximating either the adapter's reserved envelope matcher or
    // Python's Codex XML-wrapper parser. They remain authoritative for such
    // input; ordinary punctuation and nonreserved markup stay unaltered.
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
        no_null(line.as_bytes())?;
        let record: Record = serde_json::from_str(line).map_err(|_| NO)?;
        let seconds = clock(&record.timestamp)?;
        latest = latest.max(Some(seconds));
        match record.event()? {
            Event::SessionMeta(session) if count == 1 && identity(&session.id) => {
                meta = Some(session)
            }
            Event::TurnContext(context) if meta.is_some() && !context.model.is_empty() => {
                current_model = Some(context.model);
            }
            Event::ResponseItem(item) if meta.is_some() => {
                if item.kind != "message"
                    || !matches!(item.role.as_str(), "user" | "assistant")
                    || !identity(&item.id)
                    || !ids.insert(item.id.clone())
                    || item
                        .channel
                        .as_deref()
                        .is_some_and(|v| !matches!(v, "final" | "commentary"))
                    || item.recipient.as_deref().is_some_and(|v| v != "all")
                    || item.visibility.as_deref().is_some_and(|v| v != "ui")
                {
                    return Err(NO);
                }
                let mut body = String::new();
                for part in item.content {
                    if !matches!(part.kind.as_str(), "input_text" | "output_text" | "text") {
                        return Err(NO);
                    }
                    body.push_str(&part.text);
                }
                if body.is_empty() || (item.role == "user" && ambiguous_bootstrap(&body)) {
                    return Err(NO);
                }
                if item.role == "user" && first_user.is_none() {
                    first_user = Some(body.clone());
                }
                let kind = if item.channel.as_deref() == Some("commentary") {
                    "progress"
                } else {
                    "text"
                };
                let mut row = json!({"native_id":item.id,"sequence":messages.len()+1,
                    "role":item.role,"kind":kind,"text":body,"timestamp":iso(seconds)?});
                if let Some(model) = &current_model {
                    if !models.contains(model) {
                        models.push(model.clone());
                    }
                    row["model"] = json!(model);
                }
                messages.push(row);
            }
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
    let created = session
        .timestamp
        .as_deref()
        .map(clock)
        .transpose()?
        .map(iso)
        .transpose()?;
    let updated = latest.map(iso).transpose()?;
    Ok(vec![
        json!({"platform":"codex","account":"local","external_id":session.id,
        "title":first_user.as_deref().and_then(title),"project":scalar(session.cwd),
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
