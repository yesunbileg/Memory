use crate::docs::error::{DocsErrorCode, DocsWebError, Result};
use crate::docs::text_delta::TextEdit;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const MAX_SAFE_INTEGER: u64 = (1u64 << 53) - 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "ty", rename_all = "lowercase")]
pub enum EditorSubCommand {
    Ds { si: usize, ei: usize },
    Is { ibi: usize, s: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultiCommand {
    pub ty: String,
    pub mts: Vec<EditorSubCommand>,
}

/// Encode UTF-16 edits against the original document, from end to start.
pub fn editor_commands(edits: &[TextEdit]) -> Result<Vec<MultiCommand>> {
    let mut commands = Vec::new();
    let mut next_start: Option<usize> = None;
    for edit in edits {
        if edit.start > edit.end || next_start.is_some_and(|ns| edit.end > ns) {
            return Err(DocsWebError::public_input(
                "Document edits overlap or are out of order",
            ));
        }
        next_start = Some(edit.start);
        if edit.start < edit.end {
            // The editor's delete indices are one-based and inclusive.
            commands.push(EditorSubCommand::Ds {
                si: edit.start + 1,
                ei: edit.end,
            });
        }
        if !edit.text.is_empty() {
            commands.push(EditorSubCommand::Is {
                ibi: edit.start + 1,
                s: edit.text.clone(),
            });
        }
    }
    if commands.is_empty() {
        Ok(vec![])
    } else {
        Ok(vec![MultiCommand {
            ty: "mlti".to_owned(),
            mts: commands,
        }])
    }
}

fn bridge_integer(value: Option<&Value>) -> Option<u64> {
    let n = value?.as_u64()?;
    if n <= MAX_SAFE_INTEGER {
        Some(n)
    } else {
        None
    }
}

/// Accept only the next revision without a concurrent-edit transformation.
pub fn confirmed_revision(acknowledgement: &Value, previous: u64) -> Option<u64> {
    if previous > MAX_SAFE_INTEGER {
        return None;
    }
    let expected = previous.checked_add(1)?;
    let metadata = acknowledgement.get("metadata")?.as_object()?;
    let ranges = acknowledgement.get("revisionRanges")?.as_array()?;
    if metadata.get("needsTransformOnClient")?.as_bool() != Some(false) {
        return None;
    }
    if bridge_integer(metadata.get("serverRevision")) != Some(previous) {
        return None;
    }
    if ranges.len() != 1 {
        return None;
    }
    let inner = ranges[0].as_array()?;
    if inner.len() != 2 {
        return None;
    }
    let start = bridge_integer(Some(&inner[0]))?;
    let end = bridge_integer(Some(&inner[1]))?;
    if start == expected && end == expected {
        Some(expected)
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiptVerdict {
    Confirmed,
    Conflict,
    Uncertain,
}

/// Classify the already received save receipt; never submit or retry a save.
pub fn submitted_receipt(result: &Value) -> ReceiptVerdict {
    let ack = result.get("ack").and_then(Value::as_object);
    let metadata = ack
        .and_then(|a| a.get("metadata"))
        .and_then(Value::as_object);

    let pair = ack
        .and_then(|a| a.get("revisionRanges"))
        .and_then(Value::as_array)
        .and_then(|ranges| {
            if ranges.len() == 1 {
                let inner = ranges[0].as_array()?;
                if inner.len() == 2 {
                    let s = bridge_integer(Some(&inner[0]))?;
                    let e = bridge_integer(Some(&inner[1]))?;
                    return Some([s, e]);
                }
            }
            None
        });

    let previous = bridge_integer(result.get("previous"));
    let count = bridge_integer(result.get("bytes"));
    let http = bridge_integer(ack.and_then(|a| a.get("http")));
    let transformed = metadata
        .and_then(|m| m.get("needsTransformOnClient"))
        .and_then(Value::as_bool);
    let server_revision = bridge_integer(metadata.and_then(|m| m.get("serverRevision")));

    let (Some(prev), Some(bytes), Some(status)) = (previous, count, http) else {
        return ReceiptVerdict::Uncertain;
    };
    if bytes == 0 || !(200..300).contains(&status) {
        return ReceiptVerdict::Uncertain;
    }
    if transformed == Some(true) {
        return ReceiptVerdict::Conflict;
    }
    if prev < MAX_SAFE_INTEGER
        && transformed == Some(false)
        && server_revision == Some(prev)
        && pair == Some([prev + 1, prev + 1])
    {
        ReceiptVerdict::Confirmed
    } else {
        ReceiptVerdict::Uncertain
    }
}

pub fn validate_document_id(doc: &str) -> Result<()> {
    let len = doc.len();
    if (20..=150).contains(&len)
        && doc
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        Ok(())
    } else {
        Err(DocsWebError::new(DocsErrorCode::DocsWebUncertain))
    }
}

pub fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
