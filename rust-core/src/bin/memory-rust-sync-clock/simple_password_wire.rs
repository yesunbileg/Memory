//! Bounded exact positive witnesses for standalone simple assignments.

use std::io::{Read, Write};

use memory_rust_catalog::detector::{
    bounded_assignment_mask_ranges, has_unmasked_bounded_assignment, has_unmasked_simple_password,
};

const MAX_INPUT: usize = 4 * 64 * 1024;

fn read_text(input: impl Read) -> Option<String> {
    let mut data = Vec::new();
    input
        .take((MAX_INPUT + 1) as u64)
        .read_to_end(&mut data)
        .ok()?;
    if data.len() > MAX_INPUT {
        return None;
    }
    String::from_utf8(data).ok()
}

pub fn run(input: impl Read, mut output: impl Write) -> Option<()> {
    let data = read_text(input)?;
    let hit = has_unmasked_simple_password(&data).ok()?;
    let reply: &[u8] = if hit {
        b"simple-password-v1 sensitive\n"
    } else {
        b"simple-password-v1 clear\n"
    };
    output.write_all(reply).ok()
}

pub fn run_bounded(input: impl Read, mut output: impl Write) -> Option<()> {
    let data = read_text(input)?;
    let hit = has_unmasked_bounded_assignment(&data).ok()?;
    let reply: &[u8] = if hit {
        b"bounded-assignment-v1 sensitive\n"
    } else {
        b"bounded-assignment-v1 clear\n"
    };
    output.write_all(reply).ok()
}

pub fn render(input: impl Read, mut output: impl Write) -> Option<()> {
    let text = read_text(input)?;
    output.write_all(&render_payload(&text)?).ok()
}

pub(super) fn render_payload(text: &str) -> Option<Vec<u8>> {
    let spans = bounded_assignment_mask_ranges(text).ok()?;
    let mut reply = Vec::from(b"ARM1");
    for span in spans {
        reply.extend_from_slice(&u32::try_from(span.start).ok()?.to_le_bytes());
        reply.extend_from_slice(&u32::try_from(span.end).ok()?.to_le_bytes());
        let value = text.get(span)?;
        let count = if value.is_ascii() {
            value.len()
        } else {
            value.chars().count()
        };
        reply.extend_from_slice(&u32::try_from(count).ok()?.to_le_bytes());
        reply.resize(reply.len() + count, b'*');
    }
    Some(reply)
}

#[cfg(test)]
mod tests {
    use super::{MAX_INPUT, render, run, run_bounded};

    #[test]
    fn database_flag_wire_uses_byte_offsets_and_character_width() {
        let mut out = Vec::new();
        let data = "mysql  -pжишээ…token\r\nmysql  -p********\nMYSQL  -pinert".as_bytes();
        assert_eq!(render(data, &mut out), Some(()));
        // Value is eleven Unicode scalars spanning eighteen UTF-8 bytes.
        assert_eq!(out, b"ARM1\x09\0\0\0\x1b\0\0\0\x0b\0\0\0***********");
    }

    #[test]
    fn results_are_fixed_and_unsupported_cases_never_report_a_hit() {
        for (input, expected) in [
            (
                b"password='synthetic-example'".as_slice(),
                Some(b"simple-password-v1 sensitive\n".as_slice()),
            ),
            (
                b"password=token \t\n",
                Some(b"simple-password-v1 clear\n".as_slice()),
            ),
            (
                b"password='test'\r\n",
                Some(b"simple-password-v1 clear\n".as_slice()),
            ),
            (
                b"password=\"******\"\n",
                Some(b"simple-password-v1 clear\n".as_slice()),
            ),
            (b"password=\xff", None),
            (&vec![b'a'; MAX_INPUT + 1], None),
        ] {
            let mut output = Vec::new();
            assert_eq!(run(input, &mut output), expected.map(|_| ()));
            assert_eq!(output, expected.unwrap_or_default());
        }
    }
    #[test]
    fn bounded_mode_checks_both_families_and_ignores_masked_or_truncated_headers() {
        for (text, expected) in [
            (
                b"Proxy-Authorization: Bearer synthetic-token...".as_slice(),
                Some(b"bounded-assignment-v1 sensitive\n".as_slice()),
            ),
            (
                b"password='separate-password'\r\n",
                Some(b"bounded-assignment-v1 sensitive\n".as_slice()),
            ),
            (
                b"Authorization: Bearer **********...",
                Some(b"bounded-assignment-v1 clear\n".as_slice()),
            ),
            (
                b"Authorization: Bearer test",
                Some(b"bounded-assignment-v1 clear\n".as_slice()),
            ),
            (b"Authorization: Bearer \xff", None),
        ] {
            let mut out = Vec::new();
            assert_eq!(run_bounded(text, &mut out), expected.map(|_| ()));
            assert_eq!(out, expected.unwrap_or_default());
        }
    }
}
