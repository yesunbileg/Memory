use super::mark_ranges::{UNICODE_VERSION, is_mark};
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u32,
    unicode_version: String,
    before: String,
    after: String,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Edit {
    start: usize,
    end: usize,
    text: String,
}

pub fn plan(input: &[u8]) -> Result<Vec<Edit>, ()> {
    let req: Request = serde_json::from_slice(input).map_err(|_| ())?;
    if req.version != 1 || req.unicode_version != UNICODE_VERSION {
        return Err(());
    }
    Ok(text_edits(&req.before, &req.after))
}

fn units(chars: &[char]) -> usize {
    chars.iter().map(|c| c.len_utf16()).sum()
}

fn unsafe_boundary(text: &[char], i: usize) -> bool {
    i > 0
        && i < text.len()
        && (is_mark(text[i]) || text[i - 1] == '\u{200d}' || text[i] == '\u{200d}')
}

fn trim(before: &[char], after: &[char], offset: usize) -> Edit {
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
    Edit {
        start: offset + units(&before[..prefix]),
        end: offset + units(&before[..before.len() - suffix]),
        text: after[prefix..after.len() - suffix].iter().collect(),
    }
}

// Python str.splitlines(keepends=True), including CRLF as one boundary.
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

// Match the oracle's strict '<' tie-break and trace-before-distance convention.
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

fn text_edits(before: &str, after: &str) -> Vec<Edit> {
    if before == after {
        return vec![];
    }
    let old: Vec<char> = before.chars().collect();
    let new: Vec<char> = after.chars().collect();
    if after.starts_with(before) || before.starts_with(after) {
        return vec![trim(&old, &new, 0)];
    }
    let a = lines(&old);
    let b = lines(&new);
    let max_d = 256.min(1_000_000 / (a.len() + b.len() - 2).max(1));
    let Some(ops) = myers(&old, &new, &a, &b, max_d) else {
        return vec![trim(&old, &new, 0)];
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
                    edits.push(trim(&old[a[x]..a[i]], &new[b[y]..b[j]], offsets[x]));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separated_edits_in_reverse_utf16_order() {
        assert_eq!(
            text_edits("😀a\r\nsame\nold", "😀b\r\nsame\nnew"),
            vec![
                Edit {
                    start: 10,
                    end: 13,
                    text: "new".into()
                },
                Edit {
                    start: 2,
                    end: 3,
                    text: "b".into()
                },
            ]
        );
    }

    #[test]
    fn mark_and_zwj_boundary() {
        assert_eq!(
            text_edits("a\u{301}", "b\u{301}"),
            vec![Edit {
                start: 0,
                end: 2,
                text: "b\u{301}".into()
            }]
        );
        assert_eq!(
            text_edits("👩\u{200d}💻", "👩\u{200d}🔧"),
            vec![Edit {
                start: 0,
                end: 5,
                text: "👩\u{200d}🔧".into()
            }]
        );
    }

    #[test]
    fn unrelated_rewrite_uses_fallback() {
        let before = "old\n".repeat(300);
        let after = "new\n".repeat(300);
        assert_eq!(
            text_edits(&before, &after),
            vec![Edit {
                start: 0,
                end: 1199,
                text: after[..1199].into()
            }]
        );
    }
}
