//! Exact CPython 3.12 Markdown publication stopgap, not a general YAML parser.

use super::{MAX_INPUT_BYTES, ScanError, python312_word};

fn horizontal_space(ch: char) -> bool {
    matches!(ch, ' ' | '\t')
}

fn split_line_at(ch: char) -> bool {
    matches!(
        ch,
        '\n' | '\r' | '\x0b' | '\x0c' | '\x1c'..='\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}'
    )
}

fn regex_ascii_letter(ch: char, wanted: u8) -> bool {
    ch.eq_ignore_ascii_case(&char::from(wanted))
        || matches!((wanted, ch), (b'i', 'İ' | 'ı') | (b'k', 'K') | (b's', 'ſ'))
}

fn regex_ascii_keyword(text: &str, keyword: &[u8]) -> bool {
    let mut chars = text.chars();
    keyword
        .iter()
        .all(|&b| chars.next().is_some_and(|ch| regex_ascii_letter(ch, b)))
        && chars.next().is_none()
}

fn benign_tail(tail: &str) -> bool {
    let tail = tail.trim_start_matches(horizontal_space);
    tail.is_empty() || tail.starts_with('#')
}

fn credential_key(line: &str) -> bool {
    const SUFFIXES: [&[u8]; 5] = [b"password", b"secret", b"apikey", b"api_key", b"api-key"];
    let Some((key, tail)) = line.split_once(':') else {
        return false;
    };
    let key = key.trim_end_matches(horizontal_space);
    let key = if let Some(quote @ ('\'' | '"')) = key.chars().next() {
        let Some(unquoted) = key[1..].strip_suffix(quote) else {
            return false;
        };
        unquoted
    } else {
        key
    };
    benign_tail(tail)
        && SUFFIXES.iter().any(|suffix| {
            let mut key = key.chars().rev();
            suffix
                .iter()
                .rev()
                .all(|&b| key.next().is_some_and(|ch| regex_ascii_letter(ch, b)))
                && key.all(|ch| matches!(ch, '.' | '-') || python312_word(ch))
        })
}

fn quoted_value(line: &str) -> Option<&str> {
    let (keyword, tail) = line.split_once(':')?;
    let keyword = keyword.trim_end_matches(horizontal_space);
    if !regex_ascii_keyword(keyword, b"default") && !regex_ascii_keyword(keyword, b"example") {
        return None;
    }
    let tail = tail.trim_start_matches(horizontal_space);
    let quote = tail.chars().next()?;
    if !matches!(quote, '\'' | '"') {
        return None;
    }
    let body = &tail[1..];
    let mut chars = body.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        if quote == '"' && ch == '\\' {
            chars.next()?;
        } else if ch == quote {
            // Python's single-quoted pattern consumes pairs as raw content.
            if quote == '\'' && chars.peek().is_some_and(|&(_, next)| next == quote) {
                chars.next();
            } else {
                return benign_tail(&body[index + 1..]).then_some(&body[..index]);
            }
        }
    }
    None
}

fn placeholder(value: &str) -> bool {
    if let Some(inner) = value
        .strip_prefix('<')
        .and_then(|text| text.strip_suffix('>'))
    {
        return !inner.is_empty() && !inner.contains(['<', '>', '\r', '\n']);
    }
    if !value.starts_with(['y', 'Y']) {
        return false;
    }
    let mut parts = value.split(['_', '-']);
    let Some(first) = parts.next() else {
        return false;
    };
    if !regex_ascii_keyword(first, b"your") {
        return false;
    }
    let Some(last) = parts.next_back() else {
        return false;
    };
    regex_ascii_keyword(last, b"here")
        && parts.all(|part| {
            !part.is_empty()
                && part
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, 'İ' | 'ı' | 'K' | 'ſ'))
        })
}

pub(super) fn value_requires_mask(value: &str) -> bool {
    // Python passes an isolated value to _requires_mask; a short exact
    // password/changeme/test therefore cannot also contain a context marker.
    !value.is_empty()
        && !value
            .bytes()
            .all(|byte| matches!(byte, b'*' | b'\r' | b'\n'))
        && !placeholder(value)
}

// CPython 3.12 casefold, projected to lowercase ASCII letters and a
// separator for each other code point. Sufficient for ASCII substring hints.
fn ascii_casefold_fragment(ch: char) -> &'static [u8] {
    let folded = ch.to_ascii_lowercase();
    if folded.is_ascii_lowercase() {
        let index = usize::from(folded as u8 - b'a');
        return &b"abcdefghijklmnopqrstuvwxyz"[index..index + 1];
    }
    match ch {
        'ß' | 'ẞ' => b"ss",
        'İ' => b"i.",
        'ŉ' => b".n",
        'ſ' => b"s",
        'ǰ' => b"j.",
        'ẖ' => b"h.",
        'ẗ' => b"t.",
        'ẘ' => b"w.",
        'ẙ' => b"y.",
        'ẚ' => b"a.",
        'K' => b"k",
        'ﬀ' => b"ff",
        'ﬁ' => b"fi",
        'ﬂ' => b"fl",
        'ﬃ' => b"ffi",
        'ﬄ' => b"ffl",
        'ﬅ' | 'ﬆ' => b"st",
        _ => b".",
    }
}

fn has_credential_hint(text: &str) -> bool {
    // The normal lowercase spelling is already casefolded. Avoid allocating a
    // second full document for simple inputs, retaining the exact projected
    // Unicode fallback when the literal form isn't present.
    if ["password", "secret", "api"]
        .iter()
        .any(|hint| text.contains(hint))
    {
        return true;
    }
    let mut projection = Vec::with_capacity(text.len());
    for ch in text.chars() {
        projection.extend_from_slice(ascii_casefold_fragment(ch));
    }
    [b"password" as &[u8], b"secret", b"api"]
        .iter()
        .any(|hint| projection.windows(hint.len()).any(|window| window == *hint))
}

/// Check the quoted YAML credential-default/example stopgap used by Python's
/// Markdown publication guard. Only the exact CPython 3.12 Unicode rules are
/// qualified. A false result does not certify absence of other credentials,
/// validate a snapshot, or authorize publication.
pub fn has_unmasked_yaml_default(text: &str) -> Result<bool, ScanError> {
    if text.len() > MAX_INPUT_BYTES {
        return Err(ScanError::InputTooLarge);
    }
    let mut credential_indents = Vec::new();
    for line in text.split(split_line_at) {
        let content = line.trim_start_matches(horizontal_space);
        if content.is_empty() || content.starts_with('#') {
            continue;
        }
        let width = line.len() - content.len();
        while credential_indents
            .last()
            .is_some_and(|&prior| width <= prior)
        {
            credential_indents.pop();
        }
        if !credential_indents.is_empty() && quoted_value(content).is_some_and(value_requires_mask)
        {
            // The recognized default/example itself supplies the first Python
            // casefold hint. A dotless 'ı' can satisfy the regex for "api" yet
            // still require a credential hint elsewhere in the entire text.
            return Ok(has_credential_hint(text));
        }
        if credential_key(content) {
            credential_indents.push(width);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use sha2::{Digest, Sha256};

    use super::ascii_casefold_fragment;

    #[test]
    fn complete_casefold_projection_matches_cpython312() {
        let oracle: serde_json::Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/yaml_default_python_oracle.json"
        ))
        .unwrap();
        let mut digest = Sha256::new();
        for code in 0..=0x10_FFFF {
            let projection = char::from_u32(code).map_or(b"." as &[u8], ascii_casefold_fragment);
            digest.update(projection);
            digest.update([0]);
        }
        assert_eq!(
            format!("{:x}", digest.finalize()),
            oracle["casefold_projection_sha256"].as_str().unwrap()
        );
    }
}
