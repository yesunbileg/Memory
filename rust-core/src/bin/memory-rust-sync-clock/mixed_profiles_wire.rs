//! Exact combined masking for independently qualified typed fenced exports.

use std::io::{Read, Write};
use std::ops::Range;

use super::{env_profile_wire, json_profile_wire, yaml_profile_wire};

const FENCE: &str = "\x60\x60\x60";
const MAX_INPUT: usize = 2 * 1024 * 1024;
const MAX_FIELDS: usize = 12_288;
const MAX_SECTIONS: usize = 64;

#[derive(Clone, Copy)]
enum Profile {
    Env,
    Json,
    Yaml,
}

fn line_body(line: &str) -> &str {
    line.strip_suffix('\n')
        .map_or(line, |line| line.strip_suffix('\r').unwrap_or(line))
}

fn opening(line: &str) -> Option<Profile> {
    if !line.ends_with('\n') {
        return None;
    }
    match line_body(line).strip_prefix(FENCE)? {
        "env" | "dotenv" => Some(Profile::Env),
        "json" => Some(Profile::Json),
        "yaml" | "yml" => Some(Profile::Yaml),
        _ => None,
    }
}

fn ranges(text: &str) -> Option<Vec<Range<usize>>> {
    let mut lines = text.split_inclusive('\n');
    let mut offset = 0;
    let mut active = None;
    let mut sections = 0;
    let mut kinds = 0_u8;
    let mut result = Vec::new();
    for line in &mut lines {
        let start_line = offset;
        offset += line.len();
        if let Some((kind, start)) = active {
            if line_body(line) != FENCE {
                continue;
            }
            let block = text.get(start..offset)?;
            let scoped = match kind {
                Profile::Env => env_profile_wire::ranges(block)?,
                Profile::Json => json_profile_wire::ranges(block)?,
                Profile::Yaml => yaml_profile_wire::ranges(block)?,
            };
            if scoped.is_empty() || result.len() + scoped.len() > MAX_FIELDS {
                return None;
            }
            result.extend(
                scoped
                    .into_iter()
                    .map(|span| start + span.start..start + span.end),
            );
            sections += 1;
            kinds |= 1 << (kind as u8);
            active = None;
        } else if !line_body(line).bytes().all(|ch| matches!(ch, b' ' | b'\t')) {
            if sections >= MAX_SECTIONS {
                return None;
            }
            active = Some((opening(line)?, start_line));
        }
    }
    if active.is_some() || kinds.count_ones() < 2 {
        return None;
    }
    Some(result)
}

pub fn run(input: impl Read, mut output: impl Write) -> Option<()> {
    let mut raw = Vec::new();
    input
        .take((MAX_INPUT + 1) as u64)
        .read_to_end(&mut raw)
        .ok()?;
    if raw.len() > MAX_INPUT || !raw.is_ascii() {
        return None;
    }
    let spans = ranges(std::str::from_utf8(&raw).ok()?)?;
    let mut reply = Vec::from(b"MVM1");
    for span in spans {
        reply.extend_from_slice(&u32::try_from(span.start).ok()?.to_le_bytes());
        reply.extend_from_slice(&u32::try_from(span.end).ok()?.to_le_bytes());
        reply.resize(reply.len() + span.len(), b'*');
    }
    output.write_all(&reply).ok()
}

#[cfg(test)]
mod tests {
    use super::run;

    #[test]
    fn all_independent_sections_must_be_complete_before_output() {
        let sample = b"\x60\x60\x60env\nAPI_KEY='synthetic-token'\n\x60\x60\x60\n\n\x60\x60\x60yaml\nsecret: 'synthetic-value'\n\x60\x60\x60";
        let mut out = Vec::new();
        assert_eq!(run(sample.as_slice(), &mut out), Some(()));
        assert!(out.starts_with(b"MVM1"));
        assert_eq!(out.iter().filter(|&&ch| ch == b'*').count(), 30);
        for bad in [
            &sample[..sample.len() - 3],
            b"\x60\x60\x60env\nAPI_KEY='synthetic-token'\n\x60\x60\x60\n",
            b"\x60\x60\x60env\nAPI_KEY='synthetic-token'\n\x60\x60\x60\noutside text",
        ] {
            out.clear();
            assert_eq!(run(bad, &mut out), None);
            assert!(out.is_empty());
        }
    }
}
