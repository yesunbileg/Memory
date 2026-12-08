//! Closed English prose literal candidates, verified against the document's policy.
use std::ops::Range;

use super::legacy_password::{horizontal, regex_prefix};
use super::mongolian_prose::closed_literal;
use super::{MAX_CANDIDATES, ScanError};

const COMPOUNDS: &[(&[u8], &[u8])] = &[
    (b"api", b"key"),
    (b"private", b"key"),
    (b"secret", b"key"),
    (b"client", b"secret"),
    (b"auth", b"token"),
    (b"access", b"token"),
    (b"refresh", b"token"),
    (b"session", b"token"),
    (b"vault", b"token"),
    (b"bot", b"token"),
];
const SIMPLE: &[&[u8]] = &[b"password", b"passwd", b"passphrase", b"secret"];

fn hspace(text: &str) -> Option<&str> {
    Some(
        text.strip_prefix(horizontal)?
            .trim_start_matches(horizontal),
    )
}

fn verb_value(input: &str) -> Option<&str> {
    let verb = hspace(input)?;
    let rest = [b"is".as_slice(), b"was", b"were", b"are"]
        .iter()
        .find_map(|word| regex_prefix(verb, word))?
        .trim_start_matches(horizontal);
    let rest = rest
        .strip_prefix(':')
        .unwrap_or(rest)
        .trim_start_matches(horizontal);
    let rest = [b"set".as_slice(), b"changed"]
        .iter()
        .find_map(|verb| {
            regex_prefix(rest, verb)
                .and_then(hspace)
                .and_then(|text| regex_prefix(text, b"to"))
                .and_then(hspace)
        })
        .unwrap_or(rest);
    Some(rest)
}

fn literal_at(input: &str) -> Option<Range<usize>> {
    let compounds = COMPOUNDS.iter().filter_map(|(left, right)| {
        let tail = regex_prefix(input, left)?;
        regex_prefix(tail.strip_prefix([' ', '_', '-']).unwrap_or(tail), right)
    });
    let names = compounds.chain(SIMPLE.iter().filter_map(|name| regex_prefix(input, name)));
    for tail in names {
        let value = tail
            .trim_start_matches(horizontal)
            .strip_prefix(':')
            .map(|text| text.trim_start_matches(horizontal))
            .or_else(|| verb_value(tail));
        if let Some(span) = value.and_then(|value| closed_literal(input, value)) {
            return Some(span);
        }
    }
    None
}

pub(super) fn append(text: &str, out: &mut Vec<Range<usize>>) -> Result<(), ScanError> {
    let mut offset = 0;
    for raw in text.split_inclusive('\n') {
        if !raw.contains(['\'', '"']) {
            offset += raw.len();
            continue;
        }
        let line = raw.strip_suffix('\n').unwrap_or(raw);
        let line = line.strip_suffix('\r').unwrap_or(line);
        let mut previous = None;
        let mut consumed = 0;
        for (at, ch) in line.char_indices() {
            if at >= consumed
                && matches!(
                    ch.to_ascii_lowercase(),
                    'a' | 'b' | 'c' | 'p' | 'r' | 's' | 'v' | 'ſ'
                )
                && !previous.is_some_and(|c: char| c.is_ascii_alphanumeric())
            {
                if let Some(span) = literal_at(&line[at..]) {
                    if out.len() >= MAX_CANDIDATES {
                        return Err(ScanError::TooManyCandidates);
                    }
                    consumed = at + span.end + 1;
                    out.push(offset + at + span.start..offset + at + span.end);
                }
            }
            previous = Some(ch);
        }
        offset += raw.len();
    }
    Ok(())
}
