//! Canonical, normalized local ingestion inside an already admitted WAL owner.
//! This is not a provider, collector ranking/reordering, or ownership API.
#![forbid(unsafe_code)]
use super::{
    DetachedBrowserReceipt, DetachedImportError as E, Result, model_bytes, storage, version,
    write_settings,
};
use crate::{
    import::{PreparedConversation, prepare_first_codex, prepare_normalized},
    storage::aware_timestamp_micros,
};
use rusqlite::{DatabaseName, OptionalExtension, Transaction, TransactionState, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
};

const NO: E = E::RequiresReconciliation;
const LIMIT: usize = 16 * 1024 * 1024;
fn digest(fields: &[Value]) -> String {
    let encoded = fields
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    format!("{:x}", Sha256::digest(format!("[{encoded}]").as_bytes()))
}
fn prepare(record: &Value) -> Result<PreparedConversation<'_>> {
    if record["platform"] == "codex" {
        prepare_first_codex(record).map_err(E::InvalidInput)
    } else {
        prepare_normalized(record).map_err(E::InvalidInput)
    }
}
fn alias_key(cid: &str, alias: &str) -> String {
    format!("message-alias:{}", digest(&[json!(cid), json!(alias)]))
}

// Validate original identities before resolution; never merge two messages in
// one snapshot, invent a correspondence, or overwrite a conflicting alias.
fn resolved_record(tx: &Transaction<'_>, raw: &Value) -> Result<Value> {
    let mut cleaned = raw.clone();
    if raw["platform"] != "codex" {
        prepare(&cleaned)?;
        return Ok(cleaned);
    }
    let messages = cleaned
        .get_mut("messages")
        .and_then(Value::as_array_mut)
        .ok_or(NO)?;
    for m in messages {
        let row = m.as_object_mut().ok_or(NO)?;
        if let Some(value) = row.remove("native_aliases") {
            if !value
                .as_array()
                .is_some_and(|a| a.iter().all(|v| v.as_str().is_some_and(|s| !s.is_empty())))
            {
                return Err(NO);
            }
        }
        if let Some(value) = row.remove("first_record_id") {
            if !value.as_str().is_some_and(|s| !s.is_empty()) {
                return Err(NO);
            }
        }
    }
    let cid = prepare(&cleaned)?.id;
    let mut statement = tx
        .prepare("SELECT native_id FROM main.messages WHERE conversation_id=?1")
        .map_err(storage)?;
    let known: BTreeSet<String> = statement
        .query_map([&cid], |r| r.get(0))
        .map_err(storage)?
        .collect::<rusqlite::Result<_>>()
        .map_err(storage)?;
    let mut resolved = BTreeSet::new();
    let mut claimed = BTreeMap::new();
    let mut assignments = BTreeMap::new();
    let raw_messages = raw["messages"].as_array().ok_or(NO)?;
    for (original, message) in raw_messages
        .iter()
        .zip(cleaned["messages"].as_array_mut().ok_or(NO)?)
    {
        let primary = original["native_id"].as_str().ok_or(NO)?;
        let mut aliases = BTreeSet::from([primary.to_owned()]);
        if let Some(values) = original.get("native_aliases").and_then(Value::as_array) {
            for value in values {
                aliases.insert(value.as_str().ok_or(NO)?.to_owned());
            }
        }
        let mut matches: BTreeSet<String> = aliases.intersection(&known).cloned().collect();
        let mut saved = BTreeMap::new();
        for alias in &aliases {
            let target: Option<String> = tx
                .query_row(
                    "SELECT value FROM main.checkpoints WHERE key=?1",
                    [alias_key(&cid, alias)],
                    |r| r.get(0),
                )
                .optional()
                .map_err(storage)?;
            if let Some(target) = target {
                // A dangling historical checkpoint is not proof of identity.
                if !known.contains(&target) {
                    return Err(NO);
                }
                matches.insert(target.clone());
                saved.insert(alias.clone(), target);
            }
        }
        let target = if known.contains(primary) {
            primary.to_owned()
        } else if matches.len() > 1 {
            return Err(NO);
        } else if let Some(target) = matches.into_iter().next() {
            target
        } else {
            original
                .get("first_record_id")
                .and_then(Value::as_str)
                .filter(|hint| aliases.contains(*hint))
                .unwrap_or(primary)
                .to_owned()
        };
        if !resolved.insert(target.clone()) {
            return Err(NO);
        }
        for alias in aliases {
            if (known.contains(&alias) && alias != target)
                || saved.get(&alias).is_some_and(|v| v != &target)
            {
                continue;
            }
            if claimed
                .insert(alias.clone(), target.clone())
                .is_some_and(|v| v != target)
            {
                return Err(NO);
            }
            if alias != target {
                assignments.insert(alias_key(&cid, &alias), target.clone());
            }
        }
        message["native_id"] = json!(target);
    }
    prepare(&cleaned)?;
    for (key, target) in assignments {
        tx.execute(
            "INSERT OR REPLACE INTO main.checkpoints(key,value) VALUES (?1,?2)",
            params![key, target],
        )
        .map_err(storage)?;
    }
    Ok(cleaned)
}

fn clock(value: Option<&str>) -> Option<&str> {
    value.filter(|v| !v.is_empty())
}
fn compare(a: Option<&str>, b: Option<&str>) -> Result<Option<Ordering>> {
    match (clock(a), clock(b)) {
        (Some(a), Some(b)) if a == b => Ok(Some(Ordering::Equal)),
        (Some(a), Some(b)) => Ok(Some(
            aware_timestamp_micros(a)
                .ok_or(NO)?
                .cmp(&aware_timestamp_micros(b).ok_or(NO)?),
        )),
        _ => Ok(None),
    }
}
struct Old {
    identity: (String, String, String),
    fields: [Option<String>; 5],
    models: String,
    revision: i64,
}
struct Previous {
    identity: (String, String),
    hash: String,
    timestamp: Option<String>,
    model: Option<String>,
    role: String,
    kind: String,
    text: String,
}
fn apply_one(tx: &Transaction<'_>, raw: &Value) -> Result<(bool, bool)> {
    let cleaned = resolved_record(tx, raw)?;
    let c = prepare(&cleaned)?;
    super::require_no_alternate(tx, &c.id)?;
    let capture = matches!(c.platform, "chatgpt" | "claude" | "gemini");
    let old = tx.query_row("SELECT platform,account,external_id,title,project,created_at,updated_at,source_url,models,revision FROM main.conversations WHERE id=?1", [&c.id], |r| Ok(Old {
        identity:(r.get(0)?,r.get(1)?,r.get(2)?),
        fields:[r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?,r.get(7)?],
        models:r.get(8)?,revision:r.get(9)?
    })).optional().map_err(storage)?;
    let incoming = [c.title, c.project, c.created_at, c.updated_at, c.source_url];
    let prior_update = old.as_ref().and_then(|o| o.fields[3].as_deref());
    let order = compare(c.updated_at, prior_update)?;
    let stale = clock(prior_update).is_some()
        && (clock(c.updated_at).is_none() || order == Some(Ordering::Less));
    let mut models = Vec::<String>::new();
    if let Some(o) = &old {
        if (
            o.identity.0.as_str(),
            o.identity.1.as_str(),
            o.identity.2.as_str(),
        ) != (c.platform, c.account, c.external_id)
            || o.revision < 1
        {
            return Err(NO);
        }
        models = serde_json::from_str(&o.models).map_err(|_| NO)?;
        // Tied capture snapshots require conflict retention, not an overwrite.
        if capture
            && order == Some(Ordering::Equal)
            && incoming.iter().enumerate().any(|(i, v)| {
                i != 3 && v.is_some() && o.fields[i].is_some() && *v != o.fields[i].as_deref()
            })
        {
            return Err(NO);
        }
    }
    let mut combined = Vec::new();
    for model in models
        .iter()
        .map(String::as_str)
        .chain(c.models.iter().copied())
    {
        if !combined.contains(&model) {
            combined.push(model);
        }
    }
    let models = model_bytes(&combined);
    let fields: [Option<&str>; 5] = std::array::from_fn(|i| {
        let prior = old.as_ref().and_then(|o| o.fields[i].as_deref());
        if stale || (old.is_some() && i == 3 && clock(incoming[i]).is_none()) {
            prior
        } else {
            incoming[i].or(prior)
        }
    });
    let mut changed = old
        .as_ref()
        .is_none_or(|o| o.models != models || o.fields.iter().map(|v| v.as_deref()).ne(fields));
    tx.execute("INSERT INTO main.conversations(id,external_id,platform,account,title,project,created_at,updated_at,source_url,models) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10) ON CONFLICT(id) DO UPDATE SET title=excluded.title,project=excluded.project,created_at=excluded.created_at,updated_at=excluded.updated_at,source_url=excluded.source_url,models=excluded.models", params![c.id,c.external_id,c.platform,c.account,fields[0],fields[1],fields[2],fields[3],fields[4],models]).map_err(storage)?;
    for m in &c.messages {
        let previous = tx.query_row("SELECT conversation_id,native_id,content_hash,timestamp,model,role,kind,text FROM main.messages WHERE id=?1", [&m.id], |r| Ok(Previous {
            identity:(r.get(0)?,r.get(1)?),hash:r.get(2)?,timestamp:r.get(3)?,model:r.get(4)?,role:r.get(5)?,kind:r.get(6)?,text:r.get(7)?
        })).optional().map_err(storage)?;
        if previous.as_ref().is_some_and(|p| {
            (p.identity.0.as_str(), p.identity.1.as_str()) != (c.id.as_str(), m.native_id)
        }) {
            return Err(NO);
        }
        let key = format!("message-version:{}", m.id);
        let saved: Option<String> = tx
            .query_row(
                "SELECT value FROM main.checkpoints WHERE key=?1",
                [&key],
                |r| r.get(0),
            )
            .optional()
            .map_err(storage)?;
        if previous.is_none() && saved.is_some() {
            return Err(NO);
        }
        let existing = saved
            .as_deref()
            .or(clock(prior_update))
            .or_else(|| previous.as_ref().and_then(|p| p.timestamp.as_deref()));
        let incoming_version = version(&c, m);
        let order = compare(incoming_version, existing)?;
        if let Some(p) = &previous {
            let tied_clock = clock(m.updated_at).or(clock(c.updated_at));
            if capture
                && compare(
                    tied_clock,
                    clock(saved.as_deref())
                        .or(clock(prior_update))
                        .or(clock(p.timestamp.as_deref())),
                )? == Some(Ordering::Equal)
                && (p.role.as_str(), p.kind.as_str(), p.text.as_str()) != (m.role, m.kind, m.text)
            {
                return Err(NO);
            }
            if clock(existing).is_some()
                && (incoming_version.is_none() || order == Some(Ordering::Less))
            {
                continue;
            }
        }
        let model = m
            .model
            .or_else(|| previous.as_ref().and_then(|p| p.model.as_deref()));
        let hash = if model == m.model {
            m.content_hash.clone()
        } else {
            digest(&[
                json!(m.sequence),
                json!(m.role),
                json!(m.kind),
                json!(m.text),
                json!(m.timestamp),
                json!(model),
            ])
        };
        if previous.as_ref().is_none_or(|p| p.hash != hash) {
            changed = true;
            tx.execute("INSERT INTO main.messages(id,conversation_id,native_id,sequence,role,kind,text,timestamp,model,content_hash) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10) ON CONFLICT(id) DO UPDATE SET sequence=excluded.sequence,role=excluded.role,kind=excluded.kind,text=excluded.text,timestamp=excluded.timestamp,model=excluded.model,content_hash=excluded.content_hash",params![m.id,c.id,m.native_id,m.sequence,m.role,m.kind,m.text,m.timestamp,model,hash]).map_err(storage)?;
            if previous.is_some() {
                tx.execute("UPDATE main.segments SET content_hash='' WHERE id IN (SELECT segment_id FROM main.segment_messages WHERE message_id=?1)",[&m.id]).map_err(storage)?;
            }
        }
        if let Some(value) = incoming_version {
            tx.execute(
                "INSERT OR REPLACE INTO main.checkpoints(key,value) VALUES (?1,?2)",
                params![key, value],
            )
            .map_err(storage)?;
        }
    }
    if changed {
        if let Some(o) = &old {
            tx.execute(
                "UPDATE main.conversations SET revision=?1 WHERE id=?2",
                params![o.revision.checked_add(1).ok_or(NO)?, c.id],
            )
            .map_err(storage)?;
            tx.execute("UPDATE main.segments SET content_hash='' WHERE state='open' AND id IN (SELECT sm.segment_id FROM main.segment_messages sm JOIN main.messages m ON m.id=sm.message_id WHERE m.conversation_id=?1)",[&c.id]).map_err(storage)?;
        }
    }
    Ok((old.is_none(), old.is_some() && changed))
}

/// Local row mutation for a previously authenticated normalized source packet.
/// The caller must own the archive lease, bind the filesystem identity and
/// source principal, and hold BEGIN IMMEDIATE. This helper cannot grant UID,
/// socket, remote publication or commit authority. It accepts default Store
/// ingestion only, not collector-specific ordering/ranking or capture ties.
/// Error rolls back the entire packet, including aliases, inside the caller's
/// transaction. A rollback error is unconfirmed and must never trigger retry.
pub fn apply_admitted_live_rows(
    tx: &Transaction<'_>,
    archive_instance: &str,
    rows: &[Value],
) -> Result<DetachedBrowserReceipt> {
    if tx.is_readonly(DatabaseName::Main).map_err(storage)?
        || tx
            .transaction_state(Some(DatabaseName::Main))
            .map_err(storage)?
            != TransactionState::Write
    {
        return Err(E::OwnerRequired);
    }
    write_settings(tx, "wal")?;
    super::opencode_configured_local::verify_canonical_schema(tx)?;
    if tx
        .query_row("SELECT EXISTS(SELECT 1 FROM temp.sqlite_schema)", [], |r| {
            r.get::<_, bool>(0)
        })
        .map_err(storage)?
    {
        return Err(E::UnsupportedState);
    }
    if archive_instance.len() != 32
        || !archive_instance
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(NO);
    }
    let identity: Option<String> = tx
        .query_row(
            "SELECT value FROM main.settings WHERE key='archive_instance_id'",
            [],
            |r| r.get(0),
        )
        .optional()
        .map_err(storage)?;
    if identity
        .as_deref()
        .and_then(|s| serde_json::from_str::<String>(s).ok())
        .as_deref()
        != Some(archive_instance)
    {
        return Err(NO);
    }
    if rows.len() > 100 || serde_json::to_vec(rows).map_err(|_| NO)?.len() > LIMIT {
        return Err(NO);
    }
    tx.execute_batch("SAVEPOINT memory_canonical_live_packet")
        .map_err(storage)?;
    let result = (|| {
        let mut receipt = DetachedBrowserReceipt {
            conversations: rows.len(),
            created: 0,
            updated: 0,
            unchanged: 0,
        };
        for row in rows {
            match apply_one(tx, row)? {
                (true, _) => receipt.created += 1,
                (false, true) => receipt.updated += 1,
                (false, false) => receipt.unchanged += 1,
            }
        }
        Ok(receipt)
    })();
    match result {
        Ok(receipt) => {
            tx.execute_batch("RELEASE memory_canonical_live_packet")
                .map_err(|_| E::CommitUnconfirmed)?;
            Ok(receipt)
        }
        Err(error) => {
            tx.execute_batch(
                "ROLLBACK TO memory_canonical_live_packet; RELEASE memory_canonical_live_packet",
            )
            .map_err(|_| E::CommitUnconfirmed)?;
            Err(error)
        }
    }
}

/// Pins the local binding while the isolated service owns its directory
/// lease. No provider login or remote identity is inferred from these values.
#[derive(PartialEq, Eq)]
pub(super) struct Scope {
    archive: String,
    binding: [u8; 32],
}
impl Scope {
    pub(super) fn capture(tx: &Transaction<'_>, archive: &str) -> Result<Self> {
        super::opencode_configured_local::verify_canonical_schema(tx)?;
        if archive.len() != 32
            || !archive
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(E::UnsupportedArchive);
        }
        let mut hash = Sha256::new();
        hash.update(b"memory-isolated-live-scope-v1\0");
        let mut stmt=tx.prepare("SELECT key, CASE WHEN typeof(value)='text' AND length(CAST(value AS BLOB))<=16384 THEN value END FROM main.settings ORDER BY key COLLATE BINARY LIMIT 257").map_err(storage)?;
        let mut rows = stmt.query([]).map_err(storage)?;
        let mut count = 0;
        let mut seen_archive = false;
        while let Some(row) = rows.next().map_err(storage)? {
            count += 1;
            let key: String = row.get(0).map_err(storage)?;
            let raw: Option<String> = row.get(1).map_err(storage)?;
            let raw = raw.ok_or(E::UnsupportedState)?;
            if count > 256 || key.len() > 1024 {
                return Err(E::UnsupportedState);
            }
            let value: Value = serde_json::from_str(&raw).map_err(|_| E::UnsupportedState)?;
            match key.as_str() {
                "archive_instance_id" => {
                    if value.as_str() != Some(archive) {
                        return Err(E::UnsupportedArchive);
                    }
                    seen_archive = true;
                }
                "tui_auto_sync" | "docs_web_session" | "cold_archive_plan" => {
                    if !matches!(value, Value::Null | Value::Bool(false)) {
                        return Err(E::UnsupportedState);
                    }
                }
                "notebook_id" => {
                    if !value.is_null()
                        && !value.as_str().is_some_and(|s| {
                            !s.is_empty()
                                && s.len() <= 128
                                && s.as_bytes()[0].is_ascii_alphanumeric()
                                && s.bytes()
                                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                        })
                    {
                        return Err(E::UnsupportedState);
                    }
                }
                "notebook_identity" if !value.is_null() && !value.is_object() => {
                    return Err(E::UnsupportedState);
                }
                "storage_path" | "notebook_login_profile"
                    if !value.is_null() && !value.is_string() =>
                {
                    return Err(E::UnsupportedState);
                }
                _ => {}
            }
            for bytes in [key.as_bytes(), raw.as_bytes()] {
                hash.update((bytes.len() as u64).to_be_bytes());
                hash.update(bytes);
            }
        }
        if !seen_archive {
            return Err(E::UnsupportedArchive);
        }
        Ok(Self {
            archive: archive.to_owned(),
            binding: hash.finalize().into(),
        })
    }
    pub(super) fn verify(&self, tx: &Transaction<'_>) -> Result<()> {
        if Self::capture(tx, &self.archive)? != *self {
            return Err(E::UnsupportedState);
        }
        Ok(())
    }
    pub(super) fn matches(&self, archive: &str) -> bool {
        self.archive == archive
    }
}
