//! Read-only result admission for NotebookLM's strict, authenticated SDK list.
//! The trusted SDK remains responsible for fetching a *complete* remote list.
//! This boundary sees only exact ID bytes and metadata type facts, not titles,
//! document IDs, credentials, network requests, or archive data.
use serde::Deserialize;
use std::collections::HashSet;
use std::io::{Read, Write};

pub(super) const MAX_INPUT: usize = 8 * 1024 * 1024;

pub(super) fn valid_hex(id: &str) -> bool {
    id.len() % 2 == 0
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

// Preserve the v1 general-purpose Python inventory validator's existing
// decisions, including surrogatepass IDs and arbitrary non-ID metadata.
fn ids_decision(ids: Option<Vec<Option<String>>>) -> Option<&'static [u8]> {
    let Some(ids) = ids else {
        return Some(b"not-list\n");
    };
    let mut seen = HashSet::with_capacity(ids.len());
    for id in ids {
        let Some(id) = id else {
            return Some(b"invalid-ids\n");
        };
        if !valid_hex(&id) {
            return None;
        }
        if id.is_empty() || !seen.insert(id) {
            return Some(b"invalid-ids\n");
        }
    }
    Some(b"valid\n")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadRow {
    id: Option<String>,
    title: bool,
    ready: bool,
    document: bool,
}

// Null is an observed non-list, never an empty inventory. Metadata facts are
// separate from ID validity so a partial/malformed row cannot become absence.
fn read_decision(input: &[u8]) -> Option<&'static [u8]> {
    let rows: Option<Vec<ReadRow>> = serde_json::from_slice(input).ok()?;
    let Some(rows) = rows else {
        return Some(b"not-list\n");
    };
    if rows
        .iter()
        .any(|row| !row.title || !row.ready || !row.document)
    {
        return Some(b"invalid-row\n");
    }
    ids_decision(Some(rows.into_iter().map(|row| row.id).collect()))
}

fn bounded_run(
    input: impl Read,
    mut output: impl Write,
    decide: impl FnOnce(&[u8]) -> Option<&'static [u8]>,
) -> Option<()> {
    let mut bytes = Vec::new();
    input
        .take((MAX_INPUT + 1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_INPUT {
        return None;
    }
    output.write_all(decide(&bytes)?).ok()
}

pub(super) fn run(input: impl Read, output: impl Write) -> Option<()> {
    bounded_run(input, output, |bytes| {
        ids_decision(serde_json::from_slice(bytes).ok()?)
    })
}

pub(super) fn run_read(input: impl Read, output: impl Write) -> Option<()> {
    bounded_run(input, output, read_decision)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn complete_list_and_empty_list_are_valid() {
        for raw in [
            r#"[]"#,
            r#"[{"id":"61","title":true,"ready":true,"document":true},{"id":"62","title":true,"ready":true,"document":true}]"#,
        ] {
            assert_eq!(read_decision(raw.as_bytes()), Some(b"valid\n".as_slice()));
        }
    }

    #[test]
    fn malformed_or_partial_rows_never_become_a_complete_list() {
        for (raw, expected) in [
            (r#"null"#, b"not-list\n".as_slice()),
            (
                r#"[{"id":"61","title":true,"ready":false,"document":true}]"#,
                b"invalid-row\n",
            ),
            (
                r#"[{"id":"61","title":false,"ready":true,"document":true}]"#,
                b"invalid-row\n",
            ),
            (
                r#"[{"id":"61","title":true,"ready":true,"document":false}]"#,
                b"invalid-row\n",
            ),
            (
                r#"[{"id":null,"title":true,"ready":true,"document":true}]"#,
                b"invalid-ids\n",
            ),
            (
                r#"[{"id":"61","title":true,"ready":true,"document":true},{"id":"61","title":true,"ready":true,"document":true}]"#,
                b"invalid-ids\n",
            ),
        ] {
            assert_eq!(read_decision(raw.as_bytes()), Some(expected));
        }
        for raw in [
            "{}",
            "[null]",
            "[",
            r#"[{"id":"61","title":true,"ready":true}]"#,
            r#"[{"id":"61","title":true,"ready":true,"ready":true,"document":true}]"#,
            r#"[{"id":"61","title":true,"ready":true,"document":true,"extra":0}]"#,
        ] {
            assert_eq!(read_decision(raw.as_bytes()), None);
        }
    }
}
