// Ordinal facts only. The archive owner executes typed mutations in its transaction.
use std::{
    collections::HashSet,
    io::{Read, Write},
};

use serde::Deserialize;
use serde_json::json;

const MAX_ROWS: usize = 16_384;
const MAX_BYTES: usize = 512 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    // (revision-group ordinal, original job stage: none/done/cleanup/other).
    missing: Vec<(usize, u8)>,
    // (checkpoint state: absent/null/done/cleanup, matching receipt count, expected count).
    recovery: Vec<(u8, usize, usize)>,
}

pub(super) fn run(input: impl Read, mut output: impl Write) -> Option<()> {
    let mut bytes = Vec::new();
    input
        .take((MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_BYTES || bytes.iter().find(|c| !c.is_ascii_whitespace()) != Some(&b'{') {
        return None;
    }
    let request: Request = serde_json::from_slice(&bytes).ok()?;
    if request.version != 1 || request.missing.len() + request.recovery.len() > MAX_ROWS {
        return None;
    }
    let mut groups = HashSet::new();
    let mut absence_actions = Vec::with_capacity(request.missing.len());
    for (group, prior) in request.missing {
        if group >= MAX_ROWS || prior > 3 {
            return None;
        }
        // Only the first omission may capture the previous stage. Further
        // absent parts update the existing hold without replacing its owner.
        let action = match (groups.insert(group), prior) {
            (true, 0) => 1, // capture null, then mark missing
            (true, 1) => 2, // capture done, then mark missing
            (true, 2) => 3, // capture cleanup, then mark missing
            _ => 0,         // mark missing without capturing a stage
        };
        absence_actions.push(action);
    }
    let mut recovery_actions = Vec::with_capacity(request.recovery.len());
    for (prior, matched, expected) in request.recovery {
        if prior > 3 || matched > MAX_ROWS || expected > MAX_ROWS {
            return None;
        }
        let proven = expected > 0 && matched == expected;
        recovery_actions.push(match (prior, proven) {
            (1, true) => 1, // remove synthetic hold row
            (2, true) => 2, // restore done
            (3, true) => 3, // restore cleanup
            _ => 0,         // retain hold
        });
    }
    let reply = json!({
        "version": 1, "absence_actions": absence_actions, "recovery_actions": recovery_actions,
    });
    writeln!(output, "{reply}").ok()?;
    output.flush().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_absent_part_captures_original_and_recovery_requires_all_receipts() {
        let raw = br#"{"version":1,"missing":[[0,1],[0,1],[1,2],[2,3]],"recovery":[[1,2,2],[2,1,2],[3,2,2],[1,0,0]]}"#;
        let mut out = Vec::new();
        assert!(run(raw.as_slice(), &mut out).is_some());
        assert_eq!(
            out,
            b"{\"absence_actions\":[2,0,3,0],\"recovery_actions\":[1,0,3,0],\"version\":1}\n"
        );
    }

    #[test]
    fn malformed_or_unbounded_input_does_not_produce_a_write_plan() {
        for raw in [
            br#"[1,[],[]]"#.as_slice(),
            br#"{"version":1,"missing":[],"recovery":[],"extra":1}"#,
            br#"{"version":1,"missing":[[16384,0]],"recovery":[]}"#,
            br#"{"version":1,"missing":[[0,4]],"recovery":[]}"#,
            br#"{"version":1,"missing":[],"recovery":[[4,1,1]]}"#,
            br#"{"version":1,"missing":[],"recovery":[[1,1,16385]]}"#,
        ] {
            let mut out = Vec::new();
            assert!(run(raw, &mut out).is_none());
            assert!(out.is_empty());
        }
        let mut out = Vec::new();
        assert!(run(vec![b' '; MAX_BYTES + 1].as_slice(), &mut out).is_none());
        assert!(out.is_empty());
    }
}
