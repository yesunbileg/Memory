//! One native replacement receipt for a qualified provider and assignment tail.

use std::io::{Read, Write};

use super::{provider_guard_wire, simple_password_wire};

const MAX_INPUT: usize = 4 * 64 * 1024 + 8;

pub fn run(input: impl Read, mut output: impl Write) -> Option<()> {
    let mut request = Vec::new();
    input
        .take((MAX_INPUT + 1) as u64)
        .read_to_end(&mut request)
        .ok()?;
    if !request.starts_with(b"PAQ1") || request.len() > MAX_INPUT {
        return None;
    }
    let from = u32::from_le_bytes(request.get(4..8)?.try_into().ok()?) as usize;
    let tail = std::str::from_utf8(request.get(8..)?).ok()?;
    if from != 0 && tail.as_bytes().get(from.checked_sub(1)?) != Some(&b'\n') {
        return None;
    }
    let provider = provider_guard_wire::render_payload(tail)?;
    let assignment = simple_password_wire::render_payload(tail.get(from..)?)?;
    let mut reply = Vec::from(b"PAM1");
    reply.extend_from_slice(&u32::try_from(provider.len()).ok()?.to_le_bytes());
    reply.extend(provider);
    reply.extend(assignment);
    output.write_all(&reply).ok()
}

#[cfg(test)]
mod tests {
    use super::run;

    #[test]
    fn refuse_cutting_an_assignment_line_or_bad_utf8() {
        for bad in [
            b"PAQ1\x01\0\0\0password='synthetic-example'".as_slice(),
            b"PAQ1\0\0\0\0password=\xff",
            b"PAQ1\xff\xff\xff\xff",
        ] {
            let mut out = Vec::new();
            assert_eq!(run(bad, &mut out), None);
            assert!(out.is_empty());
        }
    }
}
