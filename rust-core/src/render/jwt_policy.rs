//! Standalone policy-3 JWT range plan. No raw text is returned or published.
use super::super::{MASKING_POLICY, RenderError};
use crate::detector::{MAX_INPUT_BYTES, jwt_mask_ranges};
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
    if request.version != 8
        || request.operation != "policy3_jwt_spans"
        || request.masking_policy != MASKING_POLICY
        || request.text.len() > MAX_INPUT_BYTES
    {
        return Err(RenderError::InvalidStructure);
    }
    let ranges = jwt_mask_ranges(&request.text).map_err(|_| RenderError::InvalidStructure)?;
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
        if !value.is_ascii() || value.is_empty() {
            return Err(RenderError::InvalidStructure);
        }
        // Preserve Python code-point offsets across multibyte gaps.
        let start = char_cursor + gap.chars().count();
        let end = start + value.len();
        spans.push((start, end));
        byte_cursor = range.end;
        char_cursor = end;
    }
    serde_json::to_string(&(8_u8, format!("{:x}", Sha256::digest(input)), spans))
        .map_err(|_| RenderError::InvalidStructure)
}
