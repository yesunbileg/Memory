//! Bounded Python policy-3 entropy preflight. No result approves publication.

use std::ops::Range;

use super::{MAX_CANDIDATES, MAX_INPUT_BYTES, MAX_PEM_ENDS, ScanError, consume, token_char};

const LONG_TOKEN: usize = 28;
const THRESHOLD: f64 = 4.0;
// Avoid an accidental policy split at the CPython/libm rounding edge. At
// most 64 floating terms below 2^21 * 21 are accumulated and normalized.
const ROUNDING_GUARD: f64 = 1e-10;

#[derive(Debug)]
pub struct EntropyPreview {
    findings: Vec<Range<usize>>,
    indeterminate: Vec<Range<usize>>,
}

impl EntropyPreview {
    /// Advisory finding UTF-8 byte ranges, never matched content.
    pub fn findings(&self) -> &[Range<usize>] {
        &self.findings
    }

    /// Borderline numeric decisions that must use the production Python oracle.
    pub fn indeterminate(&self) -> &[Range<usize>] {
        &self.indeterminate
    }

    /// Exact ranges for the entropy family only, when every numeric decision
    /// is outside the uncertainty interval (or mathematically exact).
    /// This does not certify any other detector or publication decision.
    pub fn exact_entropy_ranges(&self) -> Option<&[Range<usize>]> {
        self.indeterminate.is_empty().then_some(&self.findings)
    }

    pub fn requires_python_verification(&self) -> bool {
        true
    }
}

fn public_marker_end(bytes: &[u8], mut cursor: usize) -> Option<usize> {
    const SUFFIX: &[u8] = b"PUBLIC KEY-----";
    loop {
        if bytes[cursor..].starts_with(SUFFIX) {
            return Some(cursor + SUFFIX.len());
        }
        let end = consume(bytes, cursor, |b| {
            b.is_ascii_uppercase() || b.is_ascii_digit()
        });
        if end == cursor || bytes.get(end) != Some(&b' ') {
            return None;
        }
        cursor = end + 1;
    }
}

fn public_blocks(text: &str) -> Result<Vec<Range<usize>>, ScanError> {
    const BEGIN: &str = "-----BEGIN ";
    const END: &str = "-----END ";
    let mut ends = text
        .match_indices(END)
        .filter_map(|(start, _)| {
            public_marker_end(text.as_bytes(), start + END.len()).map(|end| (start, end))
        })
        .peekable();
    let mut blocks = Vec::new();
    let mut skip_to = 0;
    for (start, _) in text.match_indices(BEGIN) {
        if start < skip_to {
            continue;
        }
        let Some(begin_end) = public_marker_end(text.as_bytes(), start + BEGIN.len()) else {
            continue;
        };
        while ends.peek().is_some_and(|&(start, _)| start < begin_end) {
            ends.next();
        }
        let Some((_, end)) = ends.next() else {
            break;
        };
        if blocks.len() == MAX_PEM_ENDS {
            return Err(ScanError::TooManyCandidates);
        }
        // Python's public regex accepts different begin/end labels and consumes
        // all enclosed text, so an inner begin is never a second block.
        blocks.push(start..end);
        skip_to = end;
    }
    Ok(blocks)
}

fn item_break(b: u8) -> bool {
    b" \t\r\n\"'`<>|(){}[]".contains(&b)
}

#[derive(PartialEq, Eq)]
enum Decision {
    Absent,
    Present,
    Borderline,
}

fn frequency_index(b: u8) -> usize {
    usize::from(match b {
        b'A'..=b'Z' => b - b'A',
        b'a'..=b'z' => b - b'a' + 26,
        b'0'..=b'9' => b - b'0' + 52,
        b'_' => 62,
        b'-' => 63,
        _ => unreachable!("token byte must be in the v3 alphabet"),
    })
}

fn decide(token: &[u8]) -> Decision {
    let mut counts = [0_usize; 64];
    // Python Counter stores keys in first-occurrence order.
    let mut order = [0_usize; 64];
    let mut keys = 0;
    let mut is_hex = true;
    let mut has_digit = false;
    let mut has_letter = false;
    for &b in token {
        let at = frequency_index(b);
        if counts[at] == 0 {
            order[keys] = at;
            keys += 1;
        }
        counts[at] += 1;
        is_hex &= b.is_ascii_hexdigit() || b == b'-';
        has_digit |= b.is_ascii_digit();
        has_letter |= b.is_ascii_alphabetic();
    }
    if is_hex || !has_digit || !has_letter {
        return Decision::Absent;
    }

    let len = token.len();
    let frequencies = || order[..keys].iter().map(|&at| counts[at]);
    if len.is_power_of_two() && frequencies().all(usize::is_power_of_two) {
        // All Python operations are exact with these bounded powers of two,
        // including an exact equality at the threshold.
        let weighted = frequencies().map(|n| n * n.ilog2() as usize).sum::<usize>();
        return if len * len.ilog2() as usize >= weighted + 4 * len {
            Decision::Present
        } else {
            Decision::Absent
        };
    }

    let mut sum: f64 = 0.0;
    let mut correction: f64 = 0.0;
    for count in frequencies() {
        let count = count as f64;
        let term = count * count.log2();
        let next = sum + term;
        correction += if sum.abs() >= term.abs() {
            (sum - next) + term
        } else {
            (term - next) + sum
        };
        sum = next;
    }
    let size = len as f64;
    let entropy = size.log2() - (sum + correction) / size;
    if entropy > THRESHOLD + ROUNDING_GUARD {
        Decision::Present
    } else if entropy < THRESHOLD - ROUNDING_GUARD {
        Decision::Absent
    } else {
        Decision::Borderline
    }
}

/// Classify the policy-3 entropy signal within the advisory size budget.
/// Other detection families and all final verification still require Python.
pub fn scan_entropy(input: &str) -> Result<EntropyPreview, ScanError> {
    if input.len() > MAX_INPUT_BYTES {
        return Err(ScanError::InputTooLarge);
    }
    let blocks = public_blocks(input)?;
    let mut blocks = blocks.iter().peekable();
    let mut output = EntropyPreview {
        findings: Vec::new(),
        indeterminate: Vec::new(),
    };
    let mut offset = 0;
    for item in input.as_bytes().split(|&b| item_break(b)) {
        let base = offset;
        offset += item.len() + 1;
        // A slash suppresses every token in its item, not just the token
        // immediately adjacent to it. Python's item boundaries are ASCII.
        if item.len() < LONG_TOKEN || item.iter().any(|&b| matches!(b, b'/' | b'\\')) {
            continue;
        }
        let mut cursor = 0;
        while let Some(start) = item[cursor..].iter().position(|&b| token_char(b)) {
            let start = cursor + start;
            cursor = consume(item, start, token_char);
            if cursor - start < LONG_TOKEN {
                continue;
            }
            let bounds = base + start..base + cursor;
            while blocks.peek().is_some_and(|block| block.end <= bounds.start) {
                blocks.next();
            }
            if blocks
                .peek()
                .is_some_and(|block| block.start < bounds.start)
            {
                continue;
            }
            let decision = decide(&item[start..cursor]);
            if decision != Decision::Absent
                && output.findings.len() + output.indeterminate.len() == MAX_CANDIDATES
            {
                return Err(ScanError::TooManyCandidates);
            }
            match decision {
                Decision::Present => output.findings.push(bounds),
                Decision::Borderline => output.indeterminate.push(bounds),
                Decision::Absent => {}
            }
        }
    }
    Ok(output)
}
