use crate::docs::background::BACKGROUND_SESSION;
use crate::docs::error::{DocsWebError, ReconciliationObservation, Result};
use crate::docs::journal::{json_truthy, new_transaction_id};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const DOCS_SETTING: &str = "docs_web_session";
pub const LINK_OWNERSHIP_PREFIX: &str = "docs-link-ownership:";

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocsStatus {
    pub documents: i64,
    pub written_parts: i64,
    pub indexed_parts: i64,
    pub updating_segments: i64,
    pub unconfirmed_legacy_uploads: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocsRecoveryEntry {
    pub segment_id: String,
    pub part: i64,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drive_creation_title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub document_id: Option<String>,
    pub next_step: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reconciliation_observation: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocsRecoveryReport {
    pub docs_recovery: Vec<DocsRecoveryEntry>,
}

pub fn get_setting(conn: &Connection, key: &str) -> Result<Option<Value>> {
    let raw: Option<String> = conn
        .query_row("SELECT value FROM settings WHERE key=?1", [key], |r| {
            r.get(0)
        })
        .optional()?;
    match raw {
        Some(s) => Ok(serde_json::from_str(&s).ok()),
        None => Ok(None),
    }
}

pub fn docs_name(segment_id: &str, number: i64) -> String {
    format!("AI Memory {segment_id} part {}", number + 1)
}

pub fn drive_creation_name(
    conn: &mut Connection,
    segment_id: &str,
    number: i64,
    new_name: bool,
) -> Result<Option<String>> {
    let key = format!("docs-create-name:{segment_id}:{number}");
    if !new_name {
        let existing: Option<String> = conn
            .query_row("SELECT value FROM checkpoints WHERE key=?1", [&key], |r| {
                r.get(0)
            })
            .optional()?;
        if let Some(raw) = existing {
            if let Ok(title) = serde_json::from_str::<String>(&raw) {
                return Ok(Some(title));
            }
        }
    }
    let archive_id =
        get_setting(conn, "archive_instance_id")?.and_then(|v| v.as_str().map(str::to_owned));
    let Some(id) = archive_id.filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let prefix: String = id.chars().take(12).collect();
    let title = if new_name {
        let nonce = &new_transaction_id()[..8];
        format!(
            "AI Memory {prefix} {segment_id} part {} {nonce}",
            number + 1
        )
    } else {
        format!("AI Memory {prefix} {segment_id} part {}", number + 1)
    };
    let tx = conn.transaction()?;
    tx.execute(
        "INSERT OR REPLACE INTO checkpoints(key,value) VALUES(?1,?2)",
        (&key, serde_json::to_string(&title).unwrap_or_default()),
    )?;
    tx.commit()?;
    Ok(Some(title))
}

/// Stage the cutover while the existing NotebookLM sources remain available.
pub fn enable_web_docs(conn: &mut Connection, session: &str) -> Result<()> {
    if session != BACKGROUND_SESSION {
        return Err(DocsWebError::public_input("Invalid legacy Docs setting"));
    }
    let has_notebook = get_setting(conn, "notebook_id")?
        .and_then(|v| v.as_str().map(|s| !s.is_empty()))
        .unwrap_or(false);
    if !has_notebook {
        return Err(DocsWebError::public_input(
            "Bind the existing NotebookLM notebook before enabling Google Docs",
        ));
    }

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let configured = tx
        .query_row(
            "SELECT value FROM settings WHERE key=?1",
            [DOCS_SETTING],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .and_then(|s| serde_json::from_str::<Value>(&s).ok());

    if configured.as_ref().and_then(Value::as_str) == Some(BACKGROUND_SESSION) {
        tx.commit()?;
        return Ok(());
    }

    let uncertain: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM sync_jobs
             WHERE stage IN ('uploading','uncertain')
                OR (stage='superseded' AND failure_phase='google_docs_cutover'
                    AND new_source_id IS NULL)
                OR (stage IN ('pending','blocked') AND
                    (prior_source_ids IS NOT NULL OR new_source_id IS NOT NULL))
             LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if uncertain.is_some() {
        return Err(DocsWebError::public_input(
            "Reconcile the uncertain Markdown upload in the existing sync route \
             before enabling Google Docs. The original attempt is retained.",
        ));
    }

    let in_progress: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM sync_jobs
             WHERE stage IN ('registered','processing','ready','cleanup')
             LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if in_progress.is_some() {
        return Err(DocsWebError::public_input(
            "Finish in-progress Markdown jobs before switching publication",
        ));
    }

    let session_json = serde_json::to_string(BACKGROUND_SESSION).unwrap();
    if configured.is_some() {
        tx.execute(
            "UPDATE settings SET value=?1 WHERE key=?2",
            (&session_json, DOCS_SETTING),
        )?;
        tx.commit()?;
        return Ok(());
    }

    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS google_docs_parts (
            segment_id TEXT NOT NULL REFERENCES segments(id), part INTEGER NOT NULL,
            document_id TEXT UNIQUE, source_id TEXT UNIQUE,
            creating INTEGER NOT NULL DEFAULT 0, linking INTEGER NOT NULL DEFAULT 0,
            written_hash TEXT, indexed_hash TEXT,
            PRIMARY KEY(segment_id, part));
         CREATE TABLE IF NOT EXISTS google_docs_publications (
            segment_id TEXT PRIMARY KEY REFERENCES segments(id),
            ready_revision INTEGER, updating INTEGER NOT NULL DEFAULT 0,
            part_count INTEGER NOT NULL DEFAULT 0);
         UPDATE segments SET revision=revision+1 WHERE state!='retired'
            AND EXISTS (SELECT 1 FROM source_map sm WHERE sm.segment_id=segments.id)
            AND NOT EXISTS (SELECT 1 FROM sync_jobs j WHERE j.segment_id=segments.id
                AND j.stage='missing');",
    )?;
    tx.execute(
        "INSERT INTO settings VALUES(?1,?2)",
        (DOCS_SETTING, &session_json),
    )?;
    tx.commit()?;
    Ok(())
}

pub fn docs_status(conn: &Connection) -> Result<DocsStatus> {
    let (documents, written_parts, indexed_parts): (i64, i64, i64) = conn.query_row(
        "SELECT count(p.document_id),count(p.written_hash),
                count(CASE WHEN p.written_hash=p.indexed_hash THEN 1 END)
         FROM google_docs_parts p JOIN segments s ON s.id=p.segment_id
         WHERE s.state!='retired'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let updating_segments: i64 = conn.query_row(
        "SELECT count(*) FROM google_docs_publications WHERE updating=1",
        [],
        |r| r.get(0),
    )?;
    let unconfirmed_legacy_uploads: i64 = conn.query_row(
        "SELECT count(*) FROM sync_jobs WHERE failure_phase='google_docs_cutover'",
        [],
        |r| r.get(0),
    )?;
    Ok(DocsStatus {
        documents,
        written_parts,
        indexed_parts,
        updating_segments,
        unconfirmed_legacy_uploads,
    })
}

/// Explain interrupted operations without mutating local or provider state.
pub fn docs_recovery(conn: &Connection, segment_id: Option<&str>) -> Result<DocsRecoveryReport> {
    let mut entries = Vec::new();
    let configured = get_setting(conn, DOCS_SETTING)?;
    let is_truthy = configured.as_ref().is_some_and(json_truthy);
    if !is_truthy {
        return Ok(DocsRecoveryReport {
            docs_recovery: entries,
        });
    }

    let mut stmt = conn.prepare(
        "WITH recovery AS (
            SELECT p.segment_id,p.part,p.document_id,p.creating,p.linking,
                CASE
                  WHEN j.key IS NULL THEN NULL
                  WHEN NOT json_valid(j.value) THEN 'journal_unreadable'
                  WHEN json_type(j.value)!='object' OR json_type(j.value,'$.text') IS NOT 'text'
                      THEN 'journal_unreadable'
                  WHEN json_type(j.value,'$.pending') IS NOT NULL THEN
                      CASE WHEN json_type(j.value,'$.pending')='object'
                                AND json_type(j.value,'$.pending.id')='text'
                                AND json_type(j.value,'$.pending.text')='text'
                                AND json_type(j.value,'$.repair') IS NULL
                           THEN 'write_unconfirmed' ELSE 'journal_unreadable' END
                  WHEN json_type(j.value,'$.repair') IS NOT NULL THEN
                      CASE WHEN json_type(j.value,'$.repair')='true'
                           THEN 'repair_unconfirmed' ELSE 'journal_unreadable' END
                END AS journal_state,
                (SELECT j.failure_phase FROM sync_jobs j WHERE j.segment_id=p.segment_id
                 AND j.error='docs_web_reconciliation_required'
                 AND j.stage NOT IN ('done','superseded','missing')
                 ORDER BY j.id DESC LIMIT 1) AS last_reconciliation_observation
            FROM google_docs_parts p JOIN segments s ON s.id=p.segment_id
            LEFT JOIN checkpoints j ON j.key='docs-web:' || p.document_id
            WHERE s.state!='retired' AND (?1 IS NULL OR p.segment_id=?1)
        )
        SELECT segment_id,part,document_id,creating,linking,journal_state,last_reconciliation_observation
        FROM recovery WHERE creating=1 OR linking=1 OR journal_state IS NOT NULL
        ORDER BY segment_id,part",
    )?;

    let mut rows = stmt.query([segment_id])?;
    while let Some(row) = rows.next()? {
        let segment: String = row.get(0)?;
        let part: i64 = row.get(1)?;
        let document_id: Option<String> = row.get(2)?;
        let creating: i64 = row.get(3)?;
        let linking: i64 = row.get(4)?;
        let journal_state: Option<String> = row.get(5)?;
        let observation: Option<String> = row.get(6)?;

        if creating != 0 && document_id.as_deref().is_none_or(str::is_empty) {
            let name_raw: Option<String> = conn
                .query_row(
                    "SELECT value FROM checkpoints WHERE key=?1",
                    [format!("docs-create-name:{segment}:{part}")],
                    |r| r.get(0),
                )
                .optional()?;
            let title = match name_raw {
                Some(raw) if raw.len() <= 4096 => serde_json::from_str::<Option<String>>(&raw)
                    .map_err(|_| {
                        DocsWebError::new(crate::docs::error::DocsErrorCode::DocsWebUncertain)
                    })?,
                Some(_) => {
                    return Err(DocsWebError::new(
                        crate::docs::error::DocsErrorCode::DocsWebUncertain,
                    ));
                }
                None => get_setting(conn, "archive_instance_id")?
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .filter(|s| !s.is_empty())
                    .map(|id| {
                        let prefix: String = id.chars().take(12).collect();
                        format!("AI Memory {prefix} {segment} part {}", part + 1)
                    }),
            };
            entries.push(DocsRecoveryEntry {
                segment_id: segment,
                part: part + 1,
                state: "create_uncertain".to_owned(),
                drive_creation_title: title,
                document_id: None,
                next_step: NEXT_CREATE.to_owned(),
                reconciliation_observation: None,
            });
        } else if let Some(state) = journal_state {
            let next_step = if state == "journal_unreadable" {
                NEXT_BAD_JOURNAL
            } else {
                NEXT_WRITE
            };
            let obs = observation.filter(|s| {
                matches!(
                    s.as_str(),
                    "prior_revision" | "other_revision" | "read_unavailable" | "journal_changed"
                ) || s == ReconciliationObservation::ReadUnavailable.as_str()
            });
            entries.push(DocsRecoveryEntry {
                segment_id: segment,
                part: part + 1,
                state,
                drive_creation_title: None,
                document_id: None,
                next_step: next_step.to_owned(),
                reconciliation_observation: obs,
            });
        } else if creating != 0 {
            entries.push(DocsRecoveryEntry {
                segment_id: segment,
                part: part + 1,
                state: "title_unconfirmed".to_owned(),
                drive_creation_title: None,
                document_id,
                next_step: NEXT_TITLE.to_owned(),
                reconciliation_observation: None,
            });
        } else if linking != 0 {
            entries.push(DocsRecoveryEntry {
                segment_id: segment,
                part: part + 1,
                state: "link_uncertain".to_owned(),
                drive_creation_title: None,
                document_id,
                next_step: NEXT_LINK.to_owned(),
                reconciliation_observation: None,
            });
        }
    }

    Ok(DocsRecoveryReport {
        docs_recovery: entries,
    })
}

/// Return explicit Docs provenance, or protect a legacy Docs association.
pub fn docs_source_ownership(conn: &Connection, source_id: &str) -> Result<Option<String>> {
    let key = format!("{LINK_OWNERSHIP_PREFIX}{source_id}");
    if let Some(marker) = conn
        .query_row("SELECT value FROM checkpoints WHERE key=?1", [&key], |r| {
            r.get::<_, String>(0)
        })
        .optional()?
    {
        return Ok(Some(marker));
    }
    if get_setting(conn, DOCS_SETTING)?.is_some() {
        let exists: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM google_docs_parts WHERE source_id=?1",
                [source_id],
                |r| r.get(0),
            )
            .optional()?;
        if exists.is_some() {
            return Ok(Some("discovered".to_owned()));
        }
    }
    Ok(None)
}

/// A legacy or adopted association must stay protected after local detach.
pub fn retain_docs_link_protection(conn: &mut Connection, source_id: &str) -> Result<()> {
    if docs_source_ownership(conn, source_id)?.as_deref() == Some("discovered") {
        let key = format!("{LINK_OWNERSHIP_PREFIX}{source_id}");
        conn.execute(
            "INSERT OR IGNORE INTO checkpoints(key,value) VALUES(?1, 'discovered')",
            [&key],
        )?;
    }
    Ok(())
}
