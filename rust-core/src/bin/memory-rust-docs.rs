//! Local, opt-in pure Docs document planner. No archive or provider access.
use std::io::{self, Read, Write};

const LIMIT: usize = 1_000_000 - "Memory publication receipt ".len() - 25;
const MAX_INPUT: usize = 8 * 1024 * 1024;

fn canonicalize(text: &str) -> Vec<char> {
    let mut output = Vec::new();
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
                output.extend(format!("\\u{:04x}", c as u32).chars());
            }
            _ => output.push(c),
        }
    }
    output
}

fn split_document(text: &str) -> Vec<String> {
    let chars = canonicalize(text);
    let mut parts = Vec::new();
    let mut start = 0;
    loop {
        let mut stop = start;
        let mut units = 0;
        while stop < chars.len() {
            let next = chars[stop].len_utf16();
            if units + next > LIMIT {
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

fn run() -> Result<(), ()> {
    if std::env::args_os().skip(1).collect::<Vec<_>>() != ["--split-document"] {
        return Err(());
    }
    let mut input = Vec::new();
    io::stdin()
        .lock()
        .take((MAX_INPUT + 1) as u64)
        .read_to_end(&mut input)
        .map_err(|_| ())?;
    if input.len() > MAX_INPUT {
        return Err(());
    }
    let text = std::str::from_utf8(&input).map_err(|_| ())?;
    let mut output = io::BufWriter::new(io::stdout().lock());
    serde_json::to_writer(&mut output, &split_document(text)).map_err(|_| ())?;
    output.flush().map_err(|_| ())?;
    Ok(())
}

fn main() {
    if run().is_err() {
        eprintln!("Docs split planning failed");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_editor_text() {
        assert_eq!(
            split_document("x\r\ny\rz\t\0\u{b}\u{e000}😀"),
            ["x\ny\nz\t\\u0000\\u000b\\ue000😀"]
        );
        assert_eq!(split_document(""), [""]);
    }

    #[test]
    fn utf16_and_newline_boundary() {
        let prefix = "a".repeat(LIMIT - 1);
        assert_eq!(
            split_document(&format!("{prefix}😀x")),
            [prefix, "😀x".to_owned()]
        );
        let prefix = format!("{}\n", "a".repeat(LIMIT - 10));
        assert_eq!(
            split_document(&format!("{prefix}{}", "b".repeat(20))),
            [prefix, "b".repeat(20)]
        );
    }
}
