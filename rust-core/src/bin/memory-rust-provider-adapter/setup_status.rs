//! Local setup/status summary of the SDK's already observed source list.
//! This does not certify remote completeness or notebook/account ownership.
use super::inventory_read::{MAX_INPUT, valid_hex};
use serde::Deserialize;
use std::{
    collections::HashSet,
    io::{Read, Write},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    id: Option<String>,
    ready: Option<bool>,
}

fn decision(bytes: &[u8]) -> Option<String> {
    let rows: Vec<Row> = serde_json::from_slice(bytes).ok()?;
    let count = rows.len();
    let mut seen = HashSet::with_capacity(count);
    let mut ready = 0usize;
    let mut invalid_row = false;
    for row in rows {
        let Some(id) = row.id else {
            return Some("invalid-ids\n".into());
        };
        if !valid_hex(&id) {
            return None;
        }
        if id.is_empty() || !seen.insert(id) {
            return Some("invalid-ids\n".into());
        }
        match row.ready {
            Some(is_ready) => ready += usize::from(is_ready),
            None => invalid_row = true,
        }
    }
    if invalid_row {
        return Some("invalid-row\n".into());
    }
    Some(format!("ok|{count}|{ready}\n"))
}

pub(super) fn run(input: impl Read, mut output: impl Write) -> Option<()> {
    let mut bytes = Vec::new();
    input
        .take((MAX_INPUT + 1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_INPUT {
        return None;
    }
    output.write_all(decision(&bytes)?.as_bytes()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observed_inventory_summary() {
        for (raw, expected) in [
            ("[]", "ok|0|0\n"),
            (
                r#"[{"id":"61","ready":true},{"id":"62","ready":false}]"#,
                "ok|2|1\n",
            ),
            (r#"[{"id":"eda080","ready":false}]"#, "ok|1|0\n"),
            (
                r#"[{"id":"61","ready":true},{"id":"61","ready":false}]"#,
                "invalid-ids\n",
            ),
            (r#"[{"id":"","ready":true}]"#, "invalid-ids\n"),
            (r#"[{"id":null,"ready":true}]"#, "invalid-ids\n"),
            (r#"[{"id":"61","ready":null}]"#, "invalid-row\n"),
            (r#"[{"id":"61"}]"#, "invalid-row\n"),
        ] {
            assert_eq!(decision(raw.as_bytes()).as_deref(), Some(expected));
        }
        for raw in [
            "null",
            "{}",
            "[null]",
            "[",
            r#"[{"id":"zz","ready":true}]"#,
            r#"[{"id":"61","ready":1}]"#,
            r#"[{"id":"61","ready":true,"ready":false}]"#,
            r#"[{"id":"61","ready":true,"extra":0}]"#,
        ] {
            assert_eq!(decision(raw.as_bytes()), None);
        }
    }
}
