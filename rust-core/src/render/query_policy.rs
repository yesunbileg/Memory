//! Standalone policy-3 query credential lexical plan. The owner qualifies values.
use super::super::{MASKING_POLICY, RenderError};
use crate::detector::{MAX_INPUT_BYTES, credential_query_candidate_ranges};
use serde::Deserialize;
use sha2::{Digest, Sha256};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    operation: String,
    masking_policy: usize,
    text: String,
}

pub(super) fn scan_packet(input: &[u8]) -> Result<String, RenderError> {
    let request: Request =
        serde_json::from_slice(input).map_err(|_| RenderError::InvalidStructure)?;
    if request.version != 9
        || request.operation != "policy3_credential_query_spans"
        || request.masking_policy != MASKING_POLICY
        || request.text.len() > MAX_INPUT_BYTES
    {
        return Err(RenderError::InvalidStructure);
    }
    let ranges = credential_query_candidate_ranges(&request.text)
        .map_err(|_| RenderError::InvalidStructure)?;
    let mut spans = Vec::with_capacity(ranges.len());
    let (mut byte_cursor, mut char_cursor) = (0, 0);
    for range in ranges {
        let gap = request
            .text
            .get(byte_cursor..range.start)
            .ok_or(RenderError::InvalidStructure)?;
        let value = request
            .text
            .get(range.clone())
            .ok_or(RenderError::InvalidStructure)?;
        if value.is_empty() {
            return Err(RenderError::InvalidStructure);
        }
        // Values as well as gaps may contain multibyte scalars. Preserve the
        // original Python code-point coordinates; never return input text.
        let start = char_cursor + gap.chars().count();
        let end = start + value.chars().count();
        spans.push((start, end));
        byte_cursor = range.end;
        char_cursor = end;
    }
    serde_json::to_string(&(9_u8, format!("{:x}", Sha256::digest(input)), spans))
        .map_err(|_| RenderError::InvalidStructure)
}
