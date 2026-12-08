//! Local repair admission only. No document content, hash or editor authority.
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Candidate {
    Absent,
    Null,
    HashPair,
    Invalid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RepairState {
    repair_present: bool,
    pending_present: bool,
    candidate: Candidate,
}

pub(super) fn decision(state: RepairState) -> &'static str {
    if !state.repair_present || state.pending_present {
        return "hold\n";
    }
    match state.candidate {
        Candidate::Absent => "legacy\n",
        Candidate::Null => "fresh\n",
        Candidate::HashPair => "retained\n",
        Candidate::Invalid => "hold\n",
    }
}

#[cfg(test)]
mod tests {
    use super::super::run_operation;
    use serde_json::json;

    #[test]
    fn repair_admission_preserves_proof_requirement() {
        for repair in [false, true] {
            for pending in [false, true] {
                for (candidate, route) in [
                    ("absent", "legacy\n"),
                    ("null", "fresh\n"),
                    ("hash_pair", "retained\n"),
                    ("invalid", "hold\n"),
                ] {
                    let packet = json!({"kind":"docs_repair","request":{
                        "repair_present":repair,"pending_present":pending,"candidate":candidate
                    }});
                    let mut out = Vec::new();
                    assert_eq!(
                        run_operation(packet.to_string().as_bytes(), &mut out),
                        Some(())
                    );
                    let expected = if repair && !pending { route } else { "hold\n" };
                    assert_eq!(out, expected.as_bytes());
                }
            }
        }
        for invalid in [
            br#"{"kind":"docs_repair","request":{"repair_present":true,"pending_present":false,"candidate":"unknown"}}"#.as_slice(),
            br#"{"kind":"docs_repair","request":{"repair_present":1,"pending_present":false,"candidate":"null"}}"#,
            br#"{"kind":"docs_repair","request":{"repair_present":true,"pending_present":false,"candidate":"null","text":"synthetic"}}"#,
            br#"{"kind":"docs_repair","request":{"repair_present":true,"pending_present":false,"candidate":"null","candidate":"absent"}}"#,
        ] {
            let mut out = Vec::new();
            assert_eq!(run_operation(invalid, &mut out), None);
            assert!(out.is_empty());
        }
    }
}
