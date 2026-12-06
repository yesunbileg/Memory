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
