//! Whole-field policy-v3 negative proof for a strict ordinary ASCII prose class.
//! Not the YAML residual publication check, and not a generic detector verdict.

use std::io::{Read, Write};

use sha2::{Digest, Sha256};

const MAX_INPUT: usize = 2 * 1024 * 1024;
const REQUEST: &[u8] = b"RNQ3";
const CLEAR: &[u8] = b"RNC3";
const UNKNOWN: &[u8] = b"RNU3";

fn starts_with_any(tail: &[u8], words: &[&[u8]]) -> bool {
    words.iter().any(|word| tail.starts_with(word))
}

fn starts_case(tail: &[u8], marker: &[u8]) -> bool {
    tail.get(..marker.len())
        .is_some_and(|word| word.eq_ignore_ascii_case(marker))
}

fn unreachable_credential(tail: &[u8]) -> bool {
    // Explicit formats that don't need a forbidden character.
    let explicit: &[&[u8]] = match tail[0] {
        b'A' => &[b"AKIA", b"AIza"],
        b'S' => &[b"SG."],
        b's' => &[b"sk-"],
        b'x' => &[b"xox"],
        b'y' => &[b"ya29."],
        b'h' => &[b"hvs."],
        b'g' => &[b"glpat-"],
        b'e' => &[b"eyJ"],
        b'-' => &[b"-----"],
        b'm' => &[b"mysql", b"mariadb"],
        _ => &[],
    };
    if starts_with_any(tail, explicit) {
        return false;
    }
    // Every v3 credential assignment/prose gate, SQL password, or curl
    // candidate not structurally excluded requires one of these ASCII
    // stems. "pass" includes passwd/password/passphrase and SQL aliases.
    let folded: &[&[u8]] = match tail[0].to_ascii_lowercase() {
        b'k' => &[b"key"],
        b'p' => &[b"pass"],
        b's' => &[b"secret"],
        b't' => &[b"token"],
        b'a' => &[b"auth", b"api"],
        b'c' => &[b"cookie", b"curl"],
        _ => &[],
    };
    !folded.iter().any(|marker| starts_case(tail, marker))
}

fn clear_ascii_prose(text: &[u8]) -> bool {
    if text.is_empty() {
        return false;
    }
    let mut line_start = true;
    let mut line_space = false;
    let mut colon = false;
    let mut run = 0;
    let mut letters = false;
    let mut digits = false;
    for (at, byte) in text.iter().copied().enumerate() {
        if !matches!(
            byte,
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b' ' | b'\t' | b'\r' | b'\n'
                | b'#' | b'*' | b'+' | b'.' | b',' | b';' | b'!' | b'?' | b'-'
                | b'\'' | b'"' | b':'
        ) {
            // No escapes, Unicode, URLs, shell/structured delimiters,
            // brackets, assignments, or Markdown fences in this class.
            return false;
        }
        if line_start && matches!(byte, b' ' | b'\t') {
            return false;
        }
        if byte == b'\r' && text.get(at + 1) != Some(&b'\n') {
            return false;
        }
        if byte == b':' {
            // Short prose heading / sentence label only. pgpass needs four
            // colons on one line. URL/schema and shell syntax are excluded.
            if colon || !line_space || !matches!(text.get(at + 1), Some(b' ' | b'\r' | b'\n')) {
                return false;
            }
            colon = true;
        }
        line_start = byte == b'\n';
        line_space = (line_space || byte == b' ') && !line_start;
        if line_start {
            colon = false;
        }
        if byte.is_ascii_alphanumeric() || byte == b'-' {
            run += 1;
            letters |= byte.is_ascii_alphabetic();
            digits |= byte.is_ascii_digit();
            if run >= 28 && letters && digits {
                return false;
            }
        } else {
            run = 0;
            letters = false;
            digits = false;
        }
        if !unreachable_credential(&text[at..]) {
            return false;
        }
    }
    true
}

pub fn run(input: impl Read, mut output: impl Write) -> Option<()> {
    let mut bytes = Vec::new();
    input
        .take((MAX_INPUT + REQUEST.len() + 1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    let text = bytes.strip_prefix(REQUEST)?;
    if text.len() > MAX_INPUT {
        return None;
    }
    if !clear_ascii_prose(text) {
        return output.write_all(UNKNOWN).ok();
    }
    output.write_all(CLEAR).ok()?;
    output.write_all(&Sha256::digest(text)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digest_bound_clear_and_unknown_fail_closed() {
        let text = b"Meeting notes: \"We meet tomorrow.\"\r\nAnother ordinary line.";
        let mut bytes = REQUEST.to_vec();
        bytes.extend_from_slice(text);
        let mut out = Vec::new();
        assert_eq!(run(bytes.as_slice(), &mut out), Some(()));
        assert_eq!(&out[..4], CLEAR);
        assert_eq!(&out[4..], &Sha256::digest(text)[..]);
        for input in [
            b"Heading text: \"normal\"\n  mapped: value".as_slice(),
            b"Heading text: \"\\\" escaped\"",
            b"Heading text: word: another word",
            b"Heading text: fakeSecret",
            b"Heading text: AbC0DEF01234GhI5jK6789lMNOPq",
            b"Heading text: not ascii \xc2\xa0",
            b"Heading text: curl -u fake:inapplicable",
            b"",
        ] {
            let mut bytes = REQUEST.to_vec();
            bytes.extend_from_slice(input);
            let mut out = Vec::new();
            assert_eq!(run(bytes.as_slice(), &mut out), Some(()));
            assert_eq!(out, UNKNOWN);
        }
    }
}
