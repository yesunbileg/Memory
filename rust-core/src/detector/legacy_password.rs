//! Raw v3 command flag and pgpass value spans, not a publication decision.

use std::ops::Range;

use super::{Candidate, Category, ScanError, add, python_whitespace, python312_word};

pub(super) fn horizontal(ch: char) -> bool {
    matches!(ch, ' ' | '\t')
}

pub(super) fn regex_prefix<'a>(input: &'a str, prefix: &[u8]) -> Option<&'a str> {
    let mut chars = input.chars();
    for &wanted in prefix {
        let ch = chars.next()?;
        if !ch.eq_ignore_ascii_case(&char::from(wanted))
            && !matches!((wanted, ch), (b'i', 'İ' | 'ı') | (b'k', 'K') | (b's', 'ſ'))
        {
            return None;
        }
    }
    Some(chars.as_str())
}

fn command_value(input: &str, user_separator: char) -> Option<Range<usize>> {
    let user_and_password = input
        .strip_prefix(horizontal)?
        .trim_start_matches(horizontal);
    let user_end = user_and_password.find(|ch| ch == user_separator || python_whitespace(ch))?;
    if user_end == 0 {
        return None;
    }
    let password = user_and_password[user_end..].strip_prefix(user_separator)?;
    let end = password
        .find(|ch| python_whitespace(ch) || matches!(ch, '$' | '@' | '"' | '\'' | '`'))
        .unwrap_or(password.len());
    let start = input.len() - password.len();
    (end != 0).then_some(start..start + end)
}

fn command_span(line: &str) -> Option<Range<usize>> {
    let command = line.trim_start_matches(horizontal);
    if let Some(tail) =
        regex_prefix(command, b"curl").and_then(|tail| tail.strip_prefix(horizontal))
    {
        // Python tries the earliest valid -u/--user, even inside an option
        // (a literal parameter/name syntax check would change v3 policy).
        let line_end = tail.find(['\r', '\n']).unwrap_or(tail.len());
        let offset = line.len() - tail.len();
        for (flag, _) in tail[..line_end].match_indices('-') {
            let flag_tail = &tail[flag..line_end];
            let value =
                regex_prefix(flag_tail, b"-u").or_else(|| regex_prefix(flag_tail, b"--user"));
            let Some(value) = value else {
                continue;
            };
            if let Some(span) = command_value(value, ':') {
                let start = offset + line_end - value.len();
                return Some(start + span.start..start + span.end);
            }
        }
        None
    } else if let Some(tail) = regex_prefix(command, b"sqlplus") {
        let offset = line.len() - tail.len();
        command_value(tail, '/').map(|span| offset + span.start..offset + span.end)
    } else {
        None
    }
}

fn python312_decimal(ch: char) -> bool {
    if ch.is_ascii() {
        return ch.is_ascii_digit();
    }
    let code = u32::from(ch);
    let ranges = super::python312_word_ranges::NON_ASCII_DECIMAL_RANGES;
    let index = ranges.partition_point(|&(_, last)| last < code);
    ranges.get(index).is_some_and(|&(first, _)| first <= code)
}

fn pgpass_span(line: &str) -> Option<Range<usize>> {
    // '$' before LF, but not before CR. Keep a CR in the value so the
    // historical regex continues to reject a CRLF pgpass record.
    let line = line.strip_suffix('\n').unwrap_or(line);
    let mut fields = line.splitn(5, ':');
    let word_field = |field: &str| {
        !field.is_empty()
            && field
                .chars()
                .all(|ch| python312_word(ch) || matches!(ch, '.' | '-'))
    };
    if !word_field(fields.next()?) {
        return None;
    }
    let mut port_length = 0;
    for ch in fields.next()?.chars() {
        port_length += 1;
        if port_length > 5 || !python312_decimal(ch) {
            return None;
        }
    }
    if port_length < 2 || !word_field(fields.next()?) || !word_field(fields.next()?) {
        return None;
    }
    let password = fields.next()?;
    if password.is_empty() || password.chars().any(python_whitespace) {
        return None;
    }
    Some(line.len() - password.len()..line.len())
}

/// Whole-source pgpass decisions for the ordinary policy-3 batch. Unlike
/// advisory scans, return every lexical match, including exempt values.
/// Unsupported contextual casefold or size refuses the entire family.
pub(crate) fn pgpass_policy_ranges(text: &str) -> Option<Vec<(Range<usize>, bool)>> {
    applied_policy_ranges(text, pgpass_span)
}

/// The admitted command family is deliberately ASCII-only. The original
/// owner retains all other inputs and independently verifies every decision.
pub(crate) fn command_password_policy_ranges(text: &str) -> Option<Vec<(Range<usize>, bool)>> {
    if !text.is_ascii() {
        return None;
    }
    // The owner's original case-sensitive hint gate is part of policy 3.
    if !["curl ", "sqlplus ", "curl\t", "sqlplus\t"]
        .iter()
        .any(|hint| text.contains(hint))
    {
        return Some(Vec::new());
    }
    applied_policy_ranges(text, command_span)
}

fn applied_policy_ranges(
    text: &str,
    matcher: fn(&str) -> Option<Range<usize>>,
) -> Option<Vec<(Range<usize>, bool)>> {
    if text.len() > super::MAX_INPUT_BYTES {
        return None;
    }
    let mut decisions = Vec::new();
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        if let Some(local) = matcher(line) {
            if decisions.len() >= super::MAX_CANDIDATES {
                return None;
            }
            let range = offset + local.start..offset + local.end;
            let value = text.get(range.clone())?;
            let mut mask = super::yaml_guard::value_requires_mask(value);
            if mask && matches!(value.chars().take(9).count(), 4 | 8) {
                // Python's contextual short-literal exception uses casefold,
                // not lowercase. Do not assume that a non-ASCII short value
                // cannot fold to password/changeme/test.
                if !value.is_ascii() {
                    return None;
                }
                if ["password", "changeme", "test"]
                    .iter()
                    .any(|literal| value.eq_ignore_ascii_case(*literal))
                {
                    // Same original-source 160/100 code-point window as
                    // _requires_mask. No byte-based approximation.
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
                    if !context.is_ascii() {
                        return None;
                    }
                    let folded = context.to_ascii_lowercase();
                    mask = ![
                        "template",
                        "placeholder",
                        ".env.example",
                        "fixture",
                        "your_api_key_here",
                    ]
                    .iter()
                    .any(|marker| folded.contains(*marker));
                }
            }
            decisions.push((range, mask));
        }
        offset += line.len();
    }
    Some(decisions)
}

pub(super) fn spans(text: &str, out: &mut Vec<Candidate>) -> Result<(), ScanError> {
    // Case-sensitive raw gates are part of the production Python oracle,
    // even though its subsequent command regex is case-insensitive.
    let commands = ["curl ", "sqlplus ", "curl\t", "sqlplus\t"]
        .iter()
        .any(|hint| text.contains(hint));
    let pgpass = text.contains(':');
    if !commands && !pgpass {
        return Ok(());
    }
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        for (category, span) in [
            (
                Category::CommandPassword,
                commands.then(|| command_span(line)).flatten(),
            ),
            (
                Category::Pgpass,
                pgpass.then(|| pgpass_span(line)).flatten(),
            ),
        ] {
            if let Some(span) = span {
                add(out, category, offset + span.start, offset + span.end)?;
            }
        }
        offset += line.len();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use sha2::{Digest, Sha256};

    use super::{super::python312_word_ranges::PYTHON312_DECIMAL_MASK_SHA256, python312_decimal};

    #[test]
    fn all_scalar_decimal_memberships_match_cpython312_regex_oracle() {
        let flags: Vec<_> = (0..=0x10_FFFF)
            .map(|code| u8::from(char::from_u32(code).is_some_and(python312_decimal)))
            .collect();
        assert_eq!(
            format!("{:x}", Sha256::digest(flags)),
            PYTHON312_DECIMAL_MASK_SHA256
        );
    }
}
