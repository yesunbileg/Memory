//! Exact whole-field masking for narrow flat JSON credential exports.

use std::io::{Read, Write};
use std::ops::Range;

const MAX_INPUT: usize = 2 * 1024 * 1024;
const MAX_FIELDS: usize = 12_288;
const PER_OBJECT: usize = 64;
const FENCE: &str = "\x60\x60\x60";
const KEYS: [&str; 6] = [
    "password",
    "api_key",
    "access_token",
    "auth_token",
    "client_secret",
    "secret",
];

struct Parser<'a> {
    text: &'a str,
    at: usize,
    end: usize,
    spans: Vec<Range<usize>>,
}

fn framed(text: &str) -> Option<(usize, usize)> {
    let Some((head, _)) = text.split_once('\n') else {
        return Some((0, text.len()));
    };
    if head.strip_suffix('\r').unwrap_or(head).strip_prefix(FENCE) != Some("json") {
        return Some((0, text.len()));
    }
    let start = head.len() + 1;
    let closer = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .unwrap_or(text);
    let end = closer.strip_suffix(FENCE)?.len();
    (end > start && text.as_bytes().get(end - 1) == Some(&b'\n')).then_some((start, end))
}

impl Parser<'_> {
    fn skip(&mut self) {
        while self.at < self.end
            && matches!(self.text.as_bytes()[self.at], b' ' | b'\t' | b'\r' | b'\n')
        {
            self.at += 1;
        }
    }

    fn horiz(&mut self) {
        while self.at < self.end && matches!(self.text.as_bytes()[self.at], b' ' | b'\t') {
            self.at += 1;
        }
    }

    fn take(&mut self, byte: u8) -> bool {
        if self.at < self.end && self.text.as_bytes()[self.at] == byte {
            self.at += 1;
            return true;
        }
        false
    }

    fn quoted(&mut self) -> Option<Range<usize>> {
        if !self.take(b'"') {
            return None;
        }
        let start = self.at;
        let end = start + self.text.get(start..self.end)?.find('"')?;
        self.at = end + 1;
        Some(start..end)
    }

    fn object(&mut self) -> Option<()> {
        let open = self.at;
        if !self.take(b'{') {
            return None;
        }
        for _ in 0..PER_OBJECT {
            self.skip();
            let before = self.text.get(open..self.at)?;
            if let Some(line_break) = before.rfind(['\r', '\n']) {
                if !before[line_break + 1..]
                    .bytes()
                    .all(|ch| matches!(ch, b' ' | b'\t'))
                {
                    return None;
                }
            }
            let key = self.quoted()?;
            if !KEYS
                .iter()
                .any(|name| self.text[key.clone()].eq_ignore_ascii_case(name))
            {
                return None;
            }
            self.horiz();
            if !self.take(b':') {
                return None;
            }
            self.horiz();
            let range = self.quoted()?;
            let value = &self.text[range.clone()];
            if value.len() < 9
                || !value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'*'))
                || value
                    .get(..4)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("your"))
                || self.spans.len() >= MAX_FIELDS
            {
                return None;
            }
            self.spans.push(range);
            self.skip();
            if self.take(b'}') {
                return Some(());
            }
            if !self.take(b',') {
                return None;
            }
        }
        None
    }
}

pub(super) fn ranges(text: &str) -> Option<Vec<Range<usize>>> {
    let (at, end) = framed(text)?;
    let mut parser = Parser {
        text,
        at,
        end,
        spans: Vec::new(),
    };
    parser.skip();
    if parser.take(b'[') {
        loop {
            parser.skip();
            parser.object()?;
            parser.skip();
            if parser.take(b']') {
                break;
            }
            if !parser.take(b',') {
                return None;
            }
        }
    } else {
        parser.object()?;
    }
    parser.skip();
    (parser.at == parser.end).then_some(parser.spans)
}

pub fn run(input: impl Read, mut output: impl Write) -> Option<()> {
    let mut raw = Vec::new();
    input
        .take((MAX_INPUT + 1) as u64)
        .read_to_end(&mut raw)
        .ok()?;
    if raw.len() > MAX_INPUT || !raw.is_ascii() {
        return None;
    }
    let spans = ranges(std::str::from_utf8(&raw).ok()?)?;
    let mut reply = Vec::from(b"JVM1");
    for range in spans {
        reply.extend_from_slice(&u32::try_from(range.start).ok()?.to_le_bytes());
        reply.extend_from_slice(&u32::try_from(range.end).ok()?.to_le_bytes());
        reply.resize(reply.len() + range.len(), b'*');
    }
    output.write_all(&reply).ok()
}

#[cfg(test)]
mod tests {
    use super::run;

    #[test]
    fn replies_only_after_complete_structural_validation() {
        let mut out = Vec::new();
        assert_eq!(
            run(br#"{"api_key":"synthetic-token"}"#.as_slice(), &mut out),
            Some(())
        );
        assert_eq!(out, b"JVM1\x0c\0\0\0\x1b\0\0\0***************");
        for bad in [
            br#"{"api_key":"synthetic-token","extra":"benign-note"}"#.as_slice(),
            br#"{"secret":"your_fixture_here"}"#,
            b"{\n\"api_key\":\"synthetic-and-value\", \"secret\":\"another-secret\"\n}",
            b"{\"api_key\":\"value\\u00e9\"}",
            b"{\"api_key\":\"\xff\"}",
        ] {
            out.clear();
            assert_eq!(run(bad, &mut out), None);
            assert!(out.is_empty());
        }
    }
}
