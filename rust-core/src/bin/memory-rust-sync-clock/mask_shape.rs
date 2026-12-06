//! Render the shape of a merged mask. The packet has no text or credentials.

use std::io::{Read, Write};

const OUTPUT_LIMIT: usize = 2 * 1024 * 1024;
const BREAK_LIMIT: usize = 16_384;
const HEADER: usize = 8;
const RECORD: usize = 5;
const INPUT_LIMIT: usize = HEADER + BREAK_LIMIT * RECORD;

pub fn run(input: impl Read, mut output: impl Write) -> Option<()> {
    let mut request = Vec::new();
    input
        .take((INPUT_LIMIT + 1) as u64)
        .read_to_end(&mut request)
        .ok()?;
    if !request.starts_with(b"MSK1") || request.len() > INPUT_LIMIT {
        return None;
    }
    let count = u32::from_le_bytes(request.get(4..HEADER)?.try_into().ok()?) as usize;
    let records = request.get(HEADER..)?.chunks_exact(RECORD);
    if count > OUTPUT_LIMIT || !records.remainder().is_empty() {
        return None;
    }
    let mut masked = vec![b'*'; count];
    let mut last = None;
    for item in records {
        let offset = u32::from_le_bytes(item[..4].try_into().ok()?) as usize;
        if last.is_some_and(|prior| offset <= prior) || !matches!(item[4], b'\r' | b'\n') {
            return None;
        }
        *masked.get_mut(offset)? = item[4];
        last = Some(offset);
    }
    // Validate every byte of the packet before writing any output.
    output.write_all(&masked).ok()
}

#[cfg(test)]
mod tests {
    use super::run;

    #[test]
    fn mask_shape_preserves_crlf_and_rejects_bad_packets() {
        let good = b"MSK1\x05\x00\x00\x00\x01\x00\x00\x00\r\x02\x00\x00\x00\n";
        let mut out = Vec::new();
        assert_eq!(run(good.as_slice(), &mut out), Some(()));
        assert_eq!(out, b"*\r\n**");

        for invalid in [
            &good[..7],
            &good[..good.len() - 1],
            b"MSK2\x05\x00\x00\x00",
            b"MSK1\xff\xff\xff\xff",
            b"MSK1\x00\x00\x00\x00\x00\x00\x00\x00\r",
            b"MSK1\x05\x00\x00\x00\x01\x00\x00\x00x",
            b"MSK1\x05\x00\x00\x00\x01\x00\x00\x00\r\x01\x00\x00\x00\n",
        ] {
            let mut rejected = Vec::new();
            assert_eq!(run(invalid, &mut rejected), None);
            assert!(rejected.is_empty());
        }
    }
}

const SHAPE_LIMIT: usize = 2048;
const SHAPE_HEADER: usize = 8;
const BATCH_INPUT_LIMIT: usize = HEADER + SHAPE_LIMIT * SHAPE_HEADER + BREAK_LIMIT * RECORD;

fn next_count(input: &mut &[u8]) -> Option<usize> {
    let value = u32::from_le_bytes(input.get(..4)?.try_into().ok()?) as usize;
    *input = input.get(4..)?;
    Some(value)
}

pub fn run_batch(input: impl Read, mut output: impl Write) -> Option<()> {
    let mut request = Vec::new();
    input
        .take((BATCH_INPUT_LIMIT + 1) as u64)
        .read_to_end(&mut request)
        .ok()?;
    if request.len() > BATCH_INPUT_LIMIT {
        return None;
    }
    let mut rest = request.strip_prefix(b"BMS1")?;
    let shapes = next_count(&mut rest)?;
    if !(2..=SHAPE_LIMIT).contains(&shapes) {
        return None;
    }
    let mut result = Vec::new();
    let mut total_breaks: usize = 0;
    for _ in 0..shapes {
        let length = next_count(&mut rest)?;
        let breaks = next_count(&mut rest)?;
        let start = result.len();
        let end = start.checked_add(length)?;
        total_breaks = total_breaks.checked_add(breaks)?;
        if length == 0 || end > OUTPUT_LIMIT || breaks == 0 || total_breaks > BREAK_LIMIT {
            return None;
        }
        result.resize(end, b'*');
        let mut last = None;
        for _ in 0..breaks {
            let offset = next_count(&mut rest)?;
            let (&ch, tail) = rest.split_first()?;
            rest = tail;
            if offset >= length
                || !matches!(ch, b'\r' | b'\n')
                || last.is_some_and(|prior| offset <= prior)
            {
                return None;
            }
            result[start + offset] = ch;
            last = Some(offset);
        }
    }
    if !rest.is_empty() {
        return None;
    }
    output.write_all(&result).ok()
}

#[cfg(test)]
mod batch_tests {
    use super::run_batch;

    #[test]
    fn batch_checks_each_shape_before_emitting() {
        let good = b"BMS1\x02\0\0\0\x05\0\0\0\x02\0\0\0\x01\0\0\0\r\x02\0\0\0\n\x04\0\0\0\x01\0\0\0\x03\0\0\0\n";
        let mut output = Vec::new();
        assert_eq!(run_batch(good.as_slice(), &mut output), Some(()));
        assert_eq!(output, b"*\r\n*****\n");
        let mut bad = good.to_vec();
        *bad.last_mut().unwrap() = b'x';
        let mut trailer = good.to_vec();
        trailer.push(b'\r');
        for data in [
            bad.as_slice(),
            trailer.as_slice(),
            &good[..good.len() - 1],
            b"BMS1\xff\xff\xff\xff".as_slice(),
            b"BMS1\x02\0\0\0\xff\xff\xff\xff\x01\0\0\0\0\0\0\0\n",
        ] {
            let mut rejected = Vec::new();
            assert_eq!(run_batch(data, &mut rejected), None);
            assert!(rejected.is_empty());
        }
    }
}
