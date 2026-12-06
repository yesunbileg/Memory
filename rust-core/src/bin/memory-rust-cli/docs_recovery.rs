//! Read-only recovery advice. Inspect only the admitted archive transaction.

use memory_rust_catalog::archive_status::{optional_setting, truthy};
use rusqlite::{OptionalExtension, Transaction};
use serde::Serialize;

const ERROR: &str = "native_docs_recovery_unavailable";
const NEXT_CREATE: &str = "Check the exact title in the bound Drive account. Sync adopts one matching Doc; \
    if Drive confirms no such Doc exists, you can create one blank Doc with that exact title \
    and then run sync. Do not create another copy if the outcome is still unclear.";
const NEXT_TITLE: &str =
    "Run sync to verify the existing document title, without creating another Doc.";
const NEXT_LINK: &str = "Check the exact Drive document in the bound NotebookLM notebook. If it is already linked, \
    run sync to verify that link. Only if you confirm that no link exists, attach this same Doc \
    once in NotebookLM and run sync; an adopted link is not eligible for automatic deletion.";
const NEXT_BAD_JOURNAL: &str = "Retain the local archive and existing Doc for review. \
    Do not recreate the document or clear its journal.";
const NEXT_WRITE: &str = "Run manual sync to check the existing Doc against the retained write. \
    The pending packet is never resent. If the saved target cannot be proved, \
    keep the Doc and journal; do not recreate, relink, or clear them.";
const MAX_ROWS: usize = 4096;

#[derive(Serialize)]
struct Report {
    docs_recovery: Vec<Row>,
}

#[derive(Serialize)]
struct Row {
    segment_id: String,
    part: i64,
    state: &'static str,
    #[serde(flatten)]
    target: Target,
    next_step: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    reconciliation_observation: Option<String>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Target {
    Creation {
        drive_creation_title: Option<String>,
    },
    Document {
        document_id: Option<String>,
    },
    NoId {},
}

pub(super) fn project(
    tx: &Transaction<'_>,
    segment_id: Option<&str>,
) -> Result<Vec<u8>, &'static str> {
    let mut report = Report {
        docs_recovery: Vec::new(),
    };
    if optional_setting(tx, "docs_web_session")
        .ok_or(ERROR)?
        .as_ref()
        .is_some_and(truthy)
    {
        let mut statement = tx
            .prepare(include_str!("docs_recovery.sql"))
            .map_err(|_| ERROR)?;
        let mut results = statement
            .query([segment_id, segment_id])
            .map_err(|_| ERROR)?;
        while let Some(row) = results.next().map_err(|_| ERROR)? {
            if report.docs_recovery.len() == MAX_ROWS {
                return Err(ERROR);
            }
            let segment: String = row.get(0).map_err(|_| ERROR)?;
            let part: i64 = row.get(1).map_err(|_| ERROR)?;
            let shown_part = part.checked_add(1).ok_or(ERROR)?;
            let doc: Option<String> = row.get(2).map_err(|_| ERROR)?;
            let creating: i64 = row.get(3).map_err(|_| ERROR)?;
            let linking: i64 = row.get(4).map_err(|_| ERROR)?;
            let journal: Option<String> = row.get(5).map_err(|_| ERROR)?;
            let observation: Option<String> = row.get(6).map_err(|_| ERROR)?;
            let segment_ok = !segment.is_empty() && segment.len() <= 512;
            let doc_ok = doc.as_ref().is_none_or(|text| text.len() <= 512);
            if !segment_ok || !doc_ok || part < 0 {
                return Err(ERROR);
            }
            let (state, target, next_step, reconciliation_observation) =
                if creating != 0 && doc.as_deref().is_none_or(str::is_empty) {
                    let saved = tx
                        .query_row(
                            "SELECT value FROM checkpoints WHERE key=?1",
                            [format!("docs-create-name:{segment}:{part}")],
                            |answer| answer.get::<_, String>(0),
                        )
                        .optional()
                        .map_err(|_| ERROR)?;
                    let drive_creation_title = match saved {
                        Some(value) if value.len() <= 4096 => {
                            serde_json::from_str::<Option<String>>(&value).map_err(|_| ERROR)?
                        }
                        Some(_) => return Err(ERROR),
                        None => match optional_setting(tx, "archive_instance_id").ok_or(ERROR)? {
                            Some(serde_json::Value::String(id)) if !id.is_empty() => {
                                let prefix: String = id.chars().take(12).collect();
                                Some(format!("AI Memory {prefix} {segment} part {shown_part}"))
                            }
                            value if !value.as_ref().is_some_and(truthy) => None,
                            _ => return Err(ERROR),
                        },
                    };
                    (
                        "create_uncertain",
                        Target::Creation {
                            drive_creation_title,
                        },
                        NEXT_CREATE,
                        None,
                    )
                } else if let Some(journal) = journal.as_deref() {
                    let (state, next_step) = match journal {
                        "journal_unreadable" => ("journal_unreadable", NEXT_BAD_JOURNAL),
                        "write_unconfirmed" => ("write_unconfirmed", NEXT_WRITE),
                        "repair_unconfirmed" => ("repair_unconfirmed", NEXT_WRITE),
                        _ => return Err(ERROR),
                    };
                    let observation = observation.filter(|s| {
                        matches!(
                            s.as_str(),
                            "prior_revision"
                                | "other_revision"
                                | "read_unavailable"
                                | "journal_changed"
                        )
                    });
                    (state, Target::NoId {}, next_step, observation)
                } else if creating != 0 {
                    (
                        "title_unconfirmed",
                        Target::Document { document_id: doc },
                        NEXT_TITLE,
                        None,
                    )
                } else if linking != 0 {
                    (
                        "link_uncertain",
                        Target::Document { document_id: doc },
                        NEXT_LINK,
                        None,
                    )
                } else {
                    return Err(ERROR);
                };
            report.docs_recovery.push(Row {
                segment_id: segment,
                part: shown_part,
                state,
                target,
                next_step,
                reconciliation_observation,
            });
        }
    }
    let mut output = serde_json::to_vec_pretty(&report).map_err(|_| ERROR)?;
    output.push(b'\n');
    Ok(output)
}
