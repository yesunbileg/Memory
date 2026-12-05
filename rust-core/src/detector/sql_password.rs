//! Raw v3 SQL password spans. Placeholder checks still belong to Python.
use std::ops::Range;

use super::legacy_password::{horizontal, regex_prefix};
use super::{Candidate, Category, ScanError, add, python_whitespace};

fn after_space(input: &str) -> Option<&str> {
    Some(
        input
            .strip_prefix(horizontal)?
            .trim_start_matches(horizontal),
    )
}

fn password(input: &str) -> Option<(&str, usize)> {
    let tail = after_space(regex_prefix(input, b"password")?)?;
    let value = tail.strip_prefix(['\'', '"']).unwrap_or(tail);
    let bytes = value
        .find(|ch: char| python_whitespace(ch) || matches!(ch, ';' | '\'' | '"'))
        .unwrap_or(value.len());
    (bytes > 0).then_some((value, bytes))
}

fn statement(input: &str) -> Option<(&str, usize)> {
    let operation = regex_prefix(input, b"create").or_else(|| regex_prefix(input, b"alter"))?;
    let target = after_space(operation)?;
    let remainder = regex_prefix(target, b"user").or_else(|| regex_prefix(target, b"role"))?;
    // The lazy regex consumes at least one character after USER/ROLE and
    // then tries the first horizontal run that introduces a valid PASSWORD.
    let mut candidates = remainder.chars();
    candidates.next()?;
    let mut rest = candidates.as_str();
    while let Some(offset) = rest.find(horizontal) {
        rest = rest[offset..].trim_start_matches(horizontal);
        let value = regex_prefix(rest, b"with")
            .and_then(after_space)
            .and_then(password)
            .or_else(|| password(rest));
        if value.is_some() {
            return value;
        }
    }
    None
}

fn comment(input: &str) -> Option<(&str, usize)> {
    // Python's greedy [^\r\n]* before -- chooses the rightmost valid marker.
    for (start, _) in input.rmatch_indices("--") {
        let tail = &input[start + 2..];
        let Some(word) = after_space(tail) else {
            continue;
        };
        let suffix = regex_prefix(word, b"temp")
            .and_then(after_space)
            .or_else(|| regex_prefix(word, b"temporary").and_then(after_space));
        if let Some(value) = suffix.and_then(password) {
            return Some(value);
        }
    }
    None
}

fn value_range(line: &str, comments: bool) -> Option<Range<usize>> {
    // ^ is anchored only after LF; its \s* may consume other Unicode
    // whitespace and CR at the start, but the remainder cannot cross CR/LF.
    let trimmed = line.trim_start_matches(python_whitespace);
    let statement_possible = matches!(trimmed.as_bytes().first(), Some(b'a' | b'A' | b'c' | b'C'));
    if !comments && !statement_possible {
        return None;
    }
    let body = trimmed
        .split_once('\r')
        .map_or(trimmed, |(before, _)| before);
    // The first alternative wins, even if a later SQL comment also matches.
    let (value, bytes) = (if statement_possible {
        statement(body)
    } else {
        None
    })
    .or_else(|| if comments { comment(body) } else { None })?;
    let start = line.len() - trimmed.len() + body.len() - value.len();
    Some(start..start + bytes)
}

pub(super) fn spans(text: &str, out: &mut Vec<Candidate>) -> Result<(), ScanError> {
    // Every matching statement/comment necessarily satisfies the Python hint:
    // its literal ASCII-case/long-s PASSWORD plus CREATE, ALTER or --.
    let mut offset = 0;
    // Neither CREATE/ALTER nor the literal comment marker has a Unicode
    // prefix ambiguity under Python re.IGNORECASE. Leave password spellings
    // (including long s) to the exact parser.
    let comments = text.contains("--");
    for line in text.split('\n') {
        if let Some(range) = value_range(line, comments) {
            add(
                out,
                Category::SqlPassword,
                offset + range.start,
                offset + range.end,
            )?;
        }
        // split excludes the LF separator; the final offset is unused.
        offset += line.len() + 1;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::value_range;

    #[test]
    fn branch_guards_leave_password_parsing_to_the_exact_matcher() {
        let statement = "  ALTER USER Ж WITH PaſsWord example";
        let found = value_range(statement, false).unwrap();
        assert_eq!(&statement[found], "example");
        let comment = "Монгол -- temporary PASSWORD жишээ";
        assert!(value_range(comment, false).is_none());
        let found = value_range(comment, true).unwrap();
        assert_eq!(&comment[found], "жишээ");
        assert!(value_range("Кирилл ALTER USER Ж WITH PASSWORD fixture", false).is_none());
    }
}
