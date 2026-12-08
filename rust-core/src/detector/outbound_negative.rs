//! Complete **negative** for a conservative subset of whole Policy-3 V2
//! Markdown. Checks the original assembled bytes, not independent fields or
//! a sanitized surrogate. None/false always requires the canonical oracle.
use std::sync::OnceLock;

use sha2::{Digest, Sha256};

use super::{python_whitespace, python312_word};

const MAX_BYTES: usize = 64 * 1024;
const MAX_WORDS: usize = 500_000;
const RAW: &[&str] = &[
    "sk_",
    "sk-",
    "rk_",
    "whsec_",
    "xox",
    "AIza",
    "ya29.",
    "SG.",
    "hvs.",
    ":AA",
    "github_pat_",
    "glpat-",
    "npm_",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "AKIA",
    "eyJ",
    "://",
    "-----",
    "hooks.slack.com/",
    "/api/webhooks/",
];
const FOLDED: &[&str] = &[
    "key",
    "pass",
    "secret",
    "token",
    "auth",
    "api",
    "cookie",
    "curl",
    "sqlplus",
    "mysql",
    "mariadb",
    "нууц",
    "нэвтрэх",
    "түлхүүр",
    "токен",
];

const PRIVACY_SHA256: &str = "fae7cfb2740b850886220ee7938e14209b1ce46f068475b91fdd81f9057d6563";
const WORKER_SHA256: &str = "105c72fa1062f1f01094fbbfd066152bd2f58c2424a5e34a436590e493953e46";

#[doc(hidden)]
pub fn policy_sources_match(privacy: &[u8], worker: &[u8]) -> bool {
    format!("{:x}", Sha256::digest(privacy)) == PRIVACY_SHA256
        && format!("{:x}", Sha256::digest(worker)) == WORKER_SHA256
}

pub(crate) fn audited_policy() -> bool {
    // Coupled to the complete portable oracle, not just its detector grammar
    // fingerprint: changing either source requires a new audit of this subset.
    static EXACT: OnceLock<bool> = OnceLock::new();
    *EXACT.get_or_init(|| {
        policy_sources_match(
            include_bytes!("../../../src/ai_memory/privacy.py"),
            include_bytes!("../../../src/ai_memory/rust_mcp_policy3_worker.py"),
        )
    })
}

fn header(text: &str) -> bool {
    let mut lines = text.split('\n');
    let segment = (|| {
        if lines.next()? != "---" || lines.next()? != "schema: 2" {
            return None;
        }
        let segment = lines.next()?.strip_prefix("segment_id: ")?;
        let number = segment.strip_prefix("SEG-")?;
        if !(3..=20).contains(&number.len()) || !number.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        if lines.next()? != "masking_policy: 3" {
            return None;
        }
        let receipt = lines.next()?.strip_prefix("archive_receipt: ")?;
        if receipt.len() != 64
            || !receipt
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || lines.next()? != "timezone: Asia/Ulaanbaatar"
            || lines.next()? != "---"
            || !lines.next()?.is_empty()
            || lines.next()?.strip_prefix("# ")? != segment
            || !lines.next()?.is_empty()
        {
            return None;
        }
        Some(segment)
    })();
    segment.is_some() && lines.next().is_some_and(|line| line.starts_with("## "))
}

fn scalar(ch: char) -> bool {
    ch.is_ascii_alphanumeric()
        || (matches!(ch, 'А'..='Я' | 'а'..='я' | 'Ё' | 'ё' | 'Ө' | 'ө' | 'Ү' | 'ү')
            && python312_word(ch))
        || matches!(
            ch,
            ' ' | '\t'
                | '\r'
                | '\n'
                | '.'
                | ','
                | ';'
                | '!'
                | '?'
                | ':'
                | '-'
                | '+'
                | '/'
                | '_'
                | '\''
                | '"'
                | '`'
                | '['
                | ']'
                | '('
                | ')'
                | '#'
                | '*'
                | '|'
                | '…'
                | '—'
                | '–'
                | '·'
                | '“'
                | '”'
                | '‘'
                | '’'
        )
}

/// Proves only that the exact assembled document is a policy fixed point;
/// not a structural/ownership, HMAC, archival or transport authorization.
#[doc(hidden)]
pub fn clear(text: &str) -> bool {
    header(text) && negative(text)
}

// Field calls are their own canonical policy inputs. Exclude profile syntax,
// quoting, escapes and indentation before applying the same conservative
// whole-field necessary conditions. This never authorizes later Markdown.
pub(crate) fn clear_field(text: &str) -> bool {
    !text.contains(['`', '"', '\'', '[', ']'])
        && !text.split('\n').any(|line| line.starts_with([' ', '\t']))
        && negative(text)
}

// The same audited non-entropy exclusions, with the entropy family left to
// its exact bounded scanner. This is a scope proof, not a clean verdict.
pub(crate) fn non_entropy_field(text: &str) -> bool {
    !text.contains(['`', '"', '\'', '[', ']'])
        && !text.split('\n').any(|line| line.starts_with([' ', '\t']))
        && negative_impl(text, false)
}

fn negative(text: &str) -> bool {
    negative_impl(text, true)
}

fn negative_impl(text: &str, check_entropy: bool) -> bool {
    if text.len() > MAX_BYTES
        || !audited_policy()
        || text.chars().any(|ch| !scalar(ch))
        || text
            .as_bytes()
            .iter()
            .enumerate()
            .any(|(i, b)| *b == b'\r' && text.as_bytes().get(i + 1) != Some(&b'\n'))
        || crate::render::python_word_count(text) > MAX_WORDS
    {
        return false;
    }

    // Missing "=" rules out cookies/query/subscript assignments including
    // cross-line whitespace; missing folded cues rules out every other
    // credential assignment, SQL password and the independent YAML gate.
    // This alphabet's casefold agrees with lowercasing. Raw cues cover
    // provider prefixes, JWT, URL/webhook and PEM independently.
    if RAW.iter().any(|cue| text.contains(cue)) {
        return false;
    }
    let folded = text.to_lowercase();
    if FOLDED.iter().any(|cue| folded.contains(cue)) {
        return false;
    }

    for line in text.split('\n') {
        // PGPASS requires a full line of 4+ colons with no whitespace. A
        // canonical ISO timestamp field has whitespace so remains valid.
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.contains('`') && !matches!(line, "```yaml" | "```") {
            return false;
        }
        if line.bytes().filter(|b| *b == b':').count() >= 4 && !line.chars().any(python_whitespace)
        {
            return false;
        }
    }

    if !check_entropy {
        return true;
    }
    // Conservative superset of actual Python entropy hits. Scan maximal
    // ASCII token runs, including underscores. Never guess entropy, path
    // exemptions or rounding. Exact hex/hyphen-only runs are excluded by
    // Python's grammar, including the canonical 64-byte receipt.
    let bytes = text.as_bytes();
    let token = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_');
    let mut i = 0;
    while i < bytes.len() {
        if !token(bytes[i]) {
            i += 1;
            continue;
        }
        let start = i;
        let (mut letter, mut digit, mut hex) = (false, false, true);
        while i < bytes.len() && token(bytes[i]) {
            let b = bytes[i];
            letter |= b.is_ascii_alphabetic();
            digit |= b.is_ascii_digit();
            hex &= b.is_ascii_hexdigit() || b == b'-';
            i += 1;
        }
        if i - start >= 28 && letter && digit && !hex {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn markdown(body: &str) -> String {
        format!(
            "---\nschema: 2\nsegment_id: SEG-001\nmasking_policy: 3\narchive_receipt: {}\ntimezone: Asia/Ulaanbaatar\n---\n\n# SEG-001\n\n## CG-0123456789abcdef\n\n```yaml\nconversation_id: \"CG-0123456789abcdef\"\nplatform: \"chatgpt\"\ntitle: \"A short note\"\nmodels: [\"gpt-4o\"]\ncreated_at: \"2026-12-07T15:05:08+08:00\"\nupdated_at: null\n```\n\n### User | 12-07 15:05\n\n{body}\n",
            "123a".repeat(16)
        )
    }

    #[test]
    fn exact_structure_and_whole_text_fences() {
        assert!(audited_policy());
        for body in [
            "A short note.",
            "Сайн өдөр.\n\nӨнөөдөр уулзъя.",
            "One colon: test.",
        ] {
            assert!(clear(&markdown(body)), "{body:?}");
        }
        for body in [
            "password:\n\n### ChatGPT\n\n  default: \"blue canoe\"",
            "host:5432:db:user:longliteral",
            "SID=bluecanoe",
            "mysqldump a -pbluecanoe",
            "sqlplus me/bluecanoe",
            "https://a:b@host",
            "xZ5a1d2Lt9J89kOPQ7UehZNp55hu5q_b",
            "key\n[\"value\"]\n=1",
            "A\u{2028}B",
            "A\u{301}B",
            "A\rB",
            "тОкЕн бол \"three fruits\"",
            "ghp_abcdefghijklmnopqrst",
            "12345678:AAzzzzzzzzzzzzzzzzzzzzzzzz",
        ] {
            assert!(!clear(&markdown(body)), "{body:?}");
        }
        assert!(!clear(&markdown("Body.").replacen(
            "schema: 2",
            "schema: 1",
            1
        )));
    }

    #[test]
    #[ignore = "requires the exact offline installed Policy-3 oracle"]
    fn admitted_documents_match_full_portable_oracle() {
        use std::{
            io::Write,
            process::{Command, Stdio},
        };
        let python = std::env::var_os("AI_MEMORY_POLICY_PYTHON").unwrap();
        let mut cases = Vec::new();
        for body in [
            "A simple note.",
            "Plain: one colon.",
            "Сайн мэдээ. Өнөөдөр уулзъя.",
            "A date 2026-01-04 10:20 and a version v2.1.",
            "Four: separated: parts: remain: words.",
            "a:b:c:d:e",
            "notebook note | item1",
            "A short hex id abcdef0123456789abcdef0123456789",
        ] {
            for tail in [
                "",
                "\n\n### ChatGPT | 12-08 05:20\n\nPlain reply.",
                "\r\nМонгол хэл.",
            ] {
                let doc = markdown(&format!("{body}{tail}"));
                if clear(&doc) {
                    cases.push(doc);
                }
            }
        }
        assert!(cases.len() >= 18);
        let mut oracle = Command::new(python)
            .args([
                "-I",
                "-c",
                r#"
import hashlib, json, sys
from ai_memory import rust_mcp_policy3_worker as policy
policy._portable_only()
for content in json.load(sys.stdin):
    raw = content.encode()
    assert policy._verify_outbound(content) == {
        "snapshot_sha256": hashlib.sha256(raw).hexdigest(),
        "byte_length": len(raw),
    }
"#,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        oracle
            .stdin
            .take()
            .unwrap()
            .write_all(&serde_json::to_vec(&cases).unwrap())
            .unwrap();
        assert!(oracle.wait().unwrap().success());
    }
}
