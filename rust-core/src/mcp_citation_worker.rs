//! Bounded, stateless citation batches on the trusted local SDK's private pipes.

use serde_json::Value;
use std::io::{self, Read, Write};

pub(super) const HELLO: &[u8] = b"memory-rust-citation-worker-v1\n";
#[cfg(target_os = "linux")]
pub(super) const ARCHIVE_HELLO: &[u8] = b"memory-rust-local-read-worker-v1\n";
const MAX_PACKET: usize = 192 * 1024;
const HEADER: usize = size_of::<u64>();

fn exact_packet(input: &mut impl Read, payload: &mut Vec<u8>) -> io::Result<Option<u64>> {
    let mut length = [0; 4];
    if input.read(&mut length[..1])? == 0 {
        return Ok(None);
    }
    input.read_exact(&mut length[1..])?;
    let size = u32::from_be_bytes(length) as usize;
    if !(HEADER + 1..=HEADER + MAX_PACKET).contains(&size) {
        return Err(io::Error::other("invalid citation batch length"));
    }
    let mut serial = [0; HEADER];
    input.read_exact(&mut serial)?;
    payload.resize(size - HEADER, 0);
    input.read_exact(payload)?;
    Ok(Some(u64::from_be_bytes(serial)))
}

pub(super) fn run(
    mut input: impl Read,
    mut output: impl Write,
    greeting: &[u8],
    project: impl Fn(Value) -> Option<Value>,
) -> io::Result<()> {
    output.write_all(greeting)?;
    output.flush()?;
    let mut packet = Vec::new();
    let mut previous = 0_u64;
    while let Some(serial) = exact_packet(&mut input, &mut packet)? {
        if previous.checked_add(1) != Some(serial) {
            return Err(io::Error::other("invalid citation batch sequence"));
        }
        previous = serial;
        let validated = serde_json::from_slice::<Value>(&packet)
            .ok()
            .and_then(&project);
        let encoded = match validated.and_then(|value| serde_json::to_vec(&value).ok()) {
            Some(bytes) if bytes.len() <= MAX_PACKET => bytes,
            _ => b"null".to_vec(),
        };
        let size = u32::try_from(encoded.len() + HEADER)
            .map_err(|_| io::Error::other("oversized citation result"))?;
        output.write_all(&size.to_be_bytes())?;
        output.write_all(&serial.to_be_bytes())?;
        output.write_all(&encoded)?;
        output.flush()?;
        // Hold no application result or per-call evidence across frames.
        packet.fill(0);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn frame(serial: u64, bytes: &[u8]) -> Vec<u8> {
        let mut frame = ((bytes.len() + HEADER) as u32).to_be_bytes().to_vec();
        frame.extend(serial.to_be_bytes());
        frame.extend(bytes);
        frame
    }

    #[test]
    fn correlates_independent_batches_and_defers_bad_json_without_poisoning_next() {
        let packet = [
            frame(1, br#"{"fixture":1}"#),
            frame(2, b"{"),
            frame(3, br#"{"fixture":3}"#),
        ]
        .concat();
        let mut replies = vec![];
        run(packet.as_slice(), &mut replies, HELLO, |value| {
            Some(json!([value]))
        })
        .unwrap();
        assert!(replies.starts_with(HELLO));
        let mut responses = &replies[HELLO.len()..];
        let mut body = vec![];
        for (serial, expected) in [
            (1, json!([{"fixture":1}])),
            (2, Value::Null),
            (3, json!([{"fixture":3}])),
        ] {
            assert_eq!(
                exact_packet(&mut responses, &mut body).unwrap(),
                Some(serial)
            );
            assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), expected);
        }
        assert!(responses.is_empty());
        assert!(run(frame(2, b"null").as_slice(), vec![], HELLO, Some).is_err());
        assert!(run(frame(1, b"").as_slice(), vec![], HELLO, Some).is_err());
    }
}
