//! One deliberately narrow assignment subset of the Python masking policy.
//!
//! Recognizes a whole field containing only an ASCII password/passwd/passphrase
//! assignment with one simple bare or quoted literal (optional final LF/CRLF).
//! Expressions, templates, comments, multiline context and Unicode values stay
//! with the production Python oracle. Missing ranges never mean an input is safe.

use super::{Candidate, Category, ScanError, add, consume, token_char, yaml_guard};

pub(super) fn spans(text: &str, out: &mut Vec<Candidate>) -> Result<(), ScanError> {
    let line = text
        .strip_suffix('\n')
        .map_or(text, |line| line.strip_suffix('\r').unwrap_or(line));
    let bytes = line.as_bytes();
    let space = |ch| matches!(ch, b' ' | b'\t');
    let key_start = consume(bytes, 0, space);
    let key_end = consume(bytes, key_start, |ch| ch.is_ascii_alphabetic());
    if ![b"password".as_slice(), b"passwd", b"passphrase"]
        .iter()
        .any(|key| bytes[key_start..key_end].eq_ignore_ascii_case(key))
    {
        return Ok(());
    }
    let operator = consume(bytes, key_end, space);
    if bytes.get(operator) != Some(&b'=') {
        return Ok(());
    }
    let mut start = consume(bytes, operator + 1, space);
    let quote = bytes
        .get(start)
        .copied()
        .filter(|ch| matches!(ch, b'\'' | b'"'));
    start += usize::from(quote.is_some());
    let end = consume(bytes, start, |ch| token_char(ch) || ch == b'*');
    if end == start || quote.is_some_and(|quote| bytes.get(end) != Some(&quote)) {
        return Ok(());
    }
    if consume(bytes, end + usize::from(quote.is_some()), space) != bytes.len() {
        return Ok(());
    }

    let value = &line[start..end];
    let non_secret_bare = quote.is_none()
        && ["none", "null", "undefined", "nil", "true", "false"]
            .iter()
            .any(|literal| value.eq_ignore_ascii_case(literal));
    // The fixed prefix and restricted literal alphabet exclude context markers
    // for Python's short-literal exceptions. Placeholder and existing masks
    // follow the same isolated-value policy as the YAML guard.
    if !non_secret_bare && yaml_guard::value_requires_mask(value) {
        add(out, Category::LiteralPasswordAssignment, start, end)?;
    }
    Ok(())
}

/// The short/document-context exemptions and ambiguous bare scheme syntax
/// are left to the full Python policy even when lexical spans are available.
fn definite_password(
    line: &str,
    candidates: &mut Vec<Candidate>,
) -> Result<Option<std::ops::Range<usize>>, ScanError> {
    spans(line, candidates)?;
    let Some(candidate) = candidates.pop() else {
        return Ok(None);
    };
    let range = candidate.byte_range();
    let value = &line[range.clone()];
    if matches!(value.len(), 4 | 8) {
        return Ok(None);
    }
    if line
        .as_bytes()
        .get(range.end)
        .is_some_and(|ch| matches!(ch, b' ' | b'\t'))
        && ["bearer", "basic", "token"]
            .iter()
            .any(|scheme| value.eq_ignore_ascii_case(scheme))
    {
        return Ok(None);
    }
    Ok(Some(range))
}

pub(super) fn has_definite_line(text: &str) -> Result<bool, ScanError> {
    let mut candidates = Vec::new();
    for line in text.split_inclusive('\n') {
        if definite_password(line, &mut candidates)?.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

fn definite_bearer(line: &str) -> Option<std::ops::Range<usize>> {
    let hspace = |ch| matches!(ch, ' ' | '\t');
    let line = line
        .strip_suffix('\n')
        .map_or(line, |line| line.strip_suffix('\r').unwrap_or(line));
    let (header, rest) = line.split_once(':')?;
    let header = header.trim_matches(hspace);
    if !header.eq_ignore_ascii_case("authorization")
        && !header.eq_ignore_ascii_case("proxy-authorization")
    {
        return None;
    }
    let (scheme, token_raw) = rest.trim_start_matches(hspace).split_once(hspace)?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token_raw.trim_start_matches(hspace);
    let start = line.len() - token.len();
    let token = token.trim_end_matches(hspace);
    if !token.bytes().all(|byte| {
        byte.is_ascii_alphanumeric()
            || matches!(byte, b'_' | b'~' | b'+' | b'/' | b'.' | b'=' | b'*' | b'-')
    }) {
        return None;
    }
    let value = token.trim_end_matches('.');
    (!matches!(value.len(), 4 | 8) && yaml_guard::value_requires_mask(value))
        .then_some(start..start + value.len())
}

pub(super) fn has_definite_bearer_line(text: &str) -> bool {
    text.split_inclusive('\n')
        .any(|line| definite_bearer(line).is_some())
}

pub(super) fn definite_ranges(text: &str) -> Result<Vec<std::ops::Range<usize>>, ScanError> {
    let mut spans = Vec::new();
    let mut candidates = Vec::new();
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        if let Some(span) = definite_bearer(line).or(definite_password(line, &mut candidates)?) {
            if spans.len() >= super::MAX_CANDIDATES {
                return Err(ScanError::TooManyCandidates);
            }
            spans.push(offset + span.start..offset + span.end);
        }
        offset += line.len();
    }
    Ok(spans)
}
