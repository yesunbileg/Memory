//! Prove absence of mixed ASCII entropy candidates using only byte classes.
//! This is not a clean-document verdict and never receives raw characters.

use std::io::{Read, Write};

const MAX_INPUT: usize = 2 * 1024 * 1024 + 4;
const MAX_RUNS: usize = 10_000;
const MIN_TOKEN: usize = 28;
const UNKNOWN: &[u8] = b"EPU1";

pub fn run(input: impl Read, mut output: impl Write) -> Option<()> {
    let mut message = Vec::new();
    input
        .take((MAX_INPUT + 1) as u64)
        .read_to_end(&mut message)
        .ok()?;
    if message.len() > MAX_INPUT {
        return None;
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
            b"EPR2LLDD".as_slice(),
            &vec![b'L'; MAX_INPUT + 1],
        ] {
            reply.clear();
            assert_eq!(run(bad, &mut reply), None);
            assert!(reply.is_empty());
        }
    }
}
