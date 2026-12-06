//! Complete negative for a restricted policy-3 plain Unicode text alphabet.
//! This is not a generic detector, Markdown parser, or publication verdict.
use super::{python_whitespace, python312_word};

pub(crate) const POLICY_GRAMMAR: &str =
    "cae90a0f239d52d0f3e77bb7b8d54c894e364d5ca501356c7e9d11bc9464289e";

const MAX_FIELD_BYTES: usize = 64 * 1024;
const RAW_CUES: &[&str] = &[
    "AKIA", "AIza", "sk-", "xox", "ya29.", "SG.", "hvs.", "glpat-", "eyJ", "-----", "mysql",
    "mariadb",
];
const CASE_CUES: &[&str] = &[
    "key",
    "pass",
    "secret",
    "token",
    "auth",
    "api",
    "cookie",
    "curl",
    "нууц",
    "нэвтрэх",
    "түлхүүр",
    "токен",
];

fn cyrillic_word(ch: char) -> bool {
    matches!(ch, 'А'..='Я' | 'а'..='я' | 'Ё' | 'ё' | 'Ө' | 'ө' | 'Ү' | 'ү') && python312_word(ch)
}

fn horizontal(ch: char) -> bool {
    matches!(
        ch,
        ' ' | '\t' | '\u{a0}' | '\u{2002}' | '\u{2003}' | '\u{2009}'
    ) && python_whitespace(ch)
}

/// A denied input conveys nothing about whether it contains a credential.
pub(crate) fn clear(text: &str) -> bool {
    if text.is_empty() || text.len() > MAX_FIELD_BYTES {
        return false;
    }
    let mut line_start = true;
    let mut colon = false;
    let mut run = 0;
    let mut letter = false;
    let mut digit = false;
    for (i, ch) in text.char_indices() {
        let space = horizontal(ch);
        if !(ch.is_ascii_alphanumeric()
            || cyrillic_word(ch)
            || space
            || matches!(
                ch,
                '\n' | '\r'
                    | '#'
                    | '*'
                    | '+'
                    | '.'
                    | ','
                    | ';'
                    | '!'
                    | '?'
                    | '-'
                    | '\''
                    | '"'
                    | ':'
                    | '…'
                    | '—'
                    | '–'
                    | '“'
                    | '”'
                    | '‘'
                    | '’'
            ))
        {
            // Combining marks, ambiguous Unicode folds, underscores, escapes,
            // paths and structure all require the canonical Python detector.
            return false;
        }
        if line_start && space {
            // Don't admit indentation-based structured data or code.
            return false;
        }
        if ch == '\r' && text.as_bytes().get(i + 1) != Some(&b'\n') {
            return false;
        }
        if ch == ':' {
            let next = text[i + 1..].chars().next();
            if colon || next.is_some_and(|ch| !horizontal(ch) && !matches!(ch, '\r' | '\n')) {
                return false;
            }
            colon = true;
        }
        line_start = ch == '\n';
        if line_start {
            colon = false;
        }
        if ch.is_ascii_alphanumeric() || ch == '-' {
            run += 1;
            letter |= ch.is_ascii_alphabetic();
            digit |= ch.is_ascii_digit();
            if run >= 28 && letter && digit {
                return false;
            }
        } else {
            // The entropy grammar is explicitly ASCII, independently of
            // Python's Unicode word-boundary table.
            run = 0;
            letter = false;
            digit = false;
        }
    }
    // In the admitted alphabet lowercase and Python casefold coincide.
    // Raw token gates and credential stems are forbidden whether or not their
    // surrounding characters actually form a CPython word boundary.
    if RAW_CUES.iter().any(|cue| text.contains(cue)) {
        return false;
    }
    let folded = text.to_lowercase();
    !CASE_CUES.iter().any(|cue| folded.contains(cue))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn narrow_unicode_alphabet_uses_python_whitespace_and_word_tables() {
        for ch in ['А', 'я', 'Ё', 'ё', 'Ө', 'ө', 'Ү', 'ү'] {
            assert!(python312_word(ch) && cyrillic_word(ch));
        }
        for ch in ['\u{a0}', '\u{2002}', '\u{2003}', '\u{2009}'] {
            assert!(python_whitespace(ch) && horizontal(ch));
            assert!(clear(&format!("Сайн мэдээ:{ch}Өнөөдөр уулзъя.")));
            assert!(!clear(&format!("{ch}Indented Markdown.")));
        }
        assert!(!clear("Нууц үг нь “example”"));
        assert!(!clear("ЖeyJsynthetic"));
        assert!(!clear("clear\u{301}looking"));
        assert!(!clear("A:C:Data"));
        assert!(!clear("Text\u{2028}new"));
        assert!(clear(
            "Ердийн мэдээ: “Өнөөдөр өдөр сайхан байлаа.”\r\nМонгол хэл."
        ));
    }
}
