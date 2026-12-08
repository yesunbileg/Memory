//! Bounded batch of policy-3 lexical and applied plans; no publication authority.
use super::super::{MASKING_POLICY, RenderError};
use crate::detector::{
    MAX_INPUT_BYTES, ScanError, authorization_header_policy_ranges, command_password_policy_ranges,
    credential_query_candidate_ranges, database_flag_policy_ranges, jwt_mask_ranges,
    pgpass_policy_ranges, webhook_mask_ranges,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::ops::Range;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Family {
    Webhook,
    Jwt,
    CredentialQuery,
    DatabasePasswordFlag,
    AuthorizationHeader,
    Pgpass,
    CommandPassword,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    operation: String,
    masking_policy: usize,
    families: Vec<Family>,
    text: String,
}

fn codepoints(text: &str, ranges: Vec<Range<usize>>) -> Option<Vec<(usize, usize)>> {
    let mut spans = Vec::with_capacity(ranges.len());
    let (mut byte_cursor, mut char_cursor) = (0, 0);
    for range in ranges {
        let gap = text.get(byte_cursor..range.start)?;
        let value = text.get(range.clone())?;
        if value.is_empty() {
            return None;
        }
        let start = char_cursor + gap.chars().count();
        let end = start + value.chars().count();
        spans.push((start, end));
        byte_cursor = range.end;
        char_cursor = end;
    }
    Some(spans)
}

// Keep the v10 tuple envelope and all existing lexical-family receipts.
// Applied families include the policy bit on every lexical match.
#[derive(Serialize)]
#[serde(untagged)]
enum FamilySpans {
    Lexical(Vec<(usize, usize)>),
    Applied(Vec<(usize, usize, bool)>),
}

fn lexical(text: &str, ranges: Result<Vec<Range<usize>>, ScanError>) -> Option<FamilySpans> {
    codepoints(text, ranges.ok()?).map(FamilySpans::Lexical)
}

fn applied(text: &str, plan: Option<Vec<(Range<usize>, bool)>>) -> Option<FamilySpans> {
    let (ranges, decisions): (Vec<_>, Vec<_>) = plan?.into_iter().unzip();
    let spans = codepoints(text, ranges)?;
    Some(FamilySpans::Applied(
        spans
            .into_iter()
            .zip(decisions)
            .map(|((start, end), mask)| (start, end, mask))
            .collect(),
    ))
}

pub(super) fn scan_packet(input: &[u8]) -> Result<String, RenderError> {
    let request: Request =
        serde_json::from_slice(input).map_err(|_| RenderError::InvalidStructure)?;
    let single_applied = request.families.as_slice() == &[Family::DatabasePasswordFlag]
        || request.families.as_slice() == &[Family::AuthorizationHeader]
        || request.families.as_slice() == &[Family::Pgpass]
        || request.families.as_slice() == &[Family::CommandPassword];
    if request.version != 10
        || request.operation != "policy3_batch_spans"
        || request.masking_policy != MASKING_POLICY
        || request.text.is_empty()
        || request.text.len() > MAX_INPUT_BYTES
        || !((2..=7).contains(&request.families.len()) || single_applied)
        || request.families.windows(2).any(|pair| pair[0] >= pair[1])
    {
        return Err(RenderError::InvalidStructure);
    }
    // Scan only requested families, each on the same unmodified source. The
    // existing scanners each enforce their own candidate limit. Refusal is
    // serialized as null, never as an empty or partially collected plan.
    let mut results = Vec::with_capacity(request.families.len());
    for family in request.families {
        let spans = match family {
            Family::Webhook => lexical(&request.text, webhook_mask_ranges(&request.text)),
            Family::Jwt => lexical(&request.text, jwt_mask_ranges(&request.text)),
            Family::CredentialQuery => lexical(
                &request.text,
                credential_query_candidate_ranges(&request.text),
            ),
            Family::DatabasePasswordFlag => {
                applied(&request.text, database_flag_policy_ranges(&request.text))
            }
            Family::AuthorizationHeader => applied(
                &request.text,
                authorization_header_policy_ranges(&request.text),
            ),
            Family::Pgpass => applied(&request.text, pgpass_policy_ranges(&request.text)),
            Family::CommandPassword => {
                applied(&request.text, command_password_policy_ranges(&request.text))
            }
        };
        results.push((family, spans));
    }
    serde_json::to_string(&(10_u8, format!("{:x}", Sha256::digest(input)), results))
        .map_err(|_| RenderError::InvalidStructure)
}
