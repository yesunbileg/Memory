//! Count current publication membership from one owner-observed SQLite snapshot.
use super::RenderError;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};

const MAX_ROWS: usize = 65_536;
const MAX_SEGMENTS: usize = 4_096;

type Segment = (String, i64, String);
type Row = (
    usize,
    Option<i64>,
    Option<String>,
    Option<String>,
    Option<i64>,
    Option<String>,
);
type Witness<'a> = (Option<i64>, Option<&'a str>, Option<&'a str>);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    operation: String,
    segments: Vec<Segment>,
    rows: Vec<Row>,
}

fn hash(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn segment_id(value: &str) -> bool {
    value.strip_prefix("SEG-").is_some_and(|digits| {
        (3..=20).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())
    })
}

fn chat_id(value: &str) -> bool {
    let b = value.as_bytes();
    b.len() == 19
        && b[..2].iter().all(u8::is_ascii_uppercase)
        && b[2] == b'-'
        && b[3..]
            .iter()
            .all(|v| v.is_ascii_digit() || (b'A'..=b'F').contains(v))
}

pub(super) fn count_packet(input: &[u8]) -> Result<String, RenderError> {
    let request: Request =
        serde_json::from_slice(input).map_err(|_| RenderError::InvalidStructure)?;
    if request.version != 4
        || request.operation != "count_current_publication"
        || request.segments.is_empty()
        || request.segments.len() > MAX_SEGMENTS
        || request.rows.len() > MAX_ROWS
        || request
            .segments
            .iter()
            .any(|(id, revision, digest)| !segment_id(id) || *revision < 0 || !hash(digest))
    {
        return Err(RenderError::InvalidStructure);
    }
    let mut observed: Vec<Option<Witness<'_>>> = vec![None; request.segments.len()];
    let mut messages = HashMap::<i64, &str>::new();
    let mut identities = HashMap::<i64, &str>::new();
    for (slot, revision, digest, state, message, chat) in &request.rows {
        let (_, expected_revision, expected_hash) = request
            .segments
            .get(*slot)
            .ok_or(RenderError::InvalidStructure)?;
        let witness = (*revision, digest.as_deref(), state.as_deref());
        match witness {
            (None, None, None) if message.is_none() => {}
            (Some(rev), Some(h), Some("open" | "sealed" | "retired"))
                if rev >= 0 && (h.is_empty() || hash(h)) => {}
            _ => return Err(RenderError::InvalidStructure),
        }
        if let Some(previous) = observed[*slot] {
            if previous != witness {
                return Err(RenderError::InvalidStructure);
            }
        } else {
            observed[*slot] = Some(witness);
        }
        let (id, conversation) = match (message, chat.as_deref()) {
            (None, None) => continue,
            (Some(id), Some(chat)) if chat_id(chat) => (*id, chat),
            _ => return Err(RenderError::InvalidStructure),
        };
        // A message rowid must identify the same conversation in every segment.
        if identities
            .insert(id, conversation)
            .is_some_and(|prior| prior != conversation)
        {
            return Err(RenderError::InvalidStructure);
        }
        if revision == &Some(*expected_revision)
            && digest.as_deref() == Some(expected_hash.as_str())
            && matches!(state.as_deref(), Some("open" | "sealed"))
        {
            messages.insert(id, conversation);
        }
    }
    if observed.iter().any(Option::is_none) {
        return Err(RenderError::InvalidStructure);
    }
    let mut counts = BTreeMap::<&str, usize>::new();
    for chat in messages.into_values() {
        *counts.entry(chat).or_default() += 1;
    }
    let ordered: Vec<_> = counts.into_iter().collect();
    serde_json::to_string(&(4_u8, format!("{:x}", Sha256::digest(input)), ordered))
        .map_err(|_| RenderError::InvalidStructure)
}
