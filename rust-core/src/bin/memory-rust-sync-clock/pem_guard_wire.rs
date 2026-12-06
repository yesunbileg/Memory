//! Bounded private-key residual gate. Never print input, spans, or labels.

use std::io::{Read, Write};

use memory_rust_catalog::detector::{
    MAX_INPUT_BYTES, has_unmasked_private_key, private_key_mask_ranges,
};

fn read_text(input: impl Read) -> Option<String> {
    let mut text = Vec::new();
    input
        .take((MAX_INPUT_BYTES + 1) as u64)
        .read_to_end(&mut text)
        .ok()?;
    if text.len() > MAX_INPUT_BYTES {
        return None;
    }
    String::from_utf8(text).ok()
}

pub fn run(input: impl Read, mut output: impl Write) -> Option<()> {
    let text = read_text(input)?;
    let result = has_unmasked_private_key(&text).ok()?;
    let output_bytes: &[u8] = if result {
        b"pem-guard-v1 sensitive\n"
    } else {
        b"pem-guard-v1 clear\n"
    };
    output.write_all(output_bytes).ok()
}

/// Return only the merged mask and source offsets; never echo untouched text.
pub fn render(input: impl Read, mut output: impl Write) -> Option<()> {
    let text = read_text(input)?;
    let spans = private_key_mask_ranges(&text).ok()?;
    let mut reply = Vec::from(b"KPM1");
    for range in spans {
        let value = &text[range.clone()];
        let count = value.chars().count();
        reply.extend_from_slice(&u32::try_from(range.start).ok()?.to_le_bytes());
        reply.extend_from_slice(&u32::try_from(range.end).ok()?.to_le_bytes());
        reply.extend_from_slice(&u32::try_from(count).ok()?.to_le_bytes());
        reply.extend(value.chars().map(|ch| match ch {
            '\r' => b'\r',
            '\n' => b'\n',
            _ => b'*',
        }));
    }
    output.write_all(&reply).ok()
}

#[cfg(test)]
mod tests {
    use super::{MAX_INPUT_BYTES, run};

    #[test]
    fn malformed_input_has_no_output_and_hits_do_not_echo_labels() {
        let head = "-----BEGIN TEST PRIVATE KEY-----";
        let tail = "-----END TEST PRIVATE KEY-----";
        for (input, expected) in [
            (
                format!("é{head}\r\nз\r\n{tail}").into_bytes(),
                Some(b"pem-guard-v1 sensitive\n".as_slice()),
            ),
            (
                format!("{head}\r\n*\r\n{tail}").into_bytes(),
                Some(b"pem-guard-v1 clear\n".as_slice()),
            ),
            (b"-----BEGIN PRIVATE KEY-----\xff".to_vec(), None),
            (vec![b'x'; MAX_INPUT_BYTES + 1], None),
        ] {
            let mut out = Vec::new();
            assert_eq!(run(input.as_slice(), &mut out), expected.map(|_| ()));
            assert_eq!(out, expected.unwrap_or_default());
        }
    }
}

#[cfg(test)]
mod mask_tests {
    use super::render;

    #[test]
    fn scalar_counts_and_newline_positions_are_exact_and_never_echo_payloads() {
        let raw = "-----BEGIN PRIVATE KEY-----\r\nκǿ🧪\n-----END PRIVATE KEY-----";
        let mut output = Vec::new();
        assert_eq!(render(raw.as_bytes(), &mut output), Some(()));
        assert_eq!(output, b"KPM1\x1b\0\0\0&\0\0\0\x06\0\0\0\r\n***\n");
        output.clear();
        assert_eq!(
            render(b"-----BEGIN PRIVATE KEY-----\xff".as_slice(), &mut output),
            None
        );
        assert!(output.is_empty());
    }
}
