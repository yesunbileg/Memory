//! Exact immutable-snapshot passage rules. The synthetic oracle exercises
//! the byte-based comparison; the installed qualification path consumes
//! only bounded content-free compact-block witnesses from the trusted parent.

use super::{HeadingHit, Headings, Source, bounded};
use serde_json::Value;
use sha2::{Digest, Sha256};

const MAX_SNAPSHOT_BYTES: usize = 64 * 1024;
const MAX_BODY: usize = 16 * 1024;
const MAX_HEADING: usize = 512;
pub(super) const WORK_BUDGET: usize = 32 * 1024 * 1024;

pub(super) enum SnapshotError {
    Defer,
    InvalidUtf8,
}

pub(super) struct Snapshot {
    bytes: String,
    normalized: String,
    compact: bool,
}

pub(super) fn python_space(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '\u{001c}'..='\u{001f}')
}

fn normalize(text: &str) -> String {
    text.split(python_space)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn nybble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

impl Snapshot {
    pub(super) fn load(proof: &Value, source: Source<'_>) -> Result<Option<Self>, SnapshotError> {
        let outbound = proof.get("outbound").ok_or(SnapshotError::Defer)?;
        if outbound.is_null() {
            // The trusted reader explicitly observed no saved row.
            return Ok(None);
        }
        if outbound.get("revision").and_then(Value::as_i64) != Some(source.carried_revision) {
            return Err(SnapshotError::Defer);
        }
        let hex = bounded(
            outbound.get("hex").ok_or(SnapshotError::Defer)?,
            MAX_SNAPSHOT_BYTES * 2,
        )
        .ok_or(SnapshotError::Defer)?;
        if hex.len() % 2 != 0 {
            return Err(SnapshotError::Defer);
        }
        let bytes: Vec<_> = hex
            .as_bytes()
            .chunks_exact(2)
            .map(|pair| Some((nybble(pair[0])? << 4) | nybble(pair[1])?))
            .collect::<Option<_>>()
            .ok_or(SnapshotError::Defer)?;
        if format!("{:x}", Sha256::digest(&bytes)) != source.sha {
            return Ok(None);
        }
        let bytes = String::from_utf8(bytes).map_err(|_| SnapshotError::InvalidUtf8)?;
        Ok(Some(Self {
            compact: bytes.starts_with("---\nschema: 2\n"),
            normalized: format!(" {} ", normalize(&bytes)),
            bytes,
        }))
    }

    pub(super) fn verify<'a>(
        &self,
        passage: &str,
        proof: &Value,
        headings: &Headings<'a>,
        budget: &mut usize,
    ) -> Option<Option<HeadingHit<'a>>> {
        let quote = normalize(passage);
        if quote.chars().take(24).count() < 24 || quote.split(' ').take(4).count() < 4 {
            return Some(None);
        }
        *budget = budget.checked_sub(self.normalized.len())?;
        // Python str.count is non-overlapping, as is str::matches.
        if self.normalized.matches(&quote).take(2).count() != 1 {
            return Some(None);
        }
        for row in proof.get("rows")?.as_array()? {
            let heading = row.get("heading")?.as_str()?;
            let Some(hit) = headings.get(heading) else {
                continue;
            };
            let data = row.get("passage")?;
            let candidate = bounded(data.get("candidate_body")?, MAX_BODY)?;
            *budget = budget.checked_sub(candidate.len())?;
            // Raw owner packets contain original bytes. Historical synthetic
            // oracle packets are read-only compatibility, never scan requests.
            let raw = data.get("raw_body");
            if (raw.is_some() || !quote.contains('*')) && !candidate.contains(&quote) {
                continue;
            }
            #[cfg(test)]
            let original = raw.or_else(|| data.get("masked_body"));
            #[cfg(not(test))]
            let original = raw;
            let original = bounded(original?, MAX_BODY)?;
            *budget = budget.checked_sub(original.len())?;
            let body = normalize(original);
            if !body.contains(&quote) {
                continue;
            }
            if self.compact {
                let field = data.get("compact_heading")?;
                if raw.is_some() && field.is_null() {
                    continue; // unsupported structural clock: source-only citation
                }
                let compact = bounded(field, MAX_HEADING)?;
                let block = format!("\n{compact}\n\n{original}\n");
                *budget = budget.checked_sub(self.bytes.len())?;
                let mut occurrences = self.bytes.match_indices(&block);
                if let (Some((start, _)), None) = (occurrences.next(), occurrences.next()) {
                    let suffix = &self.bytes[start + block.len()..];
                    if suffix.starts_with("\n##") || suffix.chars().all(python_space) {
                        return Some(Some(*hit));
                    }
                }
            } else {
                let block = format!(" {} {body} --- ", normalize(heading));
                *budget = budget.checked_sub(self.normalized.len())?;
                if self.normalized.contains(&block) {
                    return Some(Some(*hit));
                }
            }
        }
        Some(None)
    }
}

/// Verify a trusted parent's content-free proof of the same compact block
/// conditions. Digests commit to actual matched quote slices; the trusted
/// caller measures offsets against the SHA-verified immutable snapshot with
/// its canonical Unicode/masking behavior. This consumes no private text.
pub(super) fn compact_witness<'a>(proof: &'a Value, snapshot: &str) -> Option<Option<&'a str>> {
    let object = proof.as_object()?;
    if object.len() != 8 || super::digest(object.get("snapshot")?)? != snapshot {
        return None;
    }
    let quote = super::digest(object.get("quote")?)?;
    let length = object.get("length")?.as_u64()?;
    let words = object.get("words")?.as_u64()?;
    let normal_size = object.get("normalized_length")?.as_u64()?;
    let snapshot_size = object.get("snapshot_length")?.as_u64()?;
    if normal_size > MAX_SNAPSHOT_BYTES as u64 + 2
        || snapshot_size > MAX_SNAPSHOT_BYTES as u64
        || length > 8192
        || words > length
    {
        return None;
    }
    let hits = object.get("matches")?.as_array()?;
    let candidates = object.get("candidates")?.as_array()?;
    if hits.len() > 2 || candidates.len() > 64 || (hits.len() != 1 && !candidates.is_empty()) {
        return None;
    }
    if length < 24 || words < 4 {
        return (hits.is_empty() && candidates.is_empty()).then_some(None);
    }
    let mut previous = 0;
    for entry in hits {
        let [start, actual]: &[Value; 2] = entry.as_array()?.as_slice().try_into().ok()?;
        let start = start.as_u64()?;
        let end = start.checked_add(length)?;
        if start < previous || end > normal_size || super::digest(actual)? != quote {
            return None;
        }
        previous = end;
    }
    let mut selected = None;
    let mut seen = std::collections::HashSet::new();
    for candidate in candidates {
        let [heading, body_size, quote_start, digest, spans]: &[Value; 5] =
            candidate.as_array()?.as_slice().try_into().ok()?;
        let heading = super::digest(heading)?;
        let body_size = body_size.as_u64()?;
        let quote_end = quote_start.as_u64()?.checked_add(length)?;
        let spans = spans.as_array()?;
        if !seen.insert(heading)
            || body_size > MAX_BODY as u64
            || quote_end > body_size
            || super::digest(digest)? != quote
            || spans.is_empty()
            || spans.len() > 2
        {
            return None;
        }
        let mut previous = 0;
        let mut block_length = None;
        let mut boundary = false;
        for span in spans {
            let [start, end, next]: &[Value; 3] = span.as_array()?.as_slice().try_into().ok()?;
            let (start, end) = (start.as_u64()?, end.as_u64()?);
            if start < previous
                || start >= end
                || end > snapshot_size
                || block_length.is_some_and(|n| n != end - start)
            {
                return None;
            }
            block_length = Some(end - start);
            previous = end;
            boundary = match next.as_str()? {
                "section" if snapshot_size - end >= 3 => true,
                "end" => true,
                "none" => false,
                _ => return None,
            };
        }
        if selected.is_none() && spans.len() == 1 && boundary {
            selected = Some(heading);
        }
    }
    Some(selected)
}
