//! Local NotebookLM inventory policy. No provider transport or diagnostics.
use std::collections::HashSet;
use std::io::{self, Read, Write};

const MAX_INPUT: usize = 8 * 1024 * 1024;

fn decision(input: &[u8]) -> Option<&'static [u8]> {
    // null represents a non-list inventory, null entries represent invalid IDs.
    // IDs are canonical hex of Python UTF-8/surrogatepass bytes; this preserves
    // exact Python string equality even for unpaired surrogates.
    let ids: Option<Vec<Option<String>>> = serde_json::from_slice(input).ok()?;
    let Some(ids) = ids else {
        return Some(b"not-list\n");
    };
    let mut seen = HashSet::with_capacity(ids.len());
    for id in ids {
        let Some(id) = id else {
            return Some(b"invalid-ids\n");
        };
        if id.len() % 2 != 0
            || !id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return None;
        }
        if id.is_empty() || !seen.insert(id) {
            return Some(b"invalid-ids\n");
        }
    }
    Some(b"valid\n")
}

fn run(input: impl Read, mut output: impl Write) -> Option<()> {
    let mut bytes = Vec::new();
    input
        .take((MAX_INPUT + 1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_INPUT {
        return None;
    }
    output.write_all(decision(&bytes)?).ok()
}

fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let result = match args.as_slice() {
        [arg] if arg == "--provider-adapter-protocol" => io::stdout()
            .lock()
            .write_all(b"memory-rust-provider-adapter-v1\n")
            .ok(),
        [arg] if arg == "--validate-inventory-v1" => run(io::stdin().lock(), io::stdout().lock()),
        _ => None,
    };
    if result.is_none() {
        std::process::exit(2);
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_INPUT, run};

    #[test]
    fn typed_decisions() {
        for (input, expected) in [
            ("null", "not-list\n"),
            ("[]", "valid\n"),
            (r#"["61","62","20","00","eda080"]"#, "valid\n"),
            (r#"["61","61"]"#, "invalid-ids\n"),
            (r#"[""]"#, "invalid-ids\n"),
            ("[null]", "invalid-ids\n"),
        ] {
            let mut output = Vec::new();
            assert_eq!(run(input.as_bytes(), &mut output), Some(()));
            assert_eq!(output, expected.as_bytes());
        }
    }

    #[test]
    fn malformed_or_oversized_requests_are_silent() {
        for input in [
            b"{}".as_slice(),
            b"[1]",
            br#"["A0"]"#,
            br#"["f"]"#,
            b"[] trailing",
            &vec![b' '; MAX_INPUT + 1],
        ] {
            let mut output = Vec::new();
            assert_eq!(run(input, &mut output), None);
            assert!(output.is_empty());
        }
    }
}
