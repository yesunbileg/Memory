//! Pure import preflight for already normalized source conversations.
//!
//! This module has no database access. Python still owns normalization,
//! ordering, aliases, revisions, conflict retention, and committing receipts.

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::{collections::HashSet, io};

const MAX_PACKET_CONVERSATIONS: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportError {
    InvalidConversation,
    InvalidMessage,
    DuplicateNativeId,
    DuplicateSequence,
    RequiresPythonReconciliation,
    PacketTooLarge,
}

/// Candidate fields and identities, not evidence that SQLite stored them.
/// Intentionally not Debug: the original source text and IDs are private.
#[derive(PartialEq, Eq)]
pub struct PreparedConversation<'a> {
    pub id: String,
    pub platform: &'a str,
    pub account: &'a str,
    pub external_id: &'a str,
    pub title: Option<&'a str>,
    pub project: Option<&'a str>,
    pub models: Vec<&'a str>,
    pub created_at: Option<&'a str>,
    pub updated_at: Option<&'a str>,
    pub source_url: Option<&'a str>,
    pub messages: Vec<PreparedMessage<'a>>,
}

/// Hash corresponds to the proposed row prior to any Python reconciliation.
#[derive(PartialEq, Eq)]
pub struct PreparedMessage<'a> {
    pub id: String,
    pub content_hash: String,
    pub native_id: &'a str,
    pub sequence: i64,
    pub role: &'a str,
    pub kind: &'a str,
    pub text: &'a str,
    pub timestamp: Option<&'a str>,
    pub updated_at: Option<&'a str>,
    pub model: Option<&'a str>,
}

impl PreparedConversation<'_> {
    /// A conservative, in-memory comparison of two normalized snapshots.
    ///
    /// This is not a commit receipt and must never skip Python ingestion.
    /// The archive may have changed, or Python may reconcile based on stored
    /// checkpoints that are not represented in either input.
    pub fn is_exact_replay_of(&self, previous: &PreparedConversation<'_>) -> bool {
        self == previous
    }
}

fn nonempty(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn optional_text<'a>(
    object: &'a Map<String, Value>,
    key: &str,
    invalid: ImportError,
) -> Result<Option<&'a str>, ImportError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value.as_str().map(Some).ok_or(invalid),
    }
}

enum Field<'a> {
    Integer(i64),
    Text(Option<&'a str>),
}

// Python archive IDs use json.dumps(ensure_ascii=False, sort_keys=True) and
// SHA-256. Only scalar arrays enter these digests, so key order is immaterial;
// comma-space separators are not. Stream encoded text to avoid duplicating
// whole conversation bodies during preparation.
struct DigestWriter(Sha256);

impl io::Write for DigestWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn hash_array(fields: &[Field<'_>]) -> String {
    let mut writer = DigestWriter(Sha256::new());
    writer.0.update(b"[");
    for (index, field) in fields.iter().enumerate() {
        if index != 0 {
            writer.0.update(b", ");
        }
        let encoded = match field {
            Field::Integer(value) => serde_json::to_writer(&mut writer, value),
            Field::Text(value) => serde_json::to_writer(&mut writer, value),
        };
        // These inputs are valid UTF-8, i64 or null, and the digest sink is
        // infallible. Failure would be a programming error, not source data.
        encoded.expect("encoding an integer, string or null into a digest is infallible");
    }
    writer.0.update(b"]");
    format!("{:x}", writer.0.finalize())
}

/// Prepare one post-normalization candidate. This does not convert raw provider
/// packets. Alias and Codex history need Python's stateful resolution, and are
/// deliberately outside this first tranche.
pub fn prepare_normalized(value: &Value) -> Result<PreparedConversation<'_>, ImportError> {
    prepare_normalized_inner(value, false)
}

#[cfg(target_os = "linux")]
pub(crate) fn prepare_first_codex(value: &Value) -> Result<PreparedConversation<'_>, ImportError> {
    if value.get("platform").and_then(Value::as_str) != Some("codex") {
        return Err(ImportError::RequiresPythonReconciliation);
    }
    prepare_normalized_inner(value, true)
}

fn prepare_normalized_inner(
    value: &Value,
    reviewed_codex_first_only: bool,
) -> Result<PreparedConversation<'_>, ImportError> {
    use Field::{Integer, Text};
    use ImportError::{InvalidConversation, InvalidMessage, RequiresPythonReconciliation};

    let conversation = value.as_object().ok_or(InvalidConversation)?;
    let platform = nonempty(conversation.get("platform")).ok_or(InvalidConversation)?;
    let prefix = match platform {
        "chatgpt" => "CG",
        "claude" => "CL",
        "gemini" => "GM",
        "opencode" => "OC",
        "codex" if reviewed_codex_first_only => "CX",
        _ => return Err(RequiresPythonReconciliation),
    };
    let account = nonempty(conversation.get("account")).ok_or(InvalidConversation)?;
    let external_id = nonempty(conversation.get("external_id")).ok_or(InvalidConversation)?;
    let title = optional_text(conversation, "title", InvalidConversation)?;
    let project = optional_text(conversation, "project", InvalidConversation)?;
    let created_at = optional_text(conversation, "created_at", InvalidConversation)?;
    let updated_at = optional_text(conversation, "updated_at", InvalidConversation)?;
    let source_url = optional_text(conversation, "source_url", InvalidConversation)?;
    let models = conversation
        .get("models")
        .and_then(Value::as_array)
        .ok_or(InvalidConversation)?
        .iter()
        .map(|model| model.as_str().ok_or(InvalidConversation))
        .collect::<Result<Vec<_>, _>>()?;
    let raw_messages = conversation
        .get("messages")
        .and_then(Value::as_array)
        .ok_or(InvalidConversation)?;
    let digest = hash_array(&[
        Text(Some(platform)),
        Text(Some(account)),
        Text(Some(external_id)),
    ]);
    let id = format!("{prefix}-{}", digest[..16].to_ascii_uppercase());

    let mut seen_ids = HashSet::with_capacity(raw_messages.len());
    let mut seen_sequences = HashSet::with_capacity(raw_messages.len());
    let mut messages = Vec::with_capacity(raw_messages.len());
    for value in raw_messages {
        let row = value.as_object().ok_or(InvalidMessage)?;
        let native_id = nonempty(row.get("native_id")).ok_or(InvalidMessage)?;
        let sequence = row
            .get("sequence")
            .and_then(Value::as_i64)
            .filter(|sequence| *sequence > 0)
            .ok_or(InvalidMessage)?;
        if !seen_ids.insert(native_id) {
            return Err(ImportError::DuplicateNativeId);
        }
        if !seen_sequences.insert(sequence) {
            return Err(ImportError::DuplicateSequence);
        }
        let role = match row.get("role").and_then(Value::as_str) {
            Some(role @ ("user" | "assistant")) => role,
            _ => return Err(InvalidMessage),
        };
        let kind = match row.get("kind") {
            None => "text",
            Some(value) => match value.as_str() {
                Some(kind @ ("text" | "progress" | "thinking_summary")) => kind,
                _ => return Err(InvalidMessage),
            },
        };
        let text = row
            .get("text")
            .and_then(Value::as_str)
            .ok_or(InvalidMessage)?;
        let timestamp = optional_text(row, "timestamp", InvalidMessage)?;
        let updated_at = optional_text(row, "updated_at", InvalidMessage)?;
        let model = optional_text(row, "model", InvalidMessage)?;
        if let Some(aliases) = row.get("native_aliases") {
            let aliases = aliases.as_array().ok_or(InvalidMessage)?;
            if aliases.iter().any(|alias| nonempty(Some(alias)).is_none()) {
                return Err(InvalidMessage);
            }
            if !aliases.is_empty() {
                return Err(RequiresPythonReconciliation);
            }
        }
        if let Some(first_record_id) = row.get("first_record_id") {
            if nonempty(Some(first_record_id)).is_none() {
                return Err(InvalidMessage);
            }
            return Err(RequiresPythonReconciliation);
        }
        let content_hash = hash_array(&[
            Integer(sequence),
            Text(Some(role)),
            Text(Some(kind)),
            Text(Some(text)),
            Text(timestamp),
            Text(model),
        ]);
        messages.push(PreparedMessage {
            id: hash_array(&[Text(Some(&id)), Text(Some(native_id))]),
            content_hash,
            native_id,
            sequence,
            role,
            kind,
            text,
            timestamp,
            updated_at,
            model,
        });
    }
    Ok(PreparedConversation {
        id,
        platform,
        account,
        external_id,
        title,
        project,
        models,
        created_at,
        updated_at,
        source_url,
        messages,
    })
}

/// Validate all normalized conversations or return a bounded, content-free
/// failure. Records are deliberately not coalesced: Python owns each outcome.
pub fn prepare_normalized_packet(
    values: &[Value],
) -> Result<Vec<PreparedConversation<'_>>, ImportError> {
    if values.len() > MAX_PACKET_CONVERSATIONS {
        return Err(ImportError::PacketTooLarge);
    }
    values.iter().map(prepare_normalized).collect()
}
