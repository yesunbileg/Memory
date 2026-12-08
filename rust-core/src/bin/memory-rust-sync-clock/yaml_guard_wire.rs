//! One bounded local request from the publication guard. Never echo input.

use std::io::{Read, Write};

use memory_rust_catalog::detector::{MAX_INPUT_BYTES, has_unmasked_yaml_default};

pub fn run(input: impl Read, mut output: impl Write) -> Option<()> {
    let mut text = Vec::new();
    input
        .take((MAX_INPUT_BYTES + 1) as u64)
        .read_to_end(&mut text)
        .ok()?;
    if text.len() > MAX_INPUT_BYTES {
        return None;
    }
    let result = has_unmasked_yaml_default(std::str::from_utf8(&text).ok()?).ok()?;
    let output_bytes: &[u8] = if result {
        b"yaml-guard-v1 sensitive\n"
    } else {
        b"yaml-guard-v1 clear\n"
    };
    output.write_all(output_bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::{MAX_INPUT_BYTES, run};

    #[test]
    fn reply_is_fixed_and_bad_input_is_content_free() {
        for (input, expected) in [
            (
                "test.api-key:\n  example: 'quoted''synthetic'\n".as_bytes(),
                Some(b"yaml-guard-v1 sensitive\n".as_slice()),
            ),
            (
                "test.api-key:\n  example: '<fixture>'\n".as_bytes(),
                Some(b"yaml-guard-v1 clear\n".as_slice()),
            ),
            (b"test.key:\n  default: \xff", None),
            (&vec![b'a'; MAX_INPUT_BYTES + 1], None),
        ] {
            let mut out = Vec::new();
            assert_eq!(run(input, &mut out), expected.map(|_| ()));
            assert_eq!(out, expected.unwrap_or_default());
        }
    }
}
