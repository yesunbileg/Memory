//! Admit only the exact submitted-save revision receipt; no editor access.
use serde::Deserialize;

// The ordinary Node/editor bridge emits JavaScript numbers. Never attest a
// revision or byte count that cannot be represented exactly by that bridge.
const MAX_SAFE: u64 = (1 << 53) - 1;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Receipt {
    previous: Option<u64>,
    bytes: Option<u64>,
    http: Option<u64>,
    transformed: Option<bool>,
    server_revision: Option<u64>,
    range: Option<[u64; 2]>,
}

pub(super) fn decision(receipt: Receipt) -> &'static str {
    let Some(previous) = receipt.previous.filter(|n| *n <= MAX_SAFE) else {
        return "uncertain\n";
    };
    if !receipt.bytes.is_some_and(|n| (1..=MAX_SAFE).contains(&n))
        || !receipt.http.is_some_and(|n| (200..300).contains(&n))
    {
        return "uncertain\n";
    }
    // Preserve the transformed-save conflict even when the revision proof
    // is missing. It says nothing about whether the body was applied.
    if receipt.transformed == Some(true) {
        return "conflict\n";
    }
    let Some(next) = previous.checked_add(1).filter(|n| *n <= MAX_SAFE) else {
        return "uncertain\n";
    };
    if receipt.transformed == Some(false)
        && receipt.server_revision == Some(previous)
        && receipt.range == Some([next, next])
    {
        "confirmed\n"
    } else {
        "uncertain\n"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn evaluate(value: Value) -> &'static str {
        decision(serde_json::from_value(value).unwrap())
    }

    #[test]
    fn exact_receipt_and_conflict_precedence() {
        let valid = json!({"previous":7,"bytes":258,"http":200,"transformed":false,
            "server_revision":7,"range":[8,8]});
        assert_eq!(evaluate(valid.clone()), "confirmed\n");
        for (key, value) in [
            ("previous", json!(null)),
            ("bytes", json!(0)),
            ("http", json!(300)),
            ("transformed", json!(null)),
            ("server_revision", json!(8)),
            ("range", json!([8, 9])),
            ("range", json!([7, 7])),
            ("range", json!([9, 9])),
            ("range", json!(null)),
        ] {
            let mut input = valid.clone();
            input[key] = value;
            assert_eq!(evaluate(input), "uncertain\n", "{key}");
        }
        let mut transformed = valid.clone();
        transformed["transformed"] = json!(true);
        transformed["range"] = json!(null);
        assert_eq!(evaluate(transformed.clone()), "conflict\n");
        transformed["http"] = json!(500);
        assert_eq!(evaluate(transformed), "uncertain\n");
        let mut boundary = valid;
        boundary["previous"] = json!(MAX_SAFE - 1);
        boundary["server_revision"] = json!(MAX_SAFE - 1);
        boundary["range"] = json!([MAX_SAFE, MAX_SAFE]);
        assert_eq!(evaluate(boundary.clone()), "confirmed\n");
        boundary["previous"] = json!(MAX_SAFE);
        boundary["server_revision"] = json!(MAX_SAFE);
        boundary["range"] = json!([MAX_SAFE + 1, MAX_SAFE + 1]);
        assert_eq!(evaluate(boundary), "uncertain\n");
    }

    #[test]
    fn strict_numeric_wire() {
        for bad in [
            r#"{"previous":true}"#,
            r#"{"previous":1.0}"#,
            r#"{"previous":-1}"#,
            r#"{"range":[1,1,1]}"#,
            r#"{"transformed":0}"#,
            r#"{"previous":1,"previous":2}"#,
            r#"{"unrelated":"synthetic"}"#,
        ] {
            assert!(serde_json::from_str::<Receipt>(bad).is_err());
        }
    }
}
