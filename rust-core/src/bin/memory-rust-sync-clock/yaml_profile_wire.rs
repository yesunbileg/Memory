//! Whole-field masks for exact flat YAML credential exports, not a YAML parser.
//! Nested, unquoted, escaped, commented, and mixed documents are not admitted.

use std::io::{Read, Write};
use std::ops::Range;

const MAX_INPUT: usize = 2 * 1024 * 1024;
const MAX_FIELDS: usize = 12_288;
const FENCE: &str = "\x60\x60\x60";
const KEYS: [&str; 10] = [
    "password",
    "passwd",
    "passphrase",
    "api_key",
    "access_token",
    "auth_token",
    "refresh_token",
    "client_secret",
    "secret_key",
    "secret",
];

fn horizontal(ch: char) -> bool {
    matches!(ch, ' ' | '\t')
}

fn line_body(line: &str) -> &str {
    line.strip_suffix('\n')
        .map_or(line, |line| line.strip_suffix('\r').unwrap_or(line))
}

fn unquote(text: &str) -> Option<&str> {
    let quote = text.bytes().next()?;
    if !matches!(quote, b'\'' | b'"') {
        return None;
    }
    text.get(1..)?.strip_suffix(char::from(quote))
}

fn row_value(line: &str) -> Option<Range<usize>> {
    let colon = line.find(':')?;
    let raw_key = line[..colon].trim_end_matches(horizontal);
    let key = unquote(raw_key).unwrap_or(raw_key);
    if !KEYS
        .iter()
        .any(|candidate| key.eq_ignore_ascii_case(candidate))
    {
        return None;
    }
    let raw_value = &line[colon + 1..];
    let field = raw_value.trim_matches(horizontal);
    let value = unquote(field)?;
    if value.len() < 9
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'*'))
        || value
            .get(..4)
            .is_some_and(|s| s.eq_ignore_ascii_case("your"))
    {
        return None;
    }
    let start = colon + 2 + raw_value.len() - raw_value.trim_start_matches(horizontal).len();
    Some(start..start + value.len())
}

pub(super) fn ranges(text: &str) -> Option<Vec<Range<usize>>> {
    let mut lines = text.split_inclusive('\n').peekable();
    let fenced = lines.peek().is_some_and(|line| {
        line.ends_with('\n') && matches!(line_body(line).strip_prefix(FENCE), Some("yaml" | "yml"))
    });
    let mut offset = if fenced { lines.next()?.len() } else { 0 };
    let mut closed = false;
    let mut spans = Vec::new();
    while let Some(raw) = lines.next() {
        let line = line_body(raw);
        if fenced && line == FENCE && lines.peek().is_none() {
            closed = true;
            break;
        }
        if !line.chars().all(horizontal) && !matches!(line, "---" | "...") {
            let value = row_value(line)?;
            if spans.len() >= MAX_FIELDS {
                return None;
            }
            spans.push(offset + value.start..offset + value.end);
        }
        offset += raw.len();
    }
    if spans.is_empty() || (fenced && !closed) {
        return None;
    }
    Some(spans)
}

pub fn run(input: impl Read, mut output: impl Write) -> Option<()> {
    let mut raw = Vec::new();
    input
        .take((MAX_INPUT + 1) as u64)
        .read_to_end(&mut raw)
        .ok()?;
    if raw.len() > MAX_INPUT || !raw.is_ascii() {
        return None;
    }
    let spans = ranges(std::str::from_utf8(&raw).ok()?)?;
    let mut reply = Vec::from(b"YVM1");
    for span in spans {
        reply.extend_from_slice(&u32::try_from(span.start).ok()?.to_le_bytes());
        reply.extend_from_slice(&u32::try_from(span.end).ok()?.to_le_bytes());
        reply.resize(reply.len() + span.len(), b'*');
    }
    output.write_all(&reply).ok()
}

#[cfg(test)]
mod tests {
    use super::run;

    #[test]
    fn atomically_masks_only_simple_quoted_top_level_pairs() {
        let sample = b"api_key: 'synthetic-token'\n";
        let mut out = Vec::new();
        assert_eq!(run(sample.as_slice(), &mut out), Some(()));
        assert_eq!(out, b"YVM1\x0a\0\0\0\x19\0\0\0***************");
        for invalid in [
            b"api_key: unquoted-value".as_slice(),
            b"api_key: 'synthetic-token' # comment",
            b"  api_key: 'synthetic-token'",
            b"root:\n  api_key: 'synthetic-token'",
            b"api_key: >\n  complex value",
            b"api_key: 'value '' with quotes'",
            b"api_key: 'your_secret_here'",
            b"api_key: '\xff'",
        ] {
            out.clear();
            assert_eq!(run(invalid, &mut out), None);
            assert!(out.is_empty());
        }
    }
}
