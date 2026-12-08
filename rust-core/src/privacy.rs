//! Policy-4 raw payload preparation and historical policy-3 privacy helpers.
//! Policy 4 never calls a detector or masker. Authenticated scope, publication
//! admission, journal state and transport security remain the caller's duties.
//! The legacy policy-3 functions are retained for old callers until their
//! snapshot policy and admission wiring are migrated together.

use std::ops::Range;

use sha2::{Digest, Sha256};

use crate::detector::{
    Category, MAX_INPUT_BYTES, ScanError, has_unmasked_yaml_default, outbound_negative,
    scan_entropy, scan_explicit, value_requires_mask_at,
};
use crate::render::mask_exact_byte_spans;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SensitiveDataError {
    reason: &'static str,
}

impl SensitiveDataError {
    pub const fn new(reason: &'static str) -> Self {
        Self { reason }
    }

    pub const fn reason(&self) -> &'static str {
        self.reason
    }
}

impl std::fmt::Display for SensitiveDataError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Publication blocked: {}", self.reason)
    }
}

impl std::error::Error for SensitiveDataError {}

impl From<ScanError> for SensitiveDataError {
    fn from(err: ScanError) -> Self {
        match err {
            ScanError::InputTooLarge => Self::new("input exceeds privacy scan budget"),
            ScanError::TooManyCandidates => Self::new("too many candidate secret spans"),
        }
    }
}

pub fn snapshot_sha256(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

/// Prepared policy-4 bytes with their integrity digest; not send authorization.
/// Borrowing the original UTF-8 avoids allocation or content transformation.
pub struct RawOutboundPayload<'a> {
    pub content: &'a str,
    pub content_sha256: String,
}

/// Direct policy-4 preparation. No detection, masking, recovery or filtering.
/// The only traversal of the content here is SHA-256 for snapshot integrity.
pub fn prepare_raw_outbound(content: &str) -> RawOutboundPayload<'_> {
    RawOutboundPayload {
        content,
        content_sha256: snapshot_sha256(content),
    }
}

const UNSUPPORTED: &str = "input outside proven native masking grammar";
const LABELS: [&str; 13] = [
    "api_key",
    "google_cookie",
    "jwt",
    "url_password",
    "database_password_flag",
    "webhook",
    "credential_query",
    "command_password",
    "pgpass",
    "sql_password",
    "credential_default",
    "credential_assignment",
    "private_key",
];

#[derive(Default)]
struct Plan {
    spans: Vec<Range<usize>>,
    labels: Vec<&'static str>,
}

impl Plan {
    fn record(&mut self, label: &'static str, range: Range<usize>) {
        self.spans.push(range);
        if !self.labels.contains(&label) {
            self.labels.push(label);
        }
    }
}

fn line(text: &str) -> &str {
    text.strip_suffix('\n')
        .map_or(text, |s| s.strip_suffix('\r').unwrap_or(s))
}

fn horizontal(c: char) -> bool {
    matches!(c, ' ' | '\t')
}

fn simple_atom(value: &str) -> bool {
    !value.is_empty()
        && value.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '_' | '-' | '*')
                || matches!(c, 'А'..='Я' | 'а'..='я' | 'Ё' | 'ё' | 'Ө' | 'ө' | 'Ү' | 'ү')
        })
}

fn ascii_atom(value: &str) -> bool {
    value.is_ascii() && simple_atom(value)
}

fn empty_call(value: &str) -> bool {
    let Some(name) = value.strip_suffix("()") else {
        return false;
    };
    name.as_bytes()
        .first()
        .is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_')
        && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

/// Complete scope for a single ordinary literal assignment, including the
/// Python plain-line literal exception, short example context and an empty
/// identifier call. No multiline, interpolation, annotation, cookie pair,
/// arbitrary concatenation, nested expression or unknown name is admitted here.
fn simple_assignment(text: &str) -> Option<Option<Range<usize>>> {
    let body = line(text);
    let (name, tail) = body.split_once('=')?;
    let name = name.trim_matches(horizontal);
    if ![
        "password",
        "db_password",
        "passwd",
        "passphrase",
        "api_key",
        "api-key",
        "apikey",
        "client_secret",
        "secret",
        "secret_key",
        "private_key",
        "access_token",
        "refresh_token",
        "session_token",
        "auth_token",
        "bot_token",
        "vault_token",
    ]
    .iter()
    .any(|known| name.eq_ignore_ascii_case(known))
    {
        return None;
    }

    let value = tail.trim_matches(horizontal);
    let start = body.len() - tail.trim_start_matches(horizontal).len();
    if empty_call(value) {
        return Some(None);
    }
    let (atom, at, quoted, comment) =
        if let Some(q) = value.chars().next().filter(|c| matches!(c, '"' | '\'')) {
            let (atom, suffix) = value[1..].split_once(q)?;
            let suffix = suffix.trim_matches(horizontal);
            if !suffix.is_empty()
                && !suffix
                    .strip_prefix('+')
                    .is_some_and(|rest| empty_call(rest.trim_matches(horizontal)))
            {
                return None;
            }
            (atom, start + 1, true, false)
        } else if let Some((atom, comment)) = value.split_once(" # ") {
            // Limit the comment to a single known contextual marker. Other
            // comments may themselves contain further sensitive assignments.
            if ![
                "fixture",
                "template",
                "placeholder",
                ".env.example",
                "your_api_key_here",
            ]
            .iter()
            .any(|known| comment.eq_ignore_ascii_case(known))
            {
                return None;
            }
            (atom, start, false, true)
        } else {
            (value, start, false, false)
        };
    if !(if quoted {
        atom.split(horizontal)
            .all(|part| part.is_empty() || simple_atom(part))
    } else {
        ascii_atom(atom)
    }) {
        return None;
    }
    // Bare scheme names followed by spaces may route through the optional
    // bearer/basic/token regex branch; don't guess at that grammar.
    if !quoted
        && ["bearer", "basic", "token"]
            .iter()
            .any(|s| atom.eq_ignore_ascii_case(s))
        && (comment || tail.ends_with(horizontal))
    {
        return None;
    }
    if !quoted
        && ["none", "null", "undefined", "nil", "true", "false"]
            .iter()
            .any(|literal| atom.eq_ignore_ascii_case(literal))
    {
        return Some(None);
    }
    let span = at..at + atom.len();
    Some(Some(span))
}

// Additional bounded grammar for independently delimited recovery records.
// Full-field context is retained for the short literal exemptions.
fn neutral_recovery_line(text: &str) -> bool {
    let trimmed = text.trim_matches(horizontal);
    if trimmed.is_empty() {
        return true;
    }
    // These extra code points have no credential cue casefold expansion.
    // Original bytes still go through the explicit and entropy scanners.
    if !trimmed.chars().all(|ch| {
        ch.is_ascii_alphanumeric()
            || matches!(ch, 'А'..='Я' | 'а'..='я' | 'Ё' | 'ё' | 'Ө' | 'ө' | 'Ү' | 'ү')
            || matches!(
                ch,
                ' ' | '\t'
                    | '.'
                    | ','
                    | '!'
                    | '?'
                    | '-'
                    | '#'
                    | '*'
                    | 'é'
                    | '\u{0301}'
                    | '🙂'
                    | '🧪'
            )
    }) {
        return false;
    }
    let normalized: String = trimmed
        .chars()
        .map(|ch| {
            if matches!(ch, 'é' | '\u{0301}' | '🙂' | '🧪') {
                '.'
            } else {
                ch
            }
        })
        .collect();
    outbound_negative::non_entropy_field(&normalized)
}

// Closed triple literal with a restricted payload alphabet. No interpolation,
// escaping, nested assignment or expression suffix is admitted.
fn recovery_triple(text: &str, first_line: &str) -> Option<(Range<usize>, usize)> {
    let (name, tail) = first_line.split_once('=')?;
    if !name
        .trim_matches(horizontal)
        .eq_ignore_ascii_case("password")
    {
        return None;
    }
    let start = first_line.len() - tail.trim_start_matches(horizontal).len();
    let raw = &text[start..];
    let delimiter = if raw.starts_with("\"\"\"") {
        "\"\"\""
    } else if raw.starts_with("'''") {
        "'''"
    } else {
        return None;
    };
    let after_open = &raw[3..];
    let end = after_open.find(delimiter)?;
    let value = &after_open[..end];
    if value.is_empty()
        || !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '*' | '-' | '_' | '\r' | '\n'))
    {
        return None;
    }
    let start = start + 3;
    let trailing = &text[start + end + 3..];
    let cursor = text.len() - trailing.trim_start_matches(horizontal).len();
    let consumed = if cursor == text.len() {
        cursor
    } else if text[cursor..].starts_with("\r\n") {
        cursor + 2
    } else if text[cursor..].starts_with(['\r', '\n']) {
        cursor + 1
    } else {
        return None;
    };
    Some((start..start + end, consumed))
}

// Only complete cookie pairs with a known word boundary and restricted
// values; the whole-field positive scan still supplies all actual spans.
fn recovery_cookie_line(text: &str) -> bool {
    const KEYS: [&str; 5] = ["__Secure-1PSID", "__Secure-3PSID", "SAPISID", "HSID", "SID"];
    let Some(start) = KEYS
        .iter()
        .filter_map(|key| text.find(&format!("{key}=")))
        .min()
    else {
        return false;
    };
    let prefix = &text[..start];
    if !prefix.is_empty()
        && (!prefix.ends_with([' ', '\t', '\u{0301}', '🙂', '🧪'])
            || !neutral_recovery_line(prefix))
    {
        return false;
    }
    text[start..].split("; ").all(|pair| {
        let Some((key, value)) = pair.split_once('=') else {
            return false;
        };
        KEYS.contains(&key)
            && (ascii_atom(value)
                || value
                    .strip_prefix('<')
                    .and_then(|v| v.strip_suffix('>'))
                    .is_some_and(ascii_atom))
    })
}

// An exact whole-line webhook admits no unrelated URL/query grammar.
fn recovery_webhook_line(text: &str) -> bool {
    crate::detector::webhook_mask_ranges(text)
        .is_ok_and(|ranges| ranges.len() == 1 && ranges[0] == (0..text.len()))
}

fn recovery_assignments(text: &str) -> Option<Vec<Range<usize>>> {
    if text.len() > 64 * 1024 {
        return None;
    }
    let mut offset = 0;
    let mut spans = Vec::new();
    let mut seen_assignment = false;
    while offset < text.len() {
        let rest = &text[offset..];
        let end = rest.find(['\r', '\n']).unwrap_or(rest.len());
        let field = &rest[..end];
        if let Some((span, consumed)) = recovery_triple(rest, field) {
            if seen_assignment {
                return None;
            }
            seen_assignment = true;
            spans.push(offset + span.start..offset + span.end);
            offset += consumed;
        } else {
            if let Some(span) = simple_assignment(field) {
                if seen_assignment {
                    return None;
                }
                seen_assignment = true;
                if let Some(span) = span {
                    spans.push(offset + span.start..offset + span.end);
                }
            } else if !(neutral_recovery_line(field)
                || recovery_cookie_line(field)
                || recovery_webhook_line(field))
            {
                return None;
            }
            offset += end;
            if text[offset..].starts_with("\r\n") {
                offset += 2;
            } else if offset < text.len() {
                offset += 1;
            }
        }
        if spans.len() > 10_000 {
            return None;
        }
    }
    Some(spans)
}

fn simple_cookie(text: &str) -> bool {
    let Some((key, value)) = line(text).split_once('=') else {
        return false;
    };
    ["SID", "HSID", "SAPISID", "__Secure-1PSID", "__Secure-3PSID"].contains(&key)
        && ascii_atom(value)
}

fn simple_authorization(text: &str) -> Option<Range<usize>> {
    let body = line(text);
    let (key, tail) = body.split_once(':')?;
    if !["authorization", "proxy-authorization"]
        .iter()
        .any(|k| key.eq_ignore_ascii_case(k))
    {
        return None;
    }
    let (scheme, raw) = tail.trim_start_matches(horizontal).split_once(horizontal)?;
    if !["bearer", "basic", "token"]
        .iter()
        .any(|s| scheme.eq_ignore_ascii_case(s))
    {
        return None;
    }
    let value = raw.trim_matches(horizontal);
    if !ascii_atom(value) {
        return None;
    }
    let start = body.len() - raw.trim_start_matches(horizontal).len();
    Some(start..start + value.len())
}

/// A deliberately bounded, single URL with one token query parameter; no
/// userinfo, path grammar, fragments or secondary assignments are admitted.
fn simple_query(text: &str) -> bool {
    let Some(url) = line(text)
        .strip_prefix("https://")
        .or_else(|| line(text).strip_prefix("http://"))
    else {
        return false;
    };
    let Some((host, value)) = url.split_once("/?token=") else {
        return false;
    };
    !host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        && !host.contains("..")
        && ascii_atom(value)
}

/// Exact unquoted credential key, one indented quoted default/example value.
/// The separate YAML residual guard covers unported structural shapes.
fn simple_yaml(text: &str) -> Option<Range<usize>> {
    let (header, tail) = text.split_once('\n')?;
    let key = header.strip_suffix(':')?;
    if !["password", "secret", "api_key", "api-key", "apikey"]
        .iter()
        .any(|name| key.eq_ignore_ascii_case(name))
    {
        return None;
    }
    let child = line(tail);
    let body = child.trim_start_matches(horizontal);
    if body.len() == child.len() {
        return None;
    }
    let (key, raw) = body.split_once(':')?;
    if !["default", "example"]
        .iter()
        .any(|name| key.eq_ignore_ascii_case(name))
    {
        return None;
    }
    let value = raw.trim_matches(horizontal);
    let quote = value.chars().next().filter(|c| matches!(c, '"' | '\''))?;
    let atom = value[1..].strip_suffix(quote)?;
    if !simple_atom(atom) || !atom.is_ascii() {
        return None;
    }
    let start =
        text.len() - tail.len() + child.len() - raw.trim_start_matches(horizontal).len() + 1;
    Some(start..start + atom.len())
}

fn simple_pem(text: &str) -> bool {
    let Some(body) = line(text)
        .strip_prefix("-----BEGIN PRIVATE KEY-----")
        .and_then(|s| s.strip_suffix("-----END PRIVATE KEY-----"))
    else {
        return false;
    };
    body.starts_with('\n') || body.starts_with("\r\n")
    // The remainder must not include other grammar.
}

fn label(category: Category) -> Option<&'static str> {
    Some(match category {
        Category::ProviderToken => "api_key",
        Category::Webhook => "webhook",
        Category::PrivateKeyPayload => "private_key",
        Category::CredentialQuery => "credential_query",
        Category::DatabasePasswordFlag => "database_password_flag",
        Category::GoogleCookie => "google_cookie",
        Category::Jwt => "jwt",
        Category::CommandPassword => "command_password",
        Category::Pgpass => "pgpass",
        Category::SqlPassword => "sql_password",
        Category::UrlPassword => "url_password",
        // The advisory single-line assignment parser lacks full context.
        Category::LiteralPasswordAssignment => return None,
    })
}

/// Exact classifications for the admitted scope only. Every other input
/// returns a content-free refusal, not an empty list of findings.
fn classify(text: &str) -> Result<Plan, SensitiveDataError> {
    if text.len() > MAX_INPUT_BYTES {
        return Err(ScanError::InputTooLarge.into());
    }
    if !outbound_negative::audited_policy() {
        return Err(SensitiveDataError::new("masking policy source mismatch"));
    }
    let entropy = scan_entropy(text)?;
    let exact_entropy = entropy
        .exact_entropy_ranges()
        .ok_or_else(|| SensitiveDataError::new("indeterminate entropy classification"))?;
    let explicit = scan_explicit(text)?;
    let assignment = simple_assignment(text);
    let recovery = recovery_assignments(text);
    let authorization = simple_authorization(text);
    let yaml = simple_yaml(text);
    let standalone_provider = line(text)
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'))
        && explicit.candidates().iter().any(|c| {
            matches!(c.category(), Category::ProviderToken | Category::Jwt)
                && c.byte_range() == (0..line(text).len())
        });
    let pem = simple_pem(text)
        && line(text)
            .strip_prefix("-----BEGIN PRIVATE KEY-----")
            .and_then(|s| s.strip_suffix("-----END PRIVATE KEY-----"))
            .is_some_and(|s| {
                s.ends_with('\n')
                    && s.chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '\r' | '\n' | '*'))
            });
    if !(outbound_negative::clear(text)
        || outbound_negative::non_entropy_field(text)
        || assignment.is_some()
        || recovery.is_some()
        || authorization.is_some()
        || simple_cookie(text)
        || simple_query(text)
        || yaml.is_some()
        || standalone_provider
        || pem)
    {
        return Err(SensitiveDataError::new(UNSUPPORTED));
    }

    let mut plan = Plan::default();
    for candidate in explicit.candidates() {
        let range = candidate.byte_range();
        if let Some(label) = label(candidate.category()) {
            // PEM payloads never use placeholder exemptions; all non-CR/LF
            // characters must be masked, including spaces.
            let mask = if candidate.category() == Category::PrivateKeyPayload {
                text[range.clone()]
                    .bytes()
                    .any(|b| !matches!(b, b'*' | b'\r' | b'\n'))
            } else {
                value_requires_mask_at(text, &range)
            };
            if mask {
                plan.record(label, range);
            }
        }
    }
    if let Some(Some(span)) = assignment.filter(|_| recovery.is_none()) {
        if value_requires_mask_at(text, &span) {
            plan.record("credential_assignment", span);
        }
    }
    if let Some(spans) = recovery {
        for span in spans {
            if value_requires_mask_at(text, &span) {
                plan.record("credential_assignment", span);
            }
        }
    }
    if let Some(span) = authorization.filter(|span| value_requires_mask_at(text, span)) {
        plan.record("credential_assignment", span);
    }
    if let Some(span) = yaml.filter(|span| value_requires_mask_at(text, span)) {
        plan.record("credential_default", span);
    }
    for span in exact_entropy {
        plan.record("credential_entropy", span.clone());
    }
    plan.labels.sort_by_key(|label| {
        LABELS
            .iter()
            .position(|known| known == label)
            .unwrap_or(LABELS.len())
    });
    Ok(plan)
}

pub fn find_sensitive(text: &str) -> Result<Vec<&'static str>, SensitiveDataError> {
    Ok(classify(text)?.labels)
}

pub fn find_sensitive_spans(text: &str) -> Result<Vec<Range<usize>>, SensitiveDataError> {
    Ok(merge_overlapping_spans(classify(text)?.spans))
}

fn merge_overlapping_spans(mut spans: Vec<Range<usize>>) -> Vec<Range<usize>> {
    spans.sort_unstable_by_key(|r| (r.start, r.end));
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(spans.len());
    for span in spans {
        if span.start >= span.end {
            continue;
        }
        if let Some(last) = merged.last_mut() {
            if span.start <= last.end {
                last.end = last.end.max(span.end);
                continue;
            }
        }
        merged.push(span);
    }
    merged
}

pub fn has_residual_sensitive(text: &str) -> Result<bool, SensitiveDataError> {
    if has_unmasked_yaml_default(text)? {
        return Ok(true);
    }
    Ok(!find_sensitive(text)?.is_empty())
}

/// Historical policy-3 residual check; never call for policy-4 payloads.
pub fn verify_outbound_clean(text: &str) -> Result<(), SensitiveDataError> {
    if has_unmasked_yaml_default(text)? {
        return Err(SensitiveDataError::new(
            "unmasked YAML credential defaults or examples",
        ));
    }
    if !find_sensitive(text)?.is_empty() {
        return Err(SensitiveDataError::new(
            "unmasked sensitive credential detected in outbound payload",
        ));
    }
    Ok(())
}

/// Historical policy-3 masking only. Not policy-4 preparation. A failed
/// scan or residual check must not be converted into a publishable "***".
pub fn redact_sensitive(text: &str) -> Result<String, SensitiveDataError> {
    let spans = find_sensitive_spans(text)?;
    let masked = mask_exact_byte_spans(text, spans)
        .map_err(|_| SensitiveDataError::new("invalid privacy masking plan"))?;
    verify_outbound_clean(&masked)?;
    Ok(masked)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_known_digest() {
        assert_eq!(
            snapshot_sha256("memory"),
            "c064fbca9d9de8dd9bb0624984403b28d0da807a69365d4f7fb09123ecb0c405"
        );
    }

    #[test]
    fn clean_text_passes_outbound_gate() {
        let input = "Discussed Rust migration phases and unit test structure.";
        assert!(verify_outbound_clean(input).is_ok());
        assert_eq!(redact_sensitive(input).expect("clean text"), input);
    }

    #[test]
    fn yaml_default_blocks_outbound() {
        let yaml = "\"password\":\n  default: \"synthetic phrase\"\n";
        assert_eq!(
            verify_outbound_clean(yaml)
                .expect_err("residual YAML")
                .reason(),
            "unmasked YAML credential defaults or examples"
        );
    }

    #[test]
    fn merges_overlapping_spans() {
        assert_eq!(
            merge_overlapping_spans(vec![5..10, 2..6, 12..15, 15..18]),
            vec![2..10, 12..18]
        );
    }
}
