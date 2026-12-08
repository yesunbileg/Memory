//! Batch qualified provider/cookie/query renderers without echoing source text.

use std::io::{Read, Write};

use memory_rust_catalog::detector::credential_query_mask_ranges;

use super::{google_cookie_wire, provider_guard_wire};

const HEADER: usize = 8;
const MAX_INPUT: usize = 4 * 64 * 1024 + HEADER;

pub fn run(input: impl Read, mut output: impl Write) -> Option<()> {
    let mut request = Vec::new();
    input
        .take((MAX_INPUT + 1) as u64)
        .read_to_end(&mut request)
        .ok()?;
    if request.len() > MAX_INPUT {
        return None;
    }
    let with_queries = match request.get(..4)? {
        b"PCQ1" => false,
        b"PCQ2" => true,
        _ => return None,
    };
    let from = u32::from_le_bytes(request.get(4..HEADER)?.try_into().ok()?) as usize;
    let tail = std::str::from_utf8(request.get(HEADER..)?).ok()?;
    let cookie = tail.get(from..)?;
    let provider_packet = provider_guard_wire::render_payload(tail)?;
    let cookie_packet = google_cookie_wire::render_payload(cookie)?;
    let mut reply = Vec::from(if with_queries { b"PCM2" } else { b"PCM1" });
    reply.extend_from_slice(&u32::try_from(provider_packet.len()).ok()?.to_le_bytes());
    if with_queries {
        reply.extend_from_slice(&u32::try_from(cookie_packet.len()).ok()?.to_le_bytes());
    }
    reply.extend(provider_packet);
    reply.extend(cookie_packet);
    if with_queries {
        reply.extend(query_payload(tail)?);
    }
    output.write_all(&reply).ok()
}

fn query_payload(text: &str) -> Option<Vec<u8>> {
    let spans = credential_query_mask_ranges(text).ok()?;
    let mut reply = Vec::from(b"QRM1");
    for span in spans {
        let count = text[span.clone()].chars().count();
        reply.extend_from_slice(&u32::try_from(span.start).ok()?.to_le_bytes());
        reply.extend_from_slice(&u32::try_from(span.end).ok()?.to_le_bytes());
        reply.extend_from_slice(&u32::try_from(count).ok()?.to_le_bytes());
        reply.resize(reply.len() + count, b'*');
    }
    Some(reply)
}

#[cfg(test)]
mod tests {
    use super::run;

    #[test]
    fn malformed_boundaries_and_utf8_emit_no_partial_reply() {
        for bad in [
            b"PCQ3\0\0\0\0SID=example".as_slice(),
            b"PCQ1\x01\0\0\0\xc3\xa9SID=example",
            b"PCQ1\xff\xff\xff\xffSID=example",
            b"PCQ1\0\0\0\0SID=example\xff",
        ] {
            let mut reply = Vec::new();
            assert_eq!(run(bad, &mut reply), None);
            assert!(reply.is_empty());
        }
    }
    #[test]
    fn query_extension_is_versioned_and_emits_scalar_replacements() {
        let tail = "?apı_Key=海🧪-fixture";
        for (request_magic, reply_magic, includes_query) in
            [(b"PCQ1", b"PCM1", false), (b"PCQ2", b"PCM2", true)]
        {
            let mut request = Vec::from(request_magic);
            request.extend([0; 4]);
            request.extend(tail.as_bytes());
            let mut output = Vec::new();
            assert_eq!(run(request.as_slice(), &mut output), Some(()));
            assert!(output.starts_with(reply_magic));
            assert_eq!(output.ends_with(b"**********"), includes_query);
            assert!(!output.windows("海🧪".len()).any(|w| w == "海🧪".as_bytes()));
        }
    }
}
