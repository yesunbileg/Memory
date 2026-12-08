//! Finalize disposition only. The authenticated SDK owns the upload and
//! the synchronous recorder owns durable registration. Never authorize a resend.
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Receipt {
    recorded: bool,
    valid_return: bool,
    same_source: bool,
}

pub(super) fn decision(receipt: Receipt) -> Option<&'static str> {
    if receipt.same_source && !(receipt.recorded && receipt.valid_return) {
        return None; // contradictory witness
    }
    Some(if receipt.same_source {
        "confirmed\n"
    } else {
        "uncertain\n"
    })
}

#[cfg(test)]
mod tests {
    use super::super::run_operation;
    use serde_json::json;

    #[test]
    fn tracked_finalize_never_permits_retry() {
        for recorded in [false, true] {
            for valid_return in [false, true] {
                for same_source in [false, true] {
                    let packet = json!({"kind":"upload_finalize","request":{
                        "recorded":recorded,"valid_return":valid_return,"same_source":same_source
                    }});
                    let mut out = Vec::new();
                    let result = run_operation(packet.to_string().as_bytes(), &mut out);
                    if same_source && !(recorded && valid_return) {
                        assert_eq!(result, None);
                        assert!(out.is_empty());
                    } else {
                        assert_eq!(result, Some(()));
                        assert_eq!(
                            out,
                            if same_source {
                                b"confirmed\n".as_slice()
                            } else {
                                b"uncertain\n"
                            }
                        );
                    }
                }
            }
        }
        for invalid in [
            br#"{"kind":"upload_finalize","request":{"recorded":1,"valid_return":true,"same_source":true}}"#.as_slice(),
            br#"{"kind":"upload_finalize","request":{"recorded":true,"valid_return":true,"same_source":true,"retry":true}}"#,
            br#"{"kind":"upload_finalize","request":{"recorded":true,"recorded":false,"valid_return":true,"same_source":true}}"#,
        ] {
            let mut out = Vec::new();
            assert_eq!(run_operation(invalid, &mut out), None);
            assert!(out.is_empty());
        }
    }
}
