//! Select only the existing multipart retained-journal observation route.
//! No IDs, hashes, text, editor requests or authority to clear or replay a journal.
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct JournalState {
    pending_present: bool,
    repair_pending_present: bool,
    repair_pending_truthy: bool,
    repair_present: bool,
}

pub(super) fn decision(state: JournalState) -> Option<&'static str> {
    if state.repair_pending_truthy && !state.repair_pending_present {
        return None;
    }
    Some(if state.pending_present {
        "pending\n"
    } else if state.repair_pending_truthy {
        "repair_pending\n"
    } else if state.repair_present && !state.repair_pending_present {
        "hold\n"
    } else {
        "noop\n"
    })
}

#[cfg(test)]
mod tests {
    use super::super::run_operation;
    use serde_json::json;

    #[test]
    fn exact_preflight_precedence_and_strict_wire() {
        for pending in [false, true] {
            for repair_key in [false, true] {
                for repair_truthy in [false, true] {
                    for repair in [false, true] {
                        let packet = json!({"kind":"docs_preflight","request":{
                            "pending_present":pending,"repair_pending_present":repair_key,
                            "repair_pending_truthy":repair_truthy,"repair_present":repair
                        }});
                        let mut out = Vec::new();
                        let result = run_operation(packet.to_string().as_bytes(), &mut out);
                        if repair_truthy && !repair_key {
                            assert_eq!(result, None);
                            assert!(out.is_empty());
                            continue;
                        }
                        assert_eq!(result, Some(()));
                        let expected = match (pending, repair_truthy, repair, repair_key) {
                            (true, _, _, _) => "pending\n",
                            (false, true, _, _) => "repair_pending\n",
                            (false, false, true, false) => "hold\n",
                            _ => "noop\n",
                        };
                        assert_eq!(out, expected.as_bytes());
                    }
                }
            }
        }
        for invalid in [
            br#"{"kind":"docs_preflight","request":{"pending_present":false,"repair_pending_present":false,"repair_pending_truthy":false,"repair_present":0}}"#.as_slice(),
            br#"{"kind":"docs_preflight","request":{"pending_present":false,"repair_pending_present":false,"repair_pending_truthy":false,"repair_present":false,"text":"private"}}"#,
            br#"{"kind":"docs_preflight","request":{"pending_present":false,"pending_present":true,"repair_pending_present":false,"repair_pending_truthy":false,"repair_present":false}}"#,
        ] {
            let mut out = Vec::new();
            assert_eq!(run_operation(invalid, &mut out), None);
            assert!(out.is_empty());
        }
    }
}
