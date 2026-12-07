//! EPR1: projected lexical negative proof; EPR2: local policy-3 entropy ranges.
//! Neither is a whole-document verdict. The positive route emits only offsets
//! and a digest, and refuses malformed, excessive or numerically uncertain input.

use std::io::{Read, Write};

use memory_rust_catalog::detector::scan_entropy;
use sha2::{Digest, Sha256};

const MAX_INPUT: usize = 2 * 1024 * 1024 + 4;
const MAX_RUNS: usize = 10_000;
const MIN_TOKEN: usize = 28;
const UNKNOWN: &[u8] = b"EPU1";
const EXACT_LIMIT: usize = 256 * 1024;
const EXACT_UNKNOWN: &[u8] = b"EPU2";

fn exact_ranges(raw: &[u8], mut output: impl Write) -> Option<()> {
    if raw.len() > EXACT_LIMIT {
        return None;
    }
    let text = std::str::from_utf8(raw).ok()?;
    let Ok(report) = scan_entropy(text) else {
        return output.write_all(EXACT_UNKNOWN).ok();
    };
    let Some(ranges) = report.exact_entropy_ranges() else {
        return output.write_all(EXACT_UNKNOWN).ok();
    };
    if ranges.len() > MAX_RUNS {
        return output.write_all(EXACT_UNKNOWN).ok();
    }
    let mut records = Vec::with_capacity(ranges.len() * 8);
    for span in ranges {
        records.extend_from_slice(&u32::try_from(span.start).ok()?.to_le_bytes());
        records.extend_from_slice(&u32::try_from(span.end).ok()?.to_le_bytes());
    }
    let mut digest = Sha256::new();
    digest.update(raw);
    digest.update(&records);
    output.write_all(b"EPC2").ok()?;
    output.write_all(&digest.finalize()).ok()?;
    output.write_all(&records).ok()
}

pub fn run(input: impl Read, mut output: impl Write) -> Option<()> {
    let mut message = Vec::new();
    input
        .take((MAX_INPUT + 1) as u64)
        .read_to_end(&mut message)
        .ok()?;
    if message.len() > MAX_INPUT {
        return None;
    }
    if let Some(raw) = message.strip_prefix(b"EPR2") {
        return exact_ranges(raw, output);
    }
    let shape = message.strip_prefix(b"EPR1")?;
    let mut reply = Vec::from(b"EPC1");
    let mut count = 0;
    let mut start = 0;
    let mut letter = false;
    let mut digit = false;
    for (at, ch) in shape.iter().copied().chain([b'S']).enumerate() {
        match ch {
            b'L' => letter = true,
            b'D' => digit = true,
            b'T' => {}
            b'S' => {
                if at - start >= MIN_TOKEN {
                    if (letter && digit) || count >= MAX_RUNS {
                        return output.write_all(UNKNOWN).ok();
                    }
                    reply.extend_from_slice(&u32::try_from(start).ok()?.to_le_bytes());
                    reply.extend_from_slice(&u32::try_from(at).ok()?.to_le_bytes());
                    count += 1;
                }
                start = at + 1;
                letter = false;
                digit = false;
            }
            _ => return None,
        }
    }
    output.write_all(&reply).ok()
}

#[cfg(test)]
mod tests {
    use super::{MAX_INPUT, run};

    #[test]
    fn exact_wire_returns_bound_positive_ranges_and_refuses_uncertainty() {
        use sha2::{Digest, Sha256};
        let token = "0123456789GHIJKL".repeat(2);
        let source = format!("Ө{token}界");
        let mut request = b"EPR2".to_vec();
        request.extend(source.as_bytes());
        let mut reply = Vec::new();
        assert_eq!(run(request.as_slice(), &mut reply), Some(()));
        assert_eq!(&reply[..4], b"EPC2");
        let mut expected = Vec::new();
        expected.extend_from_slice(&2_u32.to_le_bytes());
        expected.extend_from_slice(&34_u32.to_le_bytes());
        assert_eq!(&reply[36..], expected);
        let mut digest = Sha256::new();
        digest.update(source.as_bytes());
        digest.update(&expected);
        assert_eq!(&reply[4..36], &digest.finalize()[..]);

        for raw in [b"\xff".as_slice(), &vec![b' '; super::EXACT_LIMIT + 1]] {
            let mut request = b"EPR2".to_vec();
            request.extend(raw);
            reply.clear();
            assert_eq!(run(request.as_slice(), &mut reply), None);
            assert!(reply.is_empty());
        }
        let mut request = b"EPR2".to_vec();
        request.extend("0123456789GHIJKL".repeat(3).as_bytes());
        reply.clear();
        assert_eq!(run(request.as_slice(), &mut reply), Some(()));
        assert_eq!(reply, b"EPU2");
    }

    #[test]
    fn reports_every_long_run_and_refuses_mixed_or_bad_inputs() {
        let mut witness = b"EPR1S".to_vec();
        witness.extend([b'L'; 28]);
        witness.extend(b"SDS");
        witness.extend([b'D'; 31]);
        let mut reply = Vec::new();
        assert_eq!(run(witness.as_slice(), &mut reply), Some(()));
        assert_eq!(reply, b"EPC1\x01\0\0\0\x1d\0\0\0\x20\0\0\0\x3f\0\0\0");
        witness[5] = b'D';
        reply.clear();
        assert_eq!(run(witness.as_slice(), &mut reply), Some(()));
        assert_eq!(reply, b"EPU1");
        for bad in [
            b"EPR1LX".as_slice(),
            b"EPR3LLDD".as_slice(),
            &vec![b'L'; MAX_INPUT + 1],
        ] {
            reply.clear();
            assert_eq!(run(bad, &mut reply), None);
            assert!(reply.is_empty());
        }
    }
}
