// Queue and lineage planning for the installed sync clock; no provider or DB access.
use std::io::{Read, Write};

use memory_rust_catalog::sync_queue::{Job, Stage, hold_lineages, order};
use serde::Deserialize;

const MAX_ROWS: usize = 4096;
const MAX_WIRE: usize = 128 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    jobs: Vec<(usize, u8, bool, bool)>,
}

pub(super) fn run(input: impl Read, mut output: impl Write) -> Option<()> {
    use Stage::*;
    let mut bytes = Vec::new();
    input
        .take((MAX_WIRE + 1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_WIRE || bytes.iter().find(|c| !c.is_ascii_whitespace()) != Some(&b'{') {
        return None;
    }
    let request: Request = serde_json::from_slice(&bytes).ok()?;
    if request.version != 1 || request.jobs.len() > MAX_ROWS {
        return None;
    }
    let labels: Vec<_> = (0..request.jobs.len()).map(|i| i.to_string()).collect();
    let mut jobs = Vec::with_capacity(request.jobs.len());
    let mut scope = Vec::new();
    for (i, &(segment, stage, has_parent, scoped)) in request.jobs.iter().enumerate() {
        let label = labels.get(segment)?.as_str();
        if scoped {
            scope.push(label);
        }
        let stage = *[
            Pending, Blocked, Uploading, Uncertain, Registered, Processing, Ready, Cleanup, Missing,
        ]
        .get(usize::from(stage))?;
        jobs.push(Job {
            id: i as i64,
            segment: label,
            stage,
            has_parent,
        });
    }
    let reply = serde_json::json!({"version": 1, "order": order(&jobs, Some(&scope))});
    writeln!(output, "{reply}").ok()?;
    output.flush().ok()
}

const MAX_HOLD_WIRE: usize = 160 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HoldRequest {
    version: u8,
    roots: Vec<String>,
    edges: Vec<(String, String)>,
}

/// A deny-set only. Reuse the existing bounded lineage closure; the caller
/// retains the independent root/edge closure check and publication authority.
pub(super) fn run_holds(input: impl Read, mut output: impl Write) -> Option<()> {
    let mut bytes = Vec::new();
    input
        .take((MAX_HOLD_WIRE + 1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_HOLD_WIRE
        || bytes.iter().find(|c| !c.is_ascii_whitespace()) != Some(&b'{')
    {
        return None;
    }
    let request: HoldRequest = serde_json::from_slice(&bytes).ok()?;
    if request.version != 1 {
        return None;
    }
    let roots: Vec<&str> = request.roots.iter().map(String::as_str).collect();
    let edges: Vec<(&str, &str)> = request
        .edges
        .iter()
        .map(|(parent, child)| (parent.as_str(), child.as_str()))
        .collect();
    let held = hold_lineages(&roots, &edges).ok()?;
    let reply = serde_json::json!({"version": 1, "held": held});
    writeln!(output, "{reply}").ok()?;
    output.flush().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_or_oversized_packets_do_not_produce_a_plan() {
        for packet in [
            r#"[1,[]]"#,
            r#"{"version":1,"version":1,"jobs":[]}"#,
            r#"{"version":1,"jobs":[],"extra":false}"#,
            r#"{"version":2,"jobs":[]}"#,
            r#"{"version":1,"jobs":[[1,1,false,true]]}"#,
            r#"{"version":1,"jobs":[[0,9,false,true]]}"#,
            r#"{"version":1,"jobs":[[0,1,0,true]]}"#,
        ] {
            let mut out = Vec::new();
            assert!(run(packet.as_bytes(), &mut out).is_none(), "{packet}");
            assert!(out.is_empty(), "{packet}");
        }
        let too_many = serde_json::json!({
            "version": 1, "jobs": vec![(0_u16, 0_u8, false, true); MAX_ROWS + 1]
        });
        let mut out = Vec::new();
        assert!(run(too_many.to_string().as_bytes(), &mut out).is_none());
        assert!(run(vec![b' '; MAX_WIRE + 1].as_slice(), &mut out).is_none());
        assert!(out.is_empty());
    }
}
