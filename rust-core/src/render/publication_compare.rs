//! Read-only comparison of attested, owner-masked publication snapshots.
use super::RenderError;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Comparison {
    version: u8,
    operation: String,
    old_sha256: String,
    old_snapshot: String,
    current_snapshot: String,
}

type Sections<'a> = HashMap<&'a str, Vec<&'a str>>;

/// Match the exact Python structural heading grammar. Preserve first encounter
/// order, repeated sections and trailing LF stripping (not CR or whitespace).
fn sections(snapshot: &str) -> (Vec<&str>, Sections<'_>) {
    let mut order = Vec::new();
    let mut parts = Sections::new();
    let mut previous: Option<(&str, usize)> = None;
    for (start, _) in snapshot.match_indices("## ") {
        if start != 0 && snapshot.as_bytes()[start - 1] != b'\n' {
            continue;
        }
        let Some(id) = snapshot.get(start + 3..start + 22) else {
            continue;
        };
        let bytes = id.as_bytes();
        if !bytes[..2].iter().all(u8::is_ascii_uppercase)
            || bytes[2] != b'-'
            || !bytes[3..]
                .iter()
                .all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(b))
        {
            continue;
        }
        let suffix = format!("\n\n```yaml\nconversation_id: \"{id}\"\n");
        if !snapshot[start + 22..].starts_with(&suffix) {
            continue;
        }
        if let Some((prior, end)) = previous {
            parts
                .entry(prior)
                .or_default()
                .push(snapshot[end..start].trim_end_matches('\n'));
        }
        if !parts.contains_key(id) {
            order.push(id);
            parts.insert(id, Vec::new());
        }
        previous = Some((id, start + 22 + suffix.len()));
    }
    if let Some((id, end)) = previous {
        parts
            .entry(id)
            .or_default()
            .push(snapshot[end..].trim_end_matches('\n'));
    }
    (order, parts)
}

pub(super) fn compare_packet(input: &[u8]) -> Result<String, RenderError> {
    let request: Comparison =
        serde_json::from_slice(input).map_err(|_| RenderError::InvalidStructure)?;
    if request.version != 3
        || request.operation != "compare_publication_sections"
        || request.old_sha256 != format!("{:x}", Sha256::digest(request.old_snapshot.as_bytes()))
    {
        return Err(RenderError::InvalidStructure);
    }
    let (_, old) = sections(&request.old_snapshot);
    let (order, current) = sections(&request.current_snapshot);
    let unchanged: Vec<_> = order
        .into_iter()
        .filter(|id| old.get(id) == current.get(id))
        .collect();
    serde_json::to_string(&unchanged).map_err(|_| RenderError::InvalidStructure)
}
