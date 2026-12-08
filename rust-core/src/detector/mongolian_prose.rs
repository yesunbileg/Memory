//! Closed, single-line Mongolian prose literals. The original full policy
//! independently certifies every emitted range; absence is not a safe verdict.
use std::ops::Range;

use super::legacy_password::horizontal;
use super::{MAX_CANDIDATES, ScanError, python312_word, yaml_guard};

const NAMES: &[&[&str]] = &[
    &["нууц", "үг"],
    &["нууц", "үгээ"],
    &["нууц", "үгийг"],
    &["нууц", "үгийн"],
    &["нэвтрэх", "үг"],
    &["нууц", "түлхүүр"],
    &["api", "түлхүүр"],
    &["нууц", "код"],
    &["түлхүүр"],
    &["токен"],
    &["нууц"],
];

fn prefix<'a>(text: &'a str, word: &str) -> Option<&'a str> {
    let mut chars = text.chars();
    for expected in word.chars() {
        if !chars.next()?.to_lowercase().eq([expected]) {
            return None;
        }
    }
    Some(chars.as_str())
}

fn space(text: &str) -> Option<&str> {
    Some(
        text.strip_prefix(horizontal)?
            .trim_start_matches(horizontal),
    )
}

fn literal_at(text: &str, name: &[&str]) -> Option<Range<usize>> {
    let mut tail = text;
    for word in name {
        tail = space(prefix(tail, word)?)?;
    }
    let rest = prefix(tail, "нь").or_else(|| prefix(tail, "бол"))?;
    let rest = rest.trim_start_matches(horizontal);
    let value = rest
        .strip_prefix(':')
        .unwrap_or(rest)
        .trim_start_matches(horizontal);
    closed_literal(text, value)
}

fn direct_literal_at(text: &str, name: &[&str]) -> Option<Range<usize>> {
    let mut tail = text;
    for (index, word) in name.iter().enumerate() {
        if index > 0 && *word == "код" {
            tail = space(tail)?;
        } else {
            tail = tail.trim_start_matches(horizontal);
        }
        tail = prefix(tail, word)?;
    }
    let operator = tail.trim_start_matches(horizontal);
    let value = operator
        .strip_prefix(":=")
        .or_else(|| operator.strip_prefix("=>"))
        .or_else(|| operator.strip_prefix([':', '=']))?
        .trim_start_matches(horizontal);
    closed_literal(text, value)
}

pub(super) fn closed_literal(text: &str, value: &str) -> Option<Range<usize>> {
    let quote = value.chars().next().filter(|c| matches!(c, '\'' | '"'))?;
    let (payload, suffix) = value[1..].split_once(quote)?;
    if !suffix
        .trim_matches(horizontal)
        .chars()
        .all(|c| matches!(c, '.' | '!' | '?' | ','))
        || payload.contains(['\\', '$', '{', '}', '\r', '\n'])
        || matches!(payload.chars().count(), 4 | 8)
        || !yaml_guard::value_requires_mask(payload)
    {
        return None;
    }
    let start = text.len() - value.len() + 1;
    Some(start..start + payload.len())
}

pub(super) fn append(text: &str, out: &mut Vec<Range<usize>>) -> Result<(), ScanError> {
    // These Cyrillic letters are required in every qualified key.
    if !text.contains(['н', 'Н', 'т', 'Т']) {
        return Ok(());
    }
    let mut offset = 0;
    for raw in text.split_inclusive('\n') {
        let line = raw.strip_suffix('\n').unwrap_or(raw);
        let line = line.strip_suffix('\r').unwrap_or(line);
        let mut previous = None;
        let mut consumed = 0;
        for (at, ch) in line.char_indices() {
            if at >= consumed
                && matches!(ch, 'н' | 'Н' | 'т' | 'Т' | 'a' | 'A')
                && !previous.is_some_and(python312_word)
            {
                let rest = &line[at..];
                let span = NAMES
                    .iter()
                    .find_map(|name| direct_literal_at(rest, name))
                    .or_else(|| {
                        (!previous.is_some_and(|prior| matches!(prior, '.' | '-')))
                            .then(|| NAMES.iter().find_map(|name| literal_at(rest, name)))
                            .flatten()
                    });
                if let Some(span) = span {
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
