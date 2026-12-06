//! Private local residual detection. Protocol output contains no input bytes.

use std::io::{Read, Write};

use memory_rust_catalog::detector::{has_unmasked_provider_token, provider_token_ranges};

// Python sends at most 64 Ki UTF-8 scalars and a one-byte boundary fence.
const MAX_INPUT: usize = 4 * 64 * 1024 + 1;

fn read_text(input: impl Read) -> Option<String> {
    let mut text = Vec::new();
    input
        .take((MAX_INPUT + 1) as u64)
        .read_to_end(&mut text)
        .ok()?;
    if text.len() > MAX_INPUT {
        return None;
    }
    String::from_utf8(text).ok()
}

pub fn run(input: impl Read, mut output: impl Write) -> Option<()> {
    let text = read_text(input)?;
    let hit = has_unmasked_provider_token(&text).ok()?;
    let reply: &[u8] = if hit {
        b"provider-guard-v1 sensitive\n"
    } else {
        b"provider-guard-v1 clear\n"
    };
    output.write_all(reply).ok()
}

/// Emit only replacements and coordinates, never unchanged input bytes.
pub fn render(input: impl Read, mut output: impl Write) -> Option<()> {
    let text = read_text(input)?;
    output.write_all(&render_payload(&text)?).ok()
}

pub(super) fn render_payload(text: &str) -> Option<Vec<u8>> {
    let spans = provider_token_ranges(text).ok()?;
    let mut reply = Vec::from(b"PRM1");
    for span in spans {
        reply.extend_from_slice(&u32::try_from(span.start).ok()?.to_le_bytes());
        reply.extend_from_slice(&u32::try_from(span.end).ok()?.to_le_bytes());
        reply.resize(reply.len() + span.len(), b'*');
    }
    Some(reply)
}

#[cfg(test)]
mod tests {
    use super::{MAX_INPUT, render, run};

    #[test]
    fn guard_only_reports_a_fixed_verdict_and_refuses_bad_input() {
        for (input, expected) in [
            (
                "🧪ghp_AbCdEfGhIjKlMnOpQrStж".as_bytes(),
                Some(b"provider-guard-v1 sensitive\n".as_slice()),
            ),
            (
                "🧪_ghp_AbCdEfGhIjKlMnOpQrStж".as_bytes(),
                Some(b"provider-guard-v1 clear\n".as_slice()),
            ),
            (b"ghp_AbCdEfGhIjKlMnOpQrSt\xff", None),
            (&vec![b'x'; MAX_INPUT + 1], None),
        ] {
            let mut out = Vec::new();
            assert_eq!(run(input, &mut out), expected.map(|_| ()));
            assert_eq!(out, expected.unwrap_or_default());
        }
    }
    #[test]
    fn native_mask_emits_only_exact_ascii_replacements() {
        let text = "éghp_AbCdEfGhIjKlMnOpQrSt🧪";
        let mut out = Vec::new();
        assert_eq!(render(text.as_bytes(), &mut out), Some(()));
        assert_eq!(
            out,
            b"PRM1\x02\x00\x00\x00\x1a\x00\x00\x00************************"
        );
        let mut invalid = Vec::new();
        assert_eq!(render(b"prefix\xff".as_slice(), &mut invalid), None);
        assert!(invalid.is_empty());
    }
}
