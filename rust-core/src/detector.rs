//! Experimental Python masking-policy-3 advisory; never an upload gate.
//!
//! Covers only named explicit regex/PEM categories. Python's full recognizer
//! and post-mask verifier remain required, even when this reports nothing.
//! Results contain only category labels and byte coordinates, not matched text.

use std::collections::HashMap;
use std::ops::Range;

mod entropy;

pub use entropy::{EntropyPreview, scan_entropy};
mod authorization_header;
pub(crate) use authorization_header::policy_ranges as authorization_header_policy_ranges;
mod contextual_default;
mod english_prose;
mod legacy_password;
pub(crate) use legacy_password::{command_password_policy_ranges, pgpass_policy_ranges};
mod literal_password;
mod mongolian_prose;
pub mod outbound_negative;
pub(crate) mod prose_negative;
mod python312_word_ranges;
mod sql_password;
mod subscript_password;
mod yaml_guard;

pub use yaml_guard::has_unmasked_yaml_default;

pub const MAX_INPUT_BYTES: usize = 2 * 1024 * 1024;
const MAX_CANDIDATES: usize = 10_000;
const MAX_PEM_ENDS: usize = 10_000;

/// Exact implemented portion of Python's policy. Do not extend the caller's
/// interpretation when this enum grows: there is no clean/authorized verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Category {
    ProviderToken,
    Webhook,
    PrivateKeyPayload,
    CredentialQuery,
    DatabasePasswordFlag,
    GoogleCookie,
    Jwt,
    CommandPassword,
    Pgpass,
    SqlPassword,
    UrlPassword,
    LiteralPasswordAssignment,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanError {
    InputTooLarge,
    TooManyCandidates,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    category: Category,
    bytes: Range<usize>,
}

impl Candidate {
    pub fn category(&self) -> Category {
        self.category
    }

    /// Offsets into the original immutable UTF-8 input, not character positions.
    pub fn byte_range(&self) -> Range<usize> {
        self.bytes.clone()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct PartialScan {
    candidates: Vec<Candidate>,
}

impl PartialScan {
    pub fn candidates(&self) -> &[Candidate] {
        &self.candidates
    }

    pub fn requires_python_verification(&self) -> bool {
        true
    }
}

fn add(
    candidates: &mut Vec<Candidate>,
    category: Category,
    start: usize,
    end: usize,
) -> Result<(), ScanError> {
    if candidates.len() >= MAX_CANDIDATES {
        return Err(ScanError::TooManyCandidates);
    }
    candidates.push(Candidate {
        category,
        bytes: start..end,
    });
    Ok(())
}

fn alphanumeric(b: u8) -> bool {
    b.is_ascii_alphanumeric()
}

fn token_char(b: u8) -> bool {
    alphanumeric(b) || matches!(b, b'_' | b'-')
}

fn consume(b: &[u8], from: usize, accepts: impl Fn(u8) -> bool) -> usize {
    from + b[from..]
        .iter()
        .copied()
        .take_while(|&ch| accepts(ch))
        .count()
}

fn prefixed(
    b: &[u8],
    prefix: &[u8],
    at_least: usize,
    accepts: impl Fn(u8) -> bool,
) -> Option<usize> {
    if !b.starts_with(prefix) {
        return None;
    }
    let end = consume(b, prefix.len(), accepts);
    (end - prefix.len() >= at_least).then_some(end)
}

fn provider_end(b: &[u8]) -> Option<usize> {
    match b.first().copied()? {
        b's' => prefixed(b, b"sk_live_", 10, alphanumeric)
            .or_else(|| prefixed(b, b"sk_test_", 10, alphanumeric))
            .or_else(|| prefixed(b, b"sk-", 20, token_char)),
        b'r' => prefixed(b, b"rk_live_", 10, alphanumeric)
            .or_else(|| prefixed(b, b"rk_test_", 10, alphanumeric)),
        b'w' => prefixed(b, b"whsec_", 10, alphanumeric),
        b'x' if b.starts_with(b"xox")
            && b.get(3).is_some_and(|ch| b"abcdprs".contains(ch))
            && b.get(4) == Some(&b'-') =>
        {
            let end = consume(b, 5, |ch| alphanumeric(ch) || ch == b'-');
            (end >= 15).then_some(end)
        }
        b'A' => prefixed(b, b"AIza", 10, token_char).or_else(|| {
            if !b.starts_with(b"AKIA") {
                return None;
            }
            let key = b.get(4..20)?;
            key.iter()
                .all(|ch| ch.is_ascii_digit() || ch.is_ascii_uppercase())
                .then_some(20)
        }),
        b'y' => prefixed(b, b"ya29.", 10, token_char),
        b'S' if b.starts_with(b"SG.") => {
            let middle = consume(b, 3, token_char);
            if middle < 15 || b.get(middle) != Some(&b'.') {
                return None;
            }
            let end = consume(b, middle + 1, token_char);
            (end - middle > 16).then_some(end)
        }
        b'h' => prefixed(b, b"hvs.", 20, token_char),
        b'g' => prefixed(b, b"github_pat_", 10, |ch| alphanumeric(ch) || ch == b'_')
            .or_else(|| prefixed(b, b"glpat-", 10, token_char))
            .or_else(|| {
                if !b.starts_with(b"gh")
                    || !b.get(2).is_some_and(|ch| b"pousr".contains(ch))
                    || b.get(3) != Some(&b'_')
                {
                    return None;
                }
                let end = consume(b, 4, alphanumeric);
                (end >= 24).then_some(end)
            }),
        b'n' => prefixed(b, b"npm_", 10, alphanumeric),
        b'0'..=b'9' => {
            let digits = consume(b, 0, |ch| ch.is_ascii_digit());
            if !(8..=12).contains(&digits) {
                return None;
            }
            prefixed(&b[digits..], b":AA", 24, token_char).map(|end| digits + end)
        }
        _ => None,
    }
}

fn provider_matches(text: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    let b = text.as_bytes();
    let mut cursor = 0;
    std::iter::from_fn(move || {
        while cursor < b.len() {
            let boundary = cursor == 0 || !token_char(b[cursor - 1]);
            if let Some(bytes) = boundary.then(|| provider_end(&b[cursor..])).flatten() {
                let end = cursor + bytes;
                if b.get(end).is_none_or(|&ch| !token_char(ch)) {
                    let span = cursor..end;
                    cursor = end;
                    return Some(span);
                }
            }
            cursor += 1;
        }
        None
    })
}

fn provider_spans(text: &str, out: &mut Vec<Candidate>) -> Result<(), ScanError> {
    for span in provider_matches(text) {
        add(out, Category::ProviderToken, span.start, span.end)?;
    }
    Ok(())
}

/// A match in these explicit provider formats always requires masking.
/// No format can be a placeholder, an existing mask, or a short fixture.
pub fn has_unmasked_provider_token(text: &str) -> Result<bool, ScanError> {
    if text.len() > MAX_INPUT_BYTES {
        return Err(ScanError::InputTooLarge);
    }
    Ok(provider_matches(text).next().is_some())
}

/// All exact provider matches in a bounded UTF-8 snapshot, in source order.
pub fn provider_token_ranges(text: &str) -> Result<Vec<Range<usize>>, ScanError> {
    if text.len() > MAX_INPUT_BYTES {
        return Err(ScanError::InputTooLarge);
    }
    let spans: Vec<_> = provider_matches(text).take(MAX_CANDIDATES + 1).collect();
    if spans.len() > MAX_CANDIDATES {
        return Err(ScanError::TooManyCandidates);
    }
    Ok(spans)
}

fn webhook_spans(text: &str, out: &mut Vec<Candidate>) -> Result<(), ScanError> {
    const SLACK: &[u8] = b"https://hooks.slack.com/services/";
    const DISCORD: [&[u8]; 2] = [
        b"https://discord.com/api/webhooks/",
        b"https://discordapp.com/api/webhooks/",
    ];
    let mut search_from = 0;
    for (start, _) in text.match_indices("https://") {
        if start < search_from {
            continue;
        }
        let b = &text.as_bytes()[start..];
        let path = if b.starts_with(SLACK) {
            let group = consume(b, SLACK.len(), alphanumeric);
            if group == SLACK.len() || b.get(group) != Some(&b'/') {
                continue;
            }
            let channel = consume(b, group + 1, alphanumeric);
            if channel == group + 1 || b.get(channel) != Some(&b'/') {
                continue;
            }
            channel + 1
        } else if let Some(host) = DISCORD.iter().find(|p| b.starts_with(p)) {
            let id = consume(b, host.len(), |ch| ch.is_ascii_digit());
            if id == host.len() || b.get(id) != Some(&b'/') {
                continue;
            }
            id + 1
        } else {
            continue;
        };
        let end = consume(b, path, token_char);
        if end > path {
            search_from = start + end;
            add(out, Category::Webhook, start, search_from)?;
        }
    }
    Ok(())
}

/// Exact policy-3 webhook matches, in regex finditer order. All matches
/// require masking: the fixed URL prefix excludes all placeholder exemptions.
pub(crate) fn webhook_mask_ranges(text: &str) -> Result<Vec<Range<usize>>, ScanError> {
    if text.len() > MAX_INPUT_BYTES {
        return Err(ScanError::InputTooLarge);
    }
    let mut candidates = Vec::new();
    webhook_spans(text, &mut candidates)?;
    Ok(candidates
        .into_iter()
        .map(|item| item.byte_range())
        .collect())
}

fn query_key_end(input: &str) -> Option<usize> {
    const KEYS: [&[u8]; 5] = [b"token", b"access_token", b"auth_token", b"api_key", b"sig"];
    for key in KEYS {
        let mut letters = input.char_indices();
        let key_matches = key.iter().all(|&wanted| {
            letters.next().is_some_and(|(_, ch)| {
                ch.eq_ignore_ascii_case(&char::from(wanted))
                    // Python re.IGNORECASE extends these ASCII letters.
                    || matches!((wanted, ch), (b'i', 'İ' | 'ı') | (b'k', 'K') | (b's', 'ſ'))
            })
        });
        if let (true, Some((equals, '='))) = (key_matches, letters.next()) {
            return Some(equals + 1);
        }
    }
    None
}

fn python_whitespace(ch: char) -> bool {
    // Python's Unicode \s also includes these four ASCII separators.
    ch.is_whitespace() || matches!(ch, '\u{001c}'..='\u{001f}')
}

fn credential_query_spans(text: &str, out: &mut Vec<Candidate>) -> Result<(), ScanError> {
    let mut cursor = 0;
    while let Some(delimiter) = text[cursor..].find(['?', '&']) {
        cursor += delimiter + 1;
        let Some(key_end) = query_key_end(&text[cursor..]) else {
            continue;
        };
        let start = cursor + key_end;
        let end = text[start..]
            .find(|ch: char| {
                python_whitespace(ch) || matches!(ch, |'&'| '<' | '>' | '"' | '\'' | '`')
            })
            .map_or(text.len(), |offset| start + offset);
        if start < end {
            add(out, Category::CredentialQuery, start, end)?;
            // Like Python finditer, do not search again inside a matched value.
            cursor = end;
        }
    }
    Ok(())
}

/// Complete standalone query lexical candidates, without dropping short
/// contextual literals or placeholders. The production owner qualifies them.
pub(crate) fn credential_query_candidate_ranges(
    text: &str,
) -> Result<Vec<Range<usize>>, ScanError> {
    if text.len() > MAX_INPUT_BYTES {
        return Err(ScanError::InputTooLarge);
    }
    let mut candidates = Vec::new();
    credential_query_spans(text, &mut candidates)?;
    Ok(candidates
        .into_iter()
        .map(|item| item.byte_range())
        .collect())
}

/// Exact scoped query-value matches except the policy's short contextual
/// literals, which must still be qualified by the caller's legacy oracle.
pub fn credential_query_mask_ranges(text: &str) -> Result<Vec<Range<usize>>, ScanError> {
    if text.len() > MAX_INPUT_BYTES {
        return Err(ScanError::InputTooLarge);
    }
    let mut spans = Vec::new();
    credential_query_spans(text, &mut spans)?;
    Ok(spans
        .into_iter()
        .map(|candidate| candidate.byte_range())
        .filter(|range| {
            let value = &text[range.clone()];
            !matches!(value.chars().take(9).count(), 4 | 8)
                && yaml_guard::value_requires_mask(value)
        })
        .collect())
}

/// Match CPython 3.12 regex \w, which uses alphanumeric characters and '_'.
/// Rust's broader Unicode Alphabetic property includes certain marks that
/// Python treats as boundaries. The table is pinned to Python 3.12's Unicode
/// version rather than silently following the compiler or any Python 3.13+.
fn python312_word(ch: char) -> bool {
    if ch.is_ascii() {
        return ch.is_ascii_alphanumeric() || ch == '_';
    }
    let code = u32::from(ch);
    let ranges = python312_word_ranges::NON_ASCII_WORD_RANGES;
    let index = ranges.partition_point(|&(_, last)| last < code);
    ranges.get(index).is_some_and(|&(first, _)| first <= code)
}

fn python312_word_start(text: &str, start: usize) -> bool {
    text[..start]
        .chars()
        .next_back()
        .is_none_or(|ch| !python312_word(ch))
}

#[cfg(test)]
mod word_boundary_tests {
    use sha2::{Digest, Sha256};

    use super::{python312_word, python312_word_ranges::PYTHON312_WORD_MASK_SHA256};

    #[test]
    fn all_scalar_memberships_match_cpython312_regex_oracle() {
        let flags: Vec<_> = (0..=0x10_FFFF)
            .map(|code| u8::from(char::from_u32(code).is_some_and(python312_word)))
            .collect();
        assert_eq!(
            format!("{:x}", Sha256::digest(flags)),
            PYTHON312_WORD_MASK_SHA256
        );
    }
}

fn scheme_alpha(ch: char) -> bool {
    // Python's Unicode IGNORECASE adds these four to [a-z].
    ch.is_ascii_alphabetic() || matches!(ch, 'İ' | 'ı' | 'ſ' | 'K')
}

fn url_password_spans(text: &str, out: &mut Vec<Candidate>) -> Result<(), ScanError> {
    let scheme_char = |ch: char| scheme_alpha(ch) || ch.is_ascii_digit() || "+.-".contains(ch);
    let mut search_from = 0;
    for (marker, separator) in text.match_indices("://") {
        if marker < search_from {
            continue;
        }
        // The scheme is the suffix of this ASCII-class run; a word
        // boundary may occur after a dot or hyphen inside the run.
        let prefix = &text[search_from..marker];
        let run_start = search_from + prefix.trim_end_matches(scheme_char).len();
        if !text[run_start..marker]
            .char_indices()
            .any(|(offset, ch)| scheme_alpha(ch) && python312_word_start(text, run_start + offset))
        {
            continue;
        }
        let user = marker + separator.len();
        let Some(user_len) =
            text[user..].find(|ch| python_whitespace(ch) || matches!(ch, '/' | '@' | ':'))
        else {
            continue;
        };
        if text.as_bytes()[user + user_len] != b':' {
            continue;
        }
        let start = user + user_len + 1;
        let Some(value_len) =
            text[start..].find(|ch| python_whitespace(ch) || matches!(ch, '/' | '@'))
        else {
            continue;
        };
        let end = start + value_len;
        if start < end && text.as_bytes()[end] == b'@' {
            add(out, Category::UrlPassword, start, end)?;
            search_from = end + 1;
        }
    }
    Ok(())
}

/// Exact URL-userinfo value spans covered by the bounded CPython 3.12 slice.
/// Short contextual values must be handled by the legacy policy.
pub fn url_password_mask_ranges(text: &str) -> Result<Vec<Range<usize>>, ScanError> {
    if text.len() > MAX_INPUT_BYTES {
        return Err(ScanError::InputTooLarge);
    }
    let mut candidates = Vec::new();
    url_password_spans(text, &mut candidates)?;
    Ok(candidates
        .into_iter()
        .map(|candidate| candidate.byte_range())
        .filter(|range| {
            let value = &text[range.clone()];
            !matches!(value.chars().take(9).count(), 4 | 8)
                && yaml_guard::value_requires_mask(value)
        })
        .collect())
}

fn google_cookie_spans(text: &str, out: &mut Vec<Candidate>) -> Result<(), ScanError> {
    const PREFIXES: [&str; 5] = [
        "__Secure-1PSID=",
        "__Secure-3PSID=",
        "SID=",
        "HSID=",
        "SAPISID=",
    ];
    let mut search_from = 0;
    for (start, ch) in text.char_indices() {
        if start < search_from || !matches!(ch, '_' | 'S' | 'H') {
            continue;
        }
        let Some(prefix) = PREFIXES
            .iter()
            .find(|prefix| text[start..].starts_with(**prefix))
        else {
            continue;
        };
        if !python312_word_start(text, start) {
            continue;
        }
        let value = start + prefix.len();
        let end = text[value..]
            .find(|ch: char| python_whitespace(ch) || matches!(ch, ';' | ',' | '"' | '\''))
            .map_or(text.len(), |offset| value + offset);
        if value < end {
            add(out, Category::GoogleCookie, value, end)?;
            search_from = end;
        }
    }
    Ok(())
}

fn qualified_cookie_candidates(
    text: &str,
) -> Result<impl Iterator<Item = Range<usize>> + '_, ScanError> {
    if text.len() > MAX_INPUT_BYTES {
        return Err(ScanError::InputTooLarge);
    }
    let mut spans = Vec::new();
    google_cookie_spans(text, &mut spans)?;
    Ok(spans
        .into_iter()
        .map(|candidate| candidate.byte_range())
        .filter(move |range| {
            let value = &text[range.clone()];
            !matches!(value.chars().take(9).count(), 4 | 8)
                && yaml_guard::value_requires_mask(value)
        }))
}

/// Definite Google-cookie matches under the CPython 3.12 masking oracle.
/// Four/eight scalar values need the caller's short-literal context check;
/// do not give a positive verdict from those values alone.
pub fn google_cookie_mask_ranges(text: &str) -> Result<Vec<Range<usize>>, ScanError> {
    Ok(qualified_cookie_candidates(text)?.collect())
}

pub fn has_unmasked_google_cookie(text: &str) -> Result<bool, ScanError> {
    Ok(qualified_cookie_candidates(text)?.next().is_some())
}

fn jwt_spans(text: &str, out: &mut Vec<Candidate>) -> Result<(), ScanError> {
    let b = text.as_bytes();
    let mut search_from = 0;
    for (start, marker) in text.match_indices("eyJ") {
        if start < search_from || !python312_word_start(text, start) {
            continue;
        }
        let first = start + marker.len();
        let first_end = consume(b, first, token_char);
        // A later marker in the same ASCII token run only shortens its
        // first segment and has the same remaining suffix. Do not rescan
        // that entire run for each failed marker in malformed input.
        search_from = first_end;
        if first_end - first < 12 || b.get(first_end) != Some(&b'.') {
            continue;
        }
        let second = first_end + 1;
        let second_end = consume(b, second, token_char);
        if second_end - second < 12 || b.get(second_end) != Some(&b'.') {
            continue;
        }
        let third = second_end + 1;
        let end = consume(b, third, token_char);
        if end - third >= 12 {
            add(out, Category::Jwt, start, end)?;
            search_from = end;
        }
    }
    Ok(())
}

/// Whole-input standalone JWT candidates, preserving the original detector's
/// CPython 3.12 word boundaries and non-overlapping greedy match order.
/// The owner validates against the running policy and independently rechecks
/// the redacted result. No negative scan is an upload authorization.
pub(crate) fn jwt_mask_ranges(text: &str) -> Result<Vec<Range<usize>>, ScanError> {
    if text.len() > MAX_INPUT_BYTES {
        return Err(ScanError::InputTooLarge);
    }
    let mut candidates = Vec::new();
    jwt_spans(text, &mut candidates)?;
    Ok(candidates
        .into_iter()
        .map(|item| item.byte_range())
        .collect())
}

fn database_flag_span(line: &str) -> Option<Range<usize>> {
    let inline_space = |ch| matches!(ch, ' ' | '\t');
    let mut command = line.trim_start_matches(inline_space);
    if let Some(prompt) = command.strip_prefix('$') {
        if !prompt.starts_with(inline_space) {
            return None;
        }
        command = prompt.trim_start_matches(inline_space);
    }
    let options = ["mysql", "mysqldump", "mariadb"]
        .into_iter()
        .filter_map(|name| command.strip_prefix(name))
        .find_map(|tail| tail.strip_prefix(inline_space))?;
    // Python first greedily consumes every horizontal separator following
    // the command. If that prevents a match, it backtracks only as far as
    // one separator. A later valid flag thus wins over one adjacent to the
    // command when the greedy branch has a match (even after literal '&').
    let scan = |options: &str| {
        let gap_end = options
            .find(['\r', '\n', ';', '|'])
            .unwrap_or(options.len());
        for (offset, triple) in options.as_bytes()[..gap_end].windows(3).enumerate() {
            if !matches!(triple[0], b' ' | b'\t') || &triple[1..] != b"-p" {
                continue;
            }
            let start = offset + 3;
            let tail = &options[start..];
            let Some(first) = tail.chars().next() else {
                continue;
            };
            if python_whitespace(first) || matches!(first, '$' | '\'' | '"' | '`' | ';' | '&' | '|')
            {
                continue;
            }
            let len = tail
                .find(|ch: char| python_whitespace(ch) || matches!(ch, ';' | '&' | '|'))
                .unwrap_or(tail.len());
            let offset_in_line = line.len() - options.len();
            return Some(offset_in_line + start..offset_in_line + start + len);
        }
        None
    };
    let greedy = options.trim_start_matches(inline_space);
    scan(greedy).or_else(|| {
        (greedy.len() != options.len())
            .then(|| scan(options))
            .flatten()
    })
}

fn database_flag_spans(text: &str, out: &mut Vec<Candidate>) -> Result<(), ScanError> {
    // Match the Python hint gate and its LF-only multiline anchors.
    if !text.contains("mysql") && !text.contains("mariadb") {
        return Ok(());
    }
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        if let Some(bytes) = database_flag_span(line) {
            add(
                out,
                Category::DatabasePasswordFlag,
                offset + bytes.start,
                offset + bytes.end,
            )?;
        }
        offset += line.len();
    }
    Ok(())
}

/// Standalone database-flag lexical ranges plus policy-3 mask decisions.
/// The legacy oracle owns Unicode contextual exemptions outside the admitted
/// ASCII context. A refusal discards the complete family, never a partial plan.
pub(crate) fn database_flag_policy_ranges(text: &str) -> Option<Vec<(Range<usize>, bool)>> {
    if text.len() > MAX_INPUT_BYTES {
        return None;
    }
    let mut candidates = Vec::new();
    database_flag_spans(text, &mut candidates).ok()?;
    let mut decisions = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        let range = candidate.byte_range();
        let value = text.get(range.clone())?;
        let mut mask = yaml_guard::value_requires_mask(value);
        if mask && matches!(value.chars().take(9).count(), 4 | 8) {
            // Exact policy-3 short-literal context is a Python casefold of
            // 160 preceding and 100 following Unicode scalar values.
            // Do not approximate it with byte offsets or Unicode lowercase.
            if !value.is_ascii() {
                return None;
            }
            if ["password", "changeme", "test"]
                .iter()
                .any(|literal| value.eq_ignore_ascii_case(*literal))
            {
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
    Some(decisions)
}

fn pem_label(text: &str, label_start: usize) -> Option<(&str, usize)> {
    let b = text.as_bytes();
    let mut cursor = label_start;
    loop {
        for suffix in [b"PRIVATE KEY-----".as_slice(), b"PRIVATE KEY BLOCK-----"] {
            if b[cursor..].starts_with(suffix) {
                let end = cursor + suffix.len();
                return Some((&text[label_start..end - 5], end));
            }
        }
        let word_end = consume(b, cursor, |ch| {
            ch.is_ascii_uppercase() || ch.is_ascii_digit()
        });
        if cursor == word_end || b.get(word_end) != Some(&b' ') {
            return None;
        }
        cursor = word_end + 1;
    }
}

fn pem_spans(text: &str, out: &mut Vec<Candidate>) -> Result<(), ScanError> {
    const END: &str = "-----END ";
    const BEGIN: &str = "-----BEGIN ";
    let mut ends: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut count = 0;
    // Index end markers once. Searching each remainder independently can scan
    // unbounded quadratic work for many nested, distinct labels.
    for (begin, _) in text.match_indices(END) {
        if let Some((label, _)) = pem_label(text, begin + END.len()) {
            if count >= MAX_PEM_ENDS {
                return Err(ScanError::TooManyCandidates);
            }
            count += 1;
            ends.entry(label).or_default().push(begin);
        }
    }
    let mut search_from = 0;
    for (begin, _) in text.match_indices(BEGIN) {
        if begin < search_from {
            continue;
        }
        if let Some((label, end)) = pem_label(text, begin + BEGIN.len()) {
            // Python's begin regex uses nonoverlapping finditer matches.
            search_from = end;
            let close = ends
                .get(label)
                .and_then(|offsets| offsets.get(offsets.partition_point(|&at| at < end)));
            match close.copied() {
                Some(close) if close > end => {
                    add(out, Category::PrivateKeyPayload, end, close)?;
                }
                Some(_) => {}
                None => {
                    // Python includes the initial marker for an unterminated
                    // private-key block and ignores later candidate markers.
                    add(out, Category::PrivateKeyPayload, begin, text.len())?;
                    break;
                }
            }
        }
    }
    Ok(())
}

/// Merge all private-key payload spans as the production masker does,
/// including a malformed opener consuming its entire remaining message.
pub fn private_key_mask_ranges(text: &str) -> Result<Vec<Range<usize>>, ScanError> {
    if text.len() > MAX_INPUT_BYTES {
        return Err(ScanError::InputTooLarge);
    }
    let mut spans = Vec::new();
    pem_spans(text, &mut spans)?;
    let mut merged: Vec<Range<usize>> = Vec::new();
    for candidate in spans {
        let range = candidate.byte_range();
        if let Some(last) = merged.last_mut() {
            if range.start <= last.end {
                last.end = last.end.max(range.end);
                continue;
            }
        }
        merged.push(range);
    }
    Ok(merged)
}

/// Detect unmasked payload in this one PEM family, with the same nested/open
/// behavior as the Python publication gate. A negative result is not a clean
/// snapshot verdict; future versions may support additional key syntax.
pub fn has_unmasked_private_key(text: &str) -> Result<bool, ScanError> {
    if text.len() > MAX_INPUT_BYTES {
        return Err(ScanError::InputTooLarge);
    }
    let mut spans = Vec::new();
    pem_spans(text, &mut spans)?;
    Ok(spans.iter().any(|candidate| {
        text.as_bytes()[candidate.byte_range()]
            .iter()
            .any(|&byte| !matches!(byte, b'*' | b'\r' | b'\n'))
    }))
}

/// Positive residual evidence for complete, simple password assignment lines.
pub fn has_unmasked_simple_password(text: &str) -> Result<bool, ScanError> {
    if text.len() > MAX_INPUT_BYTES {
        return Err(ScanError::InputTooLarge);
    }
    literal_password::has_definite_line(text)
}

/// One bounded positive check for the two supported assignment subsets.
pub fn has_unmasked_bounded_assignment(text: &str) -> Result<bool, ScanError> {
    if text.len() > MAX_INPUT_BYTES {
        return Err(ScanError::InputTooLarge);
    }
    Ok(literal_password::has_definite_bearer_line(text)
        || literal_password::has_definite_line(text)?)
}

/// Replacement ranges for the qualified standalone assignments and explicit token families.
pub fn bounded_assignment_mask_ranges(text: &str) -> Result<Vec<Range<usize>>, ScanError> {
    if text.len() > MAX_INPUT_BYTES {
        return Err(ScanError::InputTooLarge);
    }
    let mut spans = literal_password::definite_ranges(text)?;
    subscript_password::append(text, &mut spans)?;
    mongolian_prose::append(text, &mut spans)?;
    english_prose::append(text, &mut spans)?;
    contextual_default::append(text, &mut spans)?;
    let mut tokens = Vec::new();
    database_flag_spans(text, &mut tokens)?;
    // Coarse, case-insensitive P cue avoids the SQL scan on typical tails.
    // Under Python re.IGNORECASE, P has no other Unicode spelling.
    if text
        .as_bytes()
        .iter()
        .any(|&byte| matches!(byte, b'p' | b'P'))
    {
        sql_password::spans(text, &mut tokens)?;
    }
    legacy_password::spans(text, &mut tokens)?;
    webhook_spans(text, &mut tokens)?;
    url_password_spans(text, &mut tokens)?;
    credential_query_spans(text, &mut tokens)?;
    jwt_spans(text, &mut tokens)?;
    for candidate in tokens {
        let range = candidate.byte_range();
        let value = &text[range.clone()];
        if !value.bytes().all(|byte| byte == b'*') {
            spans.push(range);
        }
    }
    spans.sort_unstable_by_key(|range| (range.start, range.end));
    let mut merged: Vec<Range<usize>> = Vec::new();
    for range in spans {
        match merged.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => merged.push(range),
        }
    }
    Ok(merged)
}

/// Policy-3 exemptions on the exact original context. The complete native
/// gate only calls this within its admitted ASCII/Cyrillic grammar, whose
/// casefold agrees with ASCII lowercasing for these ASCII context markers.
pub(crate) fn value_requires_mask_at(text: &str, range: &Range<usize>) -> bool {
    let value = &text[range.clone()];
    if !yaml_guard::value_requires_mask(value) {
        return false;
    }
    if ["password", "changeme", "test"]
        .iter()
        .any(|literal| value.eq_ignore_ascii_case(literal))
    {
        let left = text[..range.start]
            .char_indices()
            .rev()
            .nth(159)
            .map_or(0, |(i, _)| i);
        let right = text[range.end..]
            .char_indices()
            .nth(100)
            .map_or(text.len(), |(i, _)| range.end + i);
        let context = text[left..right].to_ascii_lowercase();
        if [
            "template",
            "placeholder",
            ".env.example",
            "fixture",
            "your_api_key_here",
        ]
        .iter()
        .any(|marker| context.contains(marker))
        {
            return false;
        }
    }
    true
}

/// Advisory raw match locations for explicit classes. Python must still apply
/// policy exceptions (for example placeholders), all unsupported classes
/// (including most assignments and entropy), and final verification.
/// Resource-limit errors offer no advisory candidates.
pub fn scan_explicit(text: &str) -> Result<PartialScan, ScanError> {
    if text.len() > MAX_INPUT_BYTES {
        return Err(ScanError::InputTooLarge);
    }
    let mut candidates = Vec::new();
    provider_spans(text, &mut candidates)?;
    webhook_spans(text, &mut candidates)?;
    google_cookie_spans(text, &mut candidates)?;
    jwt_spans(text, &mut candidates)?;
    credential_query_spans(text, &mut candidates)?;
    url_password_spans(text, &mut candidates)?;
    database_flag_spans(text, &mut candidates)?;
    legacy_password::spans(text, &mut candidates)?;
    sql_password::spans(text, &mut candidates)?;
    literal_password::spans(text, &mut candidates)?;
    pem_spans(text, &mut candidates)?;
    candidates.sort_unstable_by_key(|item| (item.bytes.start, item.bytes.end, item.category));
    Ok(PartialScan { candidates })
}
