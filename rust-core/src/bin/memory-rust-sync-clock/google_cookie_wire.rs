//! Scoped private residual detection. Replies never echo cookie data.

use std::io::{Read, Write};

use memory_rust_catalog::detector::{google_cookie_mask_ranges, has_unmasked_google_cookie};

const MAX_TAIL_BYTES: usize = 4 * 64 * 1024;

fn read_text(input: impl Read) -> Option<String> {
    let mut data = Vec::new();
    input
        .take((MAX_TAIL_BYTES + 1) as u64)
        .read_to_end(&mut data)
        .ok()?;
    if data.len() > MAX_TAIL_BYTES {
        return None;
    }
    String::from_utf8(data).ok()
}

pub fn run(input: impl Read, mut output: impl Write) -> Option<()> {
    let data = read_text(input)?;
    let hit = has_unmasked_google_cookie(&data).ok()?;
    let reply: &[u8] = if hit {
        b"cookie-guard-v1 sensitive\n"
    } else {
        b"cookie-guard-v1 clear\n"
    };
    output.write_all(reply).ok()
}

/// Source coordinates refer to UTF-8 bytes. Replace one scalar with one star,
/// not one byte with one star. Never return unrelated source text.
pub fn render(input: impl Read, mut output: impl Write) -> Option<()> {
    let data = read_text(input)?;
    output.write_all(&render_payload(&data)?).ok()
}

pub(super) fn render_payload(data: &str) -> Option<Vec<u8>> {
    let spans = google_cookie_mask_ranges(data).ok()?;
    let mut reply = Vec::from(b"CRM1");
    for span in spans {
        let count = data[span.clone()].chars().count();
        reply.extend_from_slice(&u32::try_from(span.start).ok()?.to_le_bytes());
        reply.extend_from_slice(&u32::try_from(span.end).ok()?.to_le_bytes());
        reply.extend_from_slice(&u32::try_from(count).ok()?.to_le_bytes());
        reply.resize(reply.len() + count, b'*');
    }
    Some(reply)
}

#[cfg(test)]
mod tests {
    use super::{MAX_TAIL_BYTES, render, run};

    #[test]
    fn rejects_unbounded_utf8_and_never_echoes_input() {
        for (input, expected) in [
            (
                "🧪SID=secret-cookie\u{001c}next".as_bytes(),
                Some(b"cookie-guard-v1 sensitive\n".as_slice()),
            ),
            (
                "🧪SID=<fixture>".as_bytes(),
                Some(b"cookie-guard-v1 clear\n".as_slice()),
            ),
            (
                "éSID=secret-cookie".as_bytes(),
                Some(b"cookie-guard-v1 clear\n".as_slice()),
            ),
            (b"SID=\xff", None),
            (&vec![b'x'; MAX_TAIL_BYTES + 1], None),
        ] {
            let mut out = Vec::new();
            assert_eq!(run(input, &mut out), expected.map(|_| ()));
            assert_eq!(out, expected.unwrap_or_default());
        }
    }
    #[test]
    fn replacement_count_is_unicode_scalar_count_not_byte_count() {
        let mut output = Vec::new();
        assert_eq!(
            render(" SID=éüщ\u{0085}tail".as_bytes(), &mut output),
            Some(())
        );
        assert_eq!(
            output,
            b"CRM1\x05\x00\x00\x00\x0b\x00\x00\x00\x03\x00\x00\x00***"
        );
        output.clear();
        assert_eq!(render(b"SID=\xff".as_slice(), &mut output), None);
        assert!(output.is_empty());
    }
}
