//! Complete masking for narrow standalone dotenv credential exports.
//! The verified reply carries spans and stars only, not source text.

use std::io::{Read, Write};
use std::ops::Range;

const MAX_INPUT: usize = 2 * 1024 * 1024;
const MAX_ROWS: usize = 12_288;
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
const FENCE: &str = "\x60\x60\x60";

fn horizontal(ch: char) -> bool {
    matches!(ch, ' ' | '\t')
}

fn line_body(line: &str) -> &str {
    line.strip_suffix('\n')
        .map_or(line, |line| line.strip_suffix('\r').unwrap_or(line))
}

fn row_value(line: &str) -> Option<Range<usize>> {
    let equals = line.find('=')?;
    let key = line[..equals].trim_matches(horizontal);
    if !KEYS
        .iter()
        .any(|candidate| key.eq_ignore_ascii_case(candidate))
    {
        return None;
    }
    let raw = &line[equals + 1..];
    let field = raw.trim_matches(horizontal);
    let start = equals + 1 + (raw.len() - raw.trim_start_matches(horizontal).len());
    let quote = field
        .bytes()
        .next()
        .filter(|byte| matches!(byte, b'\'' | b'"'));
    let (value, value_start) = if let Some(quote) = quote {
        (field.get(1..)?.strip_suffix(char::from(quote))?, start + 1)
    } else {
        (field, start)
    };
    if value.len() < 9
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'*'))
        || value
            .get(..4)
            .is_some_and(|s| s.eq_ignore_ascii_case("your"))
        || (quote.is_none() && value.eq_ignore_ascii_case("undefined"))
    {
        return None;
    }
    Some(value_start..value_start + value.len())
}

pub(super) fn ranges(text: &str) -> Option<Vec<Range<usize>>> {
    let mut lines = text.split_inclusive('\n').peekable();
    let fenced = lines.peek().is_some_and(|line| {
        line.ends_with('\n')
            && line_body(line)
                .strip_prefix(FENCE)
                .is_some_and(|s| matches!(s, "env" | "dotenv"))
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
        if !line.chars().all(horizontal) {
            let value = row_value(line)?;
            if spans.len() >= MAX_ROWS {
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
    let mut reply = Vec::from(b"EVM1");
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
    fn fenced_and_unfenced_proofs_are_atomic_and_content_free() {
        let simple = b"API_KEY='synthetic-token'\n";
        let mut result = Vec::new();
        assert_eq!(run(simple.as_slice(), &mut result), Some(()));
        assert_eq!(result, b"EVM1\x09\0\0\0\x18\0\0\0***************");
        for unsupported in [
            b"API_KEY='synthetic-token'\nother data is not an env export",
            b"API_KEY=undefined".as_slice(),
            b"SECRET=your_token_here",
            b"password=\"abc\xff\"",
            b"\x60\x60\x60env\nAPI_KEY='synthetic-token'\n",
            b"\x60\x60\x60env\nAPI_KEY='synthetic-token'\n\x60\x60\x60\nother text",
        ] {
            result.clear();
            assert_eq!(run(unsupported, &mut result), None);
            assert!(result.is_empty());
        }
    }
}
