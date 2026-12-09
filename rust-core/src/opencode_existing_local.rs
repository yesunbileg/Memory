//! Existing ordinary OpenCode archive transaction, with explicit donor membership.
//! No source selection, empty-archive first import, provider scope or fallback authority.

use super::{NO, Request, graph_image, source_scope, sqlite_image};
use crate::import_writer::{
    DetachedImportError, Result, insert_conversation, insert_message_suffix, matched_conversation,
    matched_prefix, model_bytes, opencode_configured_local, opencode_json_decode,
    opencode_sqlite_decode, prepare_packet, require_no_alternate, storage, version,
};
use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::{Value, json};
use std::path::Path;

#[path = "opencode_directory_append.rs"]
mod directory_append;
#[path = "opencode_local_membership.rs"]
mod membership;

pub(super) fn bind_first(tx: &Transaction<'_>, key: &str, conversation: &str) -> Result<()> {
    membership::bind(tx, key, conversation)?;
    membership::admit(tx, key, conversation, true)?;
    Ok(())
}

/// The canonical, unbound local scope. A cached segment is not permission
/// to publish, adopt a source ID, rebuild a segment, or change its membership.
/// Only requests carrying an existing donor fingerprint may reach the cache.
pub(super) fn admit_scope(tx: &Transaction<'_>, allow_cache: bool) -> Result<()> {
    opencode_configured_local::verify_canonical_schema(tx)?;
    let unsafe_scope: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.settings WHERE key NOT IN
         ('receipt_key','archive_instance_id','tui_auto_sync','import_failures')
         OR (key='tui_auto_sync' AND value<>'false')
         OR (key='import_failures' AND value<>'[]'))
         OR NOT EXISTS(SELECT 1 FROM main.settings WHERE key='import_failures' AND value='[]')
         OR EXISTS(SELECT 1 FROM main.source_map)
         OR EXISTS(SELECT 1 FROM main.sync_jobs)
         OR EXISTS(SELECT 1 FROM main.source_receipts)
         OR EXISTS(SELECT 1 FROM main.registered_sources)
         OR EXISTS(SELECT 1 FROM main.outbound_revisions)
         OR EXISTS(SELECT 1 FROM main.legacy_job_snapshots)
         OR EXISTS(SELECT 1 FROM temp.sqlite_schema)
         OR (NOT ?1 AND (EXISTS(SELECT 1 FROM main.segments)
            OR EXISTS(SELECT 1 FROM main.segment_messages)
            OR EXISTS(SELECT 1 FROM main.segment_metadata)
            OR EXISTS(SELECT 1 FROM main.segment_parents)))",
            [allow_cache],
            |r| r.get(0),
        )
        .map_err(storage)?;
    if unsafe_scope {
        return Err(NO);
    }
    // Existing cache relations must be coherent. Do not infer ownership or
    // repair dangling local cache rows created with foreign keys disabled.
    if allow_cache {
        let dangling: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.segment_messages sm
                LEFT JOIN main.segments s ON s.id=sm.segment_id
                LEFT JOIN main.messages m ON m.id=sm.message_id
                WHERE s.id IS NULL OR m.id IS NULL OR typeof(sm.position)<>'integer' OR sm.position<0)
             OR EXISTS(SELECT 1 FROM main.segment_metadata sm
                LEFT JOIN main.segments s ON s.id=sm.segment_id
                LEFT JOIN main.conversations c ON c.id=sm.conversation_id
                WHERE s.id IS NULL OR c.id IS NULL)
             OR EXISTS(SELECT 1 FROM main.segment_parents p
                LEFT JOIN main.segments s ON s.id=p.segment_id
                LEFT JOIN main.segments parent ON parent.id=p.parent_id
                WHERE s.id IS NULL OR parent.id IS NULL)",
            [], |r| r.get(0),
        ).map_err(storage)?;
        if dangling {
            return Err(NO);
        }
    }
    Ok(())
}

/// Same dirty-cache receipt as Store.ingest_outcome for a changed existing
/// transcript. No membership insertion, rendering, revision or source-map
/// change here. SQLite's existing message/order indexes are maintained by
/// the suffix INSERT itself; the search reader still uses canonical rows.
fn dirty_open_index(tx: &Transaction<'_>, conversation: &str) -> Result<()> {
    tx.execute(
        "UPDATE main.segments SET content_hash='' WHERE state='open' AND id IN (
         SELECT sm.segment_id FROM main.segment_messages sm
         JOIN main.messages m ON m.id=sm.message_id WHERE m.conversation_id=?1)",
        [conversation],
    )
    .map_err(storage)?;
    Ok(())
}

fn decode_bound(request: &Request, expected: &(String, String)) -> Result<Vec<Value>> {
    if request.sqlite_donor {
        let (got, image) = sqlite_image(&request.source)?;
        if &got != expected {
            return Err(NO);
        }
        opencode_sqlite_decode::decode_sqlite_scope(&image, request.directory_id.is_some())
    } else {
        let mut captured = Vec::new();
        let got = graph_image(&request.source, |path, bytes| {
            captured.push((path.to_owned(), bytes));
            Ok(())
        })?;
        if &got != expected {
            return Err(NO);
        }
        opencode_json_decode::decode(&request.source, captured)
    }
}

/// Caller has already admitted a private ordinary WAL, archive identity,
/// offline state and source witness under BEGIN IMMEDIATE. This function owns
/// transaction completion; a failed commit or rollback is never a retry permit.
pub(super) fn apply_existing(
    tx: Transaction<'_>,
    request: &Request,
    expected: &(String, String),
    guard: impl Fn() -> Result<()>,
    witness: impl Fn(&Path) -> Result<(String, String)>,
    after_sql: impl FnOnce(),
) -> Result<Value> {
    let outcome = (|| {
        if request.configured_local.is_some() {
            return Err(NO);
        }
        // Never trust the caller to have checked the journal under this
        // reservation. Cached archives still require this donor's receipt.
        admit_scope(&tx, request.previous.is_some())?;
        let key = format!(
            "opencode:local:{}",
            source_scope(request)?.to_str().ok_or(NO)?
        );
        let saved: Option<String> = tx
            .query_row(
                "SELECT value FROM main.checkpoints WHERE key=?1 COLLATE BINARY",
                [&key],
                |r| r.get(0),
            )
            .optional()
            .map_err(storage)?;
        let repeat = saved.as_deref() == Some(request.fingerprint.as_str());
        if (!repeat && request.previous != saved)
            || (request.replay_only && !repeat)
            || (!request.replay_only && request.normalized.is_empty())
        {
            return Err(NO);
        }
        // Do not trust an independently supplied normalized packet to describe
        // the witnessed donor. Decode the same bounded, immutable captured bytes.
        let normalized = decode_bound(request, expected)?;
        if !request.normalized.is_empty() && request.normalized != normalized {
            return Err(NO);
        }
        let records = prepare_packet(&normalized)?;
        let [c] = records.as_slice() else {
            return Err(NO);
        };
        if c.platform != "opencode" || c.account != "local" || c.messages.is_empty() {
            return Err(NO);
        }
        let admit = |tx: &Transaction<'_>, saved: bool| {
            if request.directory_id.is_some() {
                directory_append::admit(tx, &key, &c.id, saved)
            } else {
                membership::admit(tx, &key, &c.id, saved)
            }
        };
        let admitted = admit(&tx, saved.is_some())?;
        require_no_alternate(&tx, &c.id)?;
        if admitted.new_donor {
            // No prior source or identity may be adopted by another donor.
            // The existing archive is already fully partitioned by receipts.
            let models = model_bytes(&c.models);
            if matched_conversation(&tx, c, &models)?.is_some() {
                return Err(NO);
            }
            insert_conversation(&tx, c, &models)?;
            insert_message_suffix(&tx, c, 0)?;
            tx.execute(
                "INSERT INTO main.checkpoints(key,value) VALUES(?1,?2)",
                params![key, request.fingerprint],
            )
            .map_err(storage)?;
            membership::bind(&tx, &key, &c.id)?;
            after_sql();
            admit(&tx, true)?;
            guard()?;
            if &witness(&request.source)? != expected {
                return Err(NO);
            }
            return Ok((
                false,
                json!({"version":1,"result":{
                "imported_conversations":1,"conversation_ids":[c.id],"unchanged":false,
                "sources_without_visible_messages":0,"failed_files":0,"file_failures":[]}}),
            ));
        }
        let messages = admitted.messages;
        if messages == 0
            || messages > c.messages.len()
            || (repeat && messages != c.messages.len())
            || (!repeat && messages == c.messages.len())
        {
            return Err(NO);
        }
        let prior = matched_conversation(&tx, c, &model_bytes(&c.models))?.ok_or(NO)?;
        if repeat && prior.clock_advanced {
            return Err(NO);
        }
        let mut old_record = normalized[0].clone();
        old_record["messages"]
            .as_array_mut()
            .ok_or(NO)?
            .truncate(messages);
        if prior.clock_advanced {
            old_record["updated_at"] = json!(prior.advanced_from.as_ref().ok_or(NO)?);
        }
        let old_packet = [old_record];
        let old_records = prepare_packet(&old_packet)?;
        let p = &old_records[0];
        let prefix = matched_prefix(&tx, p, false, None)?;
        if prefix.length != messages
            || !prefix.restore_versions.is_empty()
            || !prefix.advance_versions.is_empty()
            || admitted.versions
                != p.messages
                    .iter()
                    .filter(|m| version(p, m).is_some())
                    .count()
        {
            return Err(NO);
        }
        // The exact prefix check proves each stored row and version and the
        // membership check proves no unclassified source/alias receipts exist.
        // Validate every proposed version transition before modifying anything.
        let mut advances = Vec::new();
        for (old, new) in p.messages.iter().zip(&c.messages) {
            let before = version(p, old);
            let after = version(c, new);
            if before != after {
                let (Some(before), Some(after)) = (before, after) else {
                    return Err(NO);
                };
                if !prior.clock_advanced
                    || new.updated_at.is_some_and(|v| !v.is_empty())
                    || Some(before) != p.updated_at
                    || Some(after) != c.updated_at
                    || !matches!((crate::storage::aware_timestamp_micros(before),
                                  crate::storage::aware_timestamp_micros(after)),
                                 (Some(a), Some(b)) if b > a)
                {
                    return Err(NO);
                }
                advances.push((new.id.as_str(), before, after));
            }
        }
        if !repeat {
            let next = prior.revision.checked_add(1).ok_or(NO)?;
            // Same existing writer: suffix-only INSERT, including its dangling
            // version checkpoint guard. Existing message rows are never updated.
            insert_message_suffix(&tx, c, messages)?;
            for (id, before, after) in advances {
                if tx
                    .execute(
                        "UPDATE main.checkpoints SET value=?1 WHERE key=?2 AND value=?3",
                        params![after, format!("message-version:{id}"), before],
                    )
                    .map_err(storage)?
                    != 1
                {
                    return Err(NO);
                }
            }
            if tx.execute(
                "UPDATE main.conversations SET revision=?2,updated_at=?3 WHERE id=?1 AND revision=?4",
                params![c.id, next, c.updated_at, prior.revision],
            ).map_err(storage)? != 1 || tx.execute(
                "UPDATE main.checkpoints SET value=?1 WHERE key=?2 AND value=?3",
                params![request.fingerprint, key, saved.as_deref().ok_or(NO)?],
            ).map_err(storage)? != 1 {
                return Err(NO);
            }
            dirty_open_index(&tx, &c.id)?;
        }
        // A singleton legacy archive has no explicit membership receipt.
        // Bind only the selected donor after exact old-row/version validation.
        // A repeat can therefore commit this receipt without touching transcript rows.
        if admitted.needs_binding {
            membership::bind(&tx, &key, &c.id)?;
        }
        after_sql();
        admit(&tx, true)?;
        guard()?;
        if &witness(&request.source)? != expected {
            return Err(NO);
        }
        let ids = if repeat {
            Vec::new()
        } else {
            vec![c.id.clone()]
        };
        Ok((
            repeat && !admitted.needs_binding,
            json!({"version":1,"result":{
            "imported_conversations":usize::from(!repeat),"conversation_ids":ids,
            "unchanged":repeat,"sources_without_visible_messages":0,
            "failed_files":0,"file_failures":[]}}),
        ))
    })();
    match outcome {
        Ok((false, report)) => {
            tx.commit()
                .map_err(|_| DetachedImportError::CommitUnconfirmed)?;
            Ok(report)
        }
        Ok((true, report)) => {
            tx.rollback()
                .map_err(|_| DetachedImportError::CommitUnconfirmed)?;
            Ok(report)
        }
        Err(error) => {
            tx.rollback()
                .map_err(|_| DetachedImportError::CommitUnconfirmed)?;
            Err(error)
        }
    }
}

#[cfg(test)]
#[path = "opencode_existing_local_tests.rs"]
mod tests;
