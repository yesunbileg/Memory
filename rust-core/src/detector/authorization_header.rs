//! Complete unquoted LF-line Authorization / Proxy-Authorization scheme values.
//! Only the existing policy-3 colon-assignment branch is represented. The
//! owner must match the exact canonical assignment before using a decision.
use super::{MAX_CANDIDATES, MAX_INPUT_BYTES, yaml_guard};
use std::ops::Range;

fn horizontal(ch: char) -> bool {
    matches!(ch, ' ' | '\t')
}

fn value_char(ch: u8) -> bool {
    ch.is_ascii_alphanumeric()
        || matches!(ch, b'_' | b'~' | b'+' | b'/' | b'.' | b'=' | b'*' | b'-')
}

fn header_value(line: &str) -> Option<Range<usize>> {
    let (header, tail) = line.trim_start_matches(horizontal).split_once(':')?;
    let header = header.trim_end_matches(horizontal);
    if !header.eq_ignore_ascii_case("authorization")
        && !header.eq_ignore_ascii_case("proxy-authorization")
    {
        return None;
    }
    let (scheme, raw) = tail.trim_start_matches(horizontal).split_once(horizontal)?;
    if !["bearer", "basic", "token"]
        .iter()
        .any(|name| scheme.eq_ignore_ascii_case(*name))
    {
        return None;
    }
    let raw = raw.trim_start_matches(horizontal);
    let start = line.len() - raw.len();
    // _AUTH_VALUE is an ASCII character class; canonical masking trims only
    // trailing periods, not other punctuation. The value may have a suffix.
    let end = raw.bytes().take_while(|ch| value_char(*ch)).count();
    let value = raw.get(..end)?.trim_end_matches('.');
    (!value.is_empty()).then_some(start..start + value.len())
}

fn applied(text: &str, range: &Range<usize>) -> Option<bool> {
    let value = text.get(range.clone())?;
    if !yaml_guard::value_requires_mask(value) {
        return Some(false);
    }
    // All admitted token characters are ASCII. Unlike generic plain-line
    // assignments, the colon authorization scheme branch does not exempt
    // none/null/true/false. Only the shared policy-3 contextual literals do.
    if !["password", "changeme", "test"]
        .iter()
        .any(|literal| value.eq_ignore_ascii_case(*literal))
    {
        return Some(true);
    }
    let left = text[..range.start]
        .char_indices()
        .rev()
        .nth(159)
        .map_or(0, |(at, _)| at);
    let right = text[range.end..]
        .char_indices()
        .nth(100)
        .map_or(text.len(), |(at, _)| range.end + at);
    let context = text.get(left..right)?;
    // Do not substitute Unicode lowercase for Python casefold. Refuse the
    // whole family when a short literal requires unsupported context.
    if !context.is_ascii() {
        return None;
    }
    let folded = context.to_ascii_lowercase();
    Some(
        ![
            "template",
            "placeholder",
            ".env.example",
            "fixture",
            "your_api_key_here",
        ]
        .iter()
        .any(|marker| folded.contains(*marker)),
    )
}

pub(crate) fn policy_ranges(text: &str) -> Option<Vec<(Range<usize>, bool)>> {
    if text.len() > MAX_INPUT_BYTES {
        return None;
    }
    let mut output = Vec::new();
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        if let Some(local) = header_value(line) {
            if output.len() >= MAX_CANDIDATES {
                return None;
            }
            let range = offset + local.start..offset + local.end;
            let mask = applied(text, &range)?;
            output.push((range, mask));
        }
        offset += line.len();
    }
    Some(output)
}
