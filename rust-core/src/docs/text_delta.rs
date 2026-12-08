use crate::docs::error::{DocsErrorCode, DocsWebError, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[path = "../bin/memory-rust-docs/mark_ranges.rs"]
mod mark_ranges;

use mark_ranges::is_mark;
pub use mark_ranges::UNICODE_VERSION as MARK_UNICODE_VERSION;

pub const DOCS_LIMIT: usize = 1_000_000;
pub const INDEX_RECEIPT_PREFIX: &str = "Memory publication receipt ";
pub const PART_LIMIT: usize = DOCS_LIMIT - INDEX_RECEIPT_PREFIX.len() - 25;
pub const WRITE_TEXT_BUDGET: usize = 64_000;
pub const MAX_DIFF_WORK: usize = 1_000_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextEdit {
    pub start: usize,
    pub end: usize,
    pub text: String,
}

pub fn snapshot_sha256(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

pub fn utf16_length(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

/// Normalize CRLF/CR to LF and escape unsafe control/PUA characters as `\uXXXX`.
pub fn docs_text(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                output.push('\n');
            }
            '\u{0}'..='\u{8}' | '\u{b}'..='\u{1f}' | '\u{e000}'..='\u{f8ff}' => {
                use std::fmt::Write;
                let _ = write!(&mut output, "\\u{:04x}", c as u32);
            }
            _ => output.push(c),
        }
    }
    output
}

/// Split canonicalized document text into UTF-16 bounded parts with 8192-char newline lookback.
pub fn split_document(text: &str) -> Vec<String> {
    let chars: Vec<char> = docs_text(text).chars().collect();
    let mut parts = Vec::new();
    let mut start = 0;
    loop {
        let mut stop = start;
        let mut units = 0;
        while stop < chars.len() {
            let next = chars[stop].len_utf16();
            if units + next > PART_LIMIT {
                break;
            }
            units += next;
            stop += 1;
        }
        if stop == chars.len() {
            parts.push(chars[start..stop].iter().collect());
            return parts;
        }
        let search_start = start.max(stop.saturating_sub(8192));
        let end = chars[search_start..stop]
            .iter()
            .rposition(|c| *c == '\n')
            .map_or(stop, |i| search_start + i + 1);
        parts.push(chars[start..end].iter().collect());
        start = end;
    }
}

fn units(chars: &[char]) -> usize {
    chars.iter().map(|c| c.len_utf16()).sum()
}

fn unsafe_boundary(text: &[char], i: usize) -> bool {
    i > 0
        && i < text.len()
        && (is_mark(text[i]) || text[i - 1] == '\u{200d}' || text[i] == '\u{200d}')
}

fn trim_edit(before: &[char], after: &[char], offset: usize) -> TextEdit {
    let mut prefix = before.iter().zip(after).take_while(|(a, b)| a == b).count();
    let mut suffix = before[prefix..]
        .iter()
        .rev()
        .zip(after[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    while unsafe_boundary(before, prefix) || unsafe_boundary(after, prefix) {
        prefix -= 1;
    }
    while unsafe_boundary(before, before.len() - suffix)
        || unsafe_boundary(after, after.len() - suffix)
    {
        suffix -= 1;
    }
    TextEdit {
        start: offset + units(&before[..prefix]),
        end: offset + units(&before[..before.len() - suffix]),
        text: after[prefix..after.len() - suffix].iter().collect(),
    }
}

fn lines(text: &[char]) -> Vec<usize> {
    let mut out = vec![0];
    let mut i = 0;
    while i < text.len() {
        let c = text[i];
        i += 1;
        if c == '\r' && text.get(i) == Some(&'\n') {
            i += 1;
        }
        if matches!(
            c,
            '\r' | '\n' | '\u{b}' | '\u{c}' | '\u{1c}'
                ..='\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}'
        ) {
            out.push(i);
        }
    }
    if out.last() != Some(&text.len()) {
        out.push(text.len());
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Op {
    Equal,
    Insert,
    Delete,
}

fn myers(old: &[char], new: &[char], a: &[usize], b: &[usize], max_d: usize) -> Option<Vec<Op>> {
    let (n, m) = ((a.len() - 1) as isize, (b.len() - 1) as isize);
    let center = max_d as isize + 1;
    let index = |k: isize| (center + k) as usize;
    let mut frontier = vec![-1isize; 2 * max_d + 3];
    frontier[index(1)] = 0;
    let mut trace = Vec::new();
    for distance in 0..=max_d as isize {
        trace.push(frontier.clone());
        for k in (-distance..=distance).step_by(2) {
            let mut x = if k == -distance
                || (k != distance && frontier[index(k - 1)] < frontier[index(k + 1)])
            {
                frontier[index(k + 1)]
            } else {
                frontier[index(k - 1)] + 1
            };
            let mut y = x - k;
            while x < n
                && y < m
                && old[a[x as usize]..a[x as usize + 1]] == new[b[y as usize]..b[y as usize + 1]]
            {
                x += 1;
                y += 1;
            }
            frontier[index(k)] = x;
            if x < n || y < m {
                continue;
            }
            let mut ops = Vec::new();
            (x, y) = (n, m);
            for step in (0..=distance).rev() {
                let prev = &trace[step as usize];
                let k = x - y;
                let pk = if k == -step || (k != step && prev[index(k - 1)] < prev[index(k + 1)]) {
                    k + 1
                } else {
                    k - 1
                };
                let px = prev[index(pk)];
                let py = px - pk;
                while x > px && y > py {
                    ops.push(Op::Equal);
                    x -= 1;
                    y -= 1;
                }
                if step != 0 {
                    if x == px {
                        ops.push(Op::Insert);
                        y -= 1;
                    } else {
                        ops.push(Op::Delete);
                        x -= 1;
                    }
                }
            }
            while x > 0 && y > 0 {
                ops.push(Op::Equal);
                x -= 1;
                y -= 1;
            }
            ops.extend(std::iter::repeat_n(Op::Delete, x as usize));
            ops.extend(std::iter::repeat_n(Op::Insert, y as usize));
            ops.reverse();
            return Some(ops);
        }
    }
    None
}

/// Compute minimal UTF-16 edits in reverse document order (end to start).
pub fn text_edits(before: &str, after: &str) -> Vec<TextEdit> {
    if before == after {
        return vec![];
    }
    let old: Vec<char> = before.chars().collect();
    let new: Vec<char> = after.chars().collect();
    if after.starts_with(before) || before.starts_with(after) {
        return vec![trim_edit(&old, &new, 0)];
    }
    let a = lines(&old);
    let b = lines(&new);
    let max_d = 256.min(MAX_DIFF_WORK / (a.len() + b.len() - 2).max(1));
    let Some(ops) = myers(&old, &new, &a, &b, max_d) else {
        return vec![trim_edit(&old, &new, 0)];
    };
    let mut offsets = vec![0];
    for span in a.windows(2) {
        offsets.push(offsets.last().unwrap() + units(&old[span[0]..span[1]]));
    }
    let (mut i, mut j) = (0, 0);
    let mut start = None;
    let mut edits = Vec::new();
    for op in ops.into_iter().chain(std::iter::once(Op::Equal)) {
        match op {
            Op::Equal => {
                if let Some((x, y)) = start.take() {
                    edits.push(trim_edit(&old[a[x]..a[i]], &new[b[y]..b[j]], offsets[x]));
                }
                i += 1;
                j += 1;
            }
            Op::Delete => {
                start.get_or_insert((i, j));
                i += 1;
            }
            Op::Insert => {
                start.get_or_insert((i, j));
                j += 1;
            }
        }
    }
    edits.reverse();
    edits
}

/// Bound seed writes and other large edits without resending unchanged context.
pub fn next_target(before: &str, after: &str) -> Result<String> {
    let edits = text_edits(before, after);
    let total_cost: usize = edits.iter().map(|e| e.text.chars().count() + 64).sum();
    if total_cost <= WRITE_TEXT_BUDGET {
        return Ok(after.to_owned());
    }
    let mut result_u16: Vec<u16> = before.encode_utf16().collect();
    let mut budget: isize = WRITE_TEXT_BUDGET as isize;
    for edit in edits {
        budget -= 64;
        if budget <= 0 {
            break;
        }
        let take_chars = budget as usize;
        let slice: String = edit.text.chars().take(take_chars).collect();
        let consumed = slice.chars().count() as isize;
        let slice_u16: Vec<u16> = slice.encode_utf16().collect();
        let start = edit.start.min(result_u16.len());
        let end = edit.end.min(result_u16.len());
        result_u16.splice(start..end, slice_u16);
        budget -= consumed;
    }
    String::from_utf16(&result_u16)
        .map_err(|_| DocsWebError::new(DocsErrorCode::DocsWebSplitFailed))
}
