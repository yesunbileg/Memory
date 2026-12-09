//! Metadata-only commit for a canonical direct child of an indexed export.
//! The ordinary importer owns selection and the unchanged rollout receipt.

use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{path::PathBuf, time::Duration};

use super::{
    DetachedImportError, Result,
    codex_first_rollout::{
        append_indexed, capture_indexed_rollout, check_archive_path, python_json,
        unbound_scoped_state,
    },
    lifecycle_codex_index::{self, IndexWitness},
    model_bytes, storage, write_settings,
};

const NO: DetachedImportError = DetachedImportError::RequiresReconciliation;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    kind: String,
    version: u8,
    archive: PathBuf,
    device: u64,
    inode: u64,
    archive_id: Option<String>,
    root: PathBuf,
    source: PathBuf,
    external_id: String,
    fingerprint: String,
    #[serde(default)]
    append_from: Option<String>,
    known_ids: String,
    title: String,
    model: String,
}

struct Plan {
    key: String,
    receipt: String,
    cid: String,
    ingest: bool,
    changed: bool,
    models: String,
    witness: IndexWitness,
    source: (String, String),
}

fn verify_archive_id(tx: &Transaction<'_>, r: &Request) -> Result<()> {
    let archive_id: Option<String> = tx
        .query_row(
            "SELECT value FROM main.settings WHERE key='archive_instance_id'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(storage)?;
    if archive_id != r.archive_id
        || archive_id.as_deref().is_some_and(|raw| {
            raw.strip_prefix('"')
                .and_then(|value| value.strip_suffix('"'))
                .is_none_or(|id| {
                    id.len() != 32
                        || !id
                            .bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                })
        })
    {
        return Err(NO);
    }
    Ok(())
}

fn verify_shape(r: &Request) -> Result<()> {
    if !matches!(
        (&*r.kind, &r.append_from),
        ("indexed-directory-refresh", None) | ("indexed-directory-append", Some(_))
    ) || r.version != 1
        || r.source.parent() != Some(r.root.as_path())
        || r.root.canonicalize().ok().as_deref() != Some(r.root.as_path())
        || r.source.ancestors().any(|p| {
            p.file_name().is_some_and(|s| {
                s.to_str().is_none_or(|n| {
                    n.starts_with('.') || matches!(n, "sessions" | "archived_sessions")
                })
            })
        })
        || r.title.is_empty()
        || r.model.is_empty()
        || serde_json::from_str::<Vec<String>>(&r.known_ids).map_err(|_| NO)?
            != [r.external_id.clone()]
    {
        return Err(NO);
    }
    Ok(())
}

fn plan(tx: &Transaction<'_>, r: &Request) -> Result<Plan> {
    unbound_scoped_state(tx, true)?;
    verify_shape(r)?;
    let file_key = format!(
        "codex:local:{}:{}",
        r.root.to_str().ok_or(NO)?,
        r.source.file_name().and_then(|n| n.to_str()).ok_or(NO)?
    );
    let meta_key = format!("codex-source-conversations:{file_key}");
    let current: (Option<String>, Option<String>) = tx
        .query_row(
            "SELECT (SELECT value FROM main.checkpoints WHERE key=?1),
                (SELECT value FROM main.checkpoints WHERE key=?2)",
            params![file_key, meta_key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(storage)?;
    if current.0.as_deref() != Some(r.fingerprint.as_str())
        || current.1.as_deref() != Some(r.known_ids.as_str())
    {
        return Err(NO);
    }
    let (source, _) = capture_indexed_rollout(r.source.clone())?;
    if source.0 != r.fingerprint {
        return Err(NO);
    }
    let witness = lifecycle_codex_index::witness(&r.root, &r.external_id)?;
    if !witness.matches_refresh(&r.title, &r.model) {
        return Err(NO);
    }
    let key = format!("codex-index:{file_key}:{}", r.external_id);
    let receipt = python_json(&json!({"model": r.model, "title": r.title}), false)?;
    let saved: Option<String> = tx
        .query_row(
            "SELECT value FROM main.checkpoints WHERE key=?1",
            [&key],
            |row| row.get(0),
        )
        .optional()
        .map_err(storage)?;
    // Let the ordinary unchanged path handle already equal receipts, missing
    // conversations, or noncanonical history without modifying anything.
    if saved.as_deref() == Some(receipt.as_str()) {
        return Err(NO);
    }
    let row: (String, Option<String>, String) = tx
        .query_row(
            "SELECT id,title,models FROM main.conversations
          WHERE platform='codex' AND account='local' AND external_id=?1",
            [&r.external_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(storage)?
        .ok_or(NO)?;
    let record = json!({"platform":"codex", "account":"local", "external_id":r.external_id,
        "models":[], "messages":[]});
    let prepared = crate::import::prepare_first_codex(&record).map_err(|_| NO)?;
    if prepared.id != row.0 {
        return Err(NO);
    }
    let old: Vec<String> = serde_json::from_str(&row.2).map_err(|_| NO)?;
    let old_refs: Vec<&str> = old.iter().map(String::as_str).collect();
    if model_bytes(&old_refs) != row.2 {
        return Err(NO);
    }
    let ingest =
        saved.is_some() || row.1.as_deref() != Some(r.title.as_str()) || !old.contains(&r.model);
    let mut combined = Vec::new();
    for model in old_refs.into_iter().chain([r.model.as_str()]) {
        if !combined.contains(&model) {
            combined.push(model);
        }
    }
    let models = model_bytes(&combined);
    let changed = ingest && (row.1.as_deref() != Some(r.title.as_str()) || models != row.2);
    Ok(Plan {
        key,
        receipt,
        cid: row.0,
        ingest,
        changed,
        models,
        witness,
        source,
    })
}

/// The dispatcher supplied an earlier snapshot witness, not authority to
/// append. Read and normalize the selected source locally, then let the
/// exact existing suffix writer prove its complete prior archive prefix.
fn try_append(
    tx: &Transaction<'_>,
    r: &Request,
) -> Result<(Value, IndexWitness, (String, String))> {
    unbound_scoped_state(tx, true)?;
    verify_shape(r)?;
    let old = r.append_from.as_deref().ok_or(NO)?;
    let file_key = format!(
        "codex:local:{}:{}",
        r.root.to_str().ok_or(NO)?,
        r.source.file_name().and_then(|n| n.to_str()).ok_or(NO)?
    );
    let metadata_key = format!("codex-source-conversations:{file_key}");
    let saved: Option<String> = tx
        .query_row(
            "SELECT value FROM main.checkpoints WHERE key=?1",
            [&metadata_key],
            |row| row.get(0),
        )
        .optional()
        .map_err(storage)?;
    if saved.as_deref() != Some(r.known_ids.as_str()) {
        return Err(NO);
    }
    let (source, bytes) = capture_indexed_rollout(r.source.clone())?;
    if source.0 != r.fingerprint {
        return Err(NO);
    }
    // Optional unsupported index schemas/WAL remain portable before any
    // writes. The caller rechecks its source and index observations.
    let witness = lifecycle_codex_index::witness(&r.root, &r.external_id).map_err(|_| NO)?;
    if !witness.matches_refresh(&r.title, &r.model) {
        return Err(NO);
    }
    let mut records = super::codex_rollout_decode::decode(&bytes)?;
    if records.len() != 1 || records[0]["external_id"].as_str() != Some(r.external_id.as_str()) {
        return Err(NO);
    }
    witness.enrich(&mut records[0])?;
    let receipt = python_json(&json!({"model": r.model, "title": r.title}), false)?;
    let report = append_indexed(
        tx,
        &file_key,
        &metadata_key,
        old,
        &source.0,
        &records,
        &receipt,
    )?;
    // The existing receipt has just been proved byte-identical to the current
    // index; retain it under the same transaction as the newer rollout stamp.
    Ok((report, witness, source))
}

pub(super) fn run(r: Request) -> Result<Value> {
    let check = || check_archive_path(&r.archive, (r.device, r.inode));
    check()?;
    let mut db = Connection::open_with_flags(
        &r.archive,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(storage)?;
    db.busy_timeout(Duration::from_millis(250))
        .map_err(storage)?;
    db.execute_batch("PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL;")
        .map_err(storage)?;
    write_settings(&db, "wal")?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(storage)?;
    verify_archive_id(&tx, &r)?;
    if r.append_from.is_some() {
        let (report, witness, source) = match try_append(&tx, &r) {
            Ok(result) => result,
            Err(error) => {
                tx.rollback().map_err(storage)?;
                db.close().map_err(|_| NO)?;
                check()?;
                if error != NO {
                    return Err(error);
                }
                return Ok(json!({"version":1,"indexed_append":"portable"}));
            }
        };
        if capture_indexed_rollout(r.source.clone())?.0 != source
            || lifecycle_codex_index::witness(&r.root, &r.external_id)? != witness
        {
            return Err(NO);
        }
        unbound_scoped_state(&tx, false)?;
        verify_archive_id(&tx, &r)?;
        check()?;
        tx.commit()
            .map_err(|_| DetachedImportError::CommitUnconfirmed)?;
        db.close()
            .map_err(|_| DetachedImportError::CommitUnconfirmed)?;
        check().map_err(|_| DetachedImportError::CommitUnconfirmed)?;
        return Ok(json!({"version":1,"indexed_append":"complete","result":report}));
    }
    let p = match plan(&tx, &r) {
        Ok(p) => p,
        // No mutation has been attempted. A positive rollback acknowledgement
        // is required before granting compatibility authority.
        Err(_) => {
            tx.rollback().map_err(storage)?;
            db.close().map_err(|_| NO)?;
            check()?;
            return Ok(json!({"version":1,"indexed_refresh":"portable"}));
        }
    };
    check()?;
    if p.changed {
        // Store.ingest with zero messages retains all date/project/source fields,
        // rank/version receipts and message content hashes. Only open segment
        // cache hashes are invalidated; closed revisions are immutable.
        if tx
            .execute(
                "UPDATE main.conversations SET title=?1,models=?2,revision=revision+1 WHERE id=?3",
                params![r.title, p.models, p.cid],
            )
            .map_err(storage)?
            != 1
        {
            return Err(NO);
        }
        tx.execute("UPDATE main.segments SET content_hash='' WHERE state='open' AND id IN (
            SELECT sm.segment_id FROM main.segment_messages sm JOIN main.messages m ON m.id=sm.message_id
            WHERE m.conversation_id=?1)", [&p.cid]).map_err(storage)?;
    }
    tx.execute(
        "INSERT OR REPLACE INTO main.checkpoints(key,value) VALUES(?1,?2)",
        params![p.key, p.receipt],
    )
    .map_err(storage)?;
    // The selected physical rollout and highest closed sidecar must still be
    // exactly the witnessed inputs. No retry or second writer after this point.
    if capture_indexed_rollout(r.source.clone())?.0 != p.source
        || lifecycle_codex_index::witness(&r.root, &r.external_id)? != p.witness
    {
        return Err(NO);
    }
    unbound_scoped_state(&tx, false)?;
    verify_archive_id(&tx, &r)?;
    check()?;
    tx.commit()
        .map_err(|_| DetachedImportError::CommitUnconfirmed)?;
    db.close()
        .map_err(|_| DetachedImportError::CommitUnconfirmed)?;
    check().map_err(|_| DetachedImportError::CommitUnconfirmed)?;
    Ok(json!({"version":1,"indexed_refresh":"complete",
        "conversation_id":p.ingest.then_some(p.cid)}))
}
