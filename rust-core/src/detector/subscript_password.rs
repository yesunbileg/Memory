//! Bounded closed literal mapping assignments; Python certifies all ranges.

use std::ops::Range;

use super::{MAX_CANDIDATES, ScanError, yaml_guard};

fn horizontal(ch: char) -> bool {
    matches!(ch, ' ' | '\t')
}

fn credential_key(key: &str) -> bool {
    if !key
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        || key.len() > 80
        || !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    {
        return false;
    }
    let normalized: String = key
        .bytes()
        .filter(u8::is_ascii_alphanumeric)
        .map(|b| char::from(b.to_ascii_lowercase()))
        .collect();
    [
        "secretaccesskey",
        "encryptionkey",
        "integrationkey",
        "clientsecret",
        "privatekey",
        "passphrase",
        "refreshtoken",
        "sessiontoken",
        "authorization",
        "password",
        "passwd",
        "secretkey",
        "apikey",
        "authtoken",
        "bottoken",
        "vaulttoken",
        "accesstoken",
        "secret",
        "cookie",
    ]
    .iter()
    .any(|suffix| normalized.ends_with(suffix))
}

fn value_after_bracket(input: &str) -> Option<Range<usize>> {
    let key = input.trim_start_matches(horizontal);
    let quote = key.chars().next().filter(|c| matches!(c, '\'' | '"'))?;
    let rest = &key[1..];
    let (name, rest) = rest.split_once(quote)?;
    if !credential_key(name) {
        return None;
    }
    let value = rest
        .trim_start_matches(horizontal)
        .strip_prefix(']')?
        .trim_start_matches(horizontal)
        .strip_prefix('=')?
        .trim_start_matches(horizontal);
    let quote = value.chars().next().filter(|c| matches!(c, '\'' | '"'))?;
    let raw = &value[1..];
    let (literal, trailing) = raw.split_once(quote)?;
    // No escapes, multiline, or expressions. Trailing punctuation outside
    // these closed forms is handled by the original assignment parser.
    if literal.contains(['\\', '\r', '\n'])
        || !matches!(trailing.trim_matches(horizontal), "" | ";")
    {
        return None;
    }
    if matches!(literal.chars().count(), 4 | 8) || !yaml_guard::value_requires_mask(literal) {
        return None;
    }
    let start = input.len() - raw.len();
    Some(start..start + literal.len())
}

pub(super) fn append(text: &str, out: &mut Vec<Range<usize>>) -> Result<(), ScanError> {
    if !text.contains('[') || !text.contains('=') {
        return Ok(());
    }
    let mut offset = 0;
    for raw in text.split_inclusive('\n') {
        let line = raw.strip_suffix('\n').unwrap_or(raw);
        let line = line.strip_suffix('\r').unwrap_or(line);
        for (bracket, _) in line.match_indices('[') {
            if let Some(span) = value_after_bracket(&line[bracket + 1..]) {
                if out.len() >= MAX_CANDIDATES {
                    return Err(ScanError::TooManyCandidates);
                }
                out.push(offset + bracket + 1 + span.start..offset + bracket + 1 + span.end);
            }
        }
        offset += raw.len();
    }
    Ok(())
}
