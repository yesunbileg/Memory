//! Exact bounded provider-token and URL-userinfo masking in one child.

use std::io::{Read, Write};

use memory_rust_catalog::detector::url_password_mask_ranges;

use super::provider_guard_wire;

const MAX_INPUT: usize = 4 * 64 * 1024 + 4;

pub fn run(input: impl Read, mut output: impl Write) -> Option<()> {
    let mut request = Vec::new();
    input
        .take((MAX_INPUT + 1) as u64)
        .read_to_end(&mut request)
        .ok()?;
    if request.len() > MAX_INPUT {
        return None;
    }
    let tail = std::str::from_utf8(request.strip_prefix(b"PVQ1")?).ok()?;
    let provider = provider_guard_wire::render_payload(tail)?;
    let uri_ranges = url_password_mask_ranges(tail).ok()?;
    let mut reply = Vec::from(b"PVM1");
    reply.extend_from_slice(&u32::try_from(provider.len()).ok()?.to_le_bytes());
    reply.extend(provider);
    reply.extend_from_slice(b"URM1");
    for span in uri_ranges {
        let count = tail[span.clone()].chars().count();
        reply.extend_from_slice(&u32::try_from(span.start).ok()?.to_le_bytes());
        reply.extend_from_slice(&u32::try_from(span.end).ok()?.to_le_bytes());
        reply.extend_from_slice(&u32::try_from(count).ok()?.to_le_bytes());
        reply.resize(reply.len() + count, b'*');
    }
    output.write_all(&reply).ok()
}

#[cfg(test)]
mod tests {
    use super::run;

    #[test]
    fn provider_url_reply_is_atomic_with_exact_scalar_counts() {
        let mut output = Vec::new();
        let data = "PVQ1https://user:海🧪example@host ghp_AbCdEfGhIjKlMnOpQrSt";
        assert_eq!(run(data.as_bytes(), &mut output), Some(()));
        assert!(output.starts_with(b"PVM1"));
        assert!(output.ends_with(b"*********"));
        assert!(!output.windows(3).any(|window| window == b"ghp"));
        for bad in [
            b"PVQ2https://user:secret@host".as_slice(),
            b"PVQ1https://user:\xff@host",
            b"PV",
        ] {
            output.clear();
            assert_eq!(run(bad, &mut output), None);
            assert!(output.is_empty());
        }
    }
}
