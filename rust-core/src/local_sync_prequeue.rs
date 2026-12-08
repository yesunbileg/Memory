//! One ordinary first-pending snapshot from an already built revision.
//!
//! The caller owns the authenticated archive lease, pinned WAL/filesystem
//! state and outer transaction. No provider handles exist in this module.
//! A successful return is still only pending local evidence: only the existing
//! post-commit immutable job selector may establish the next authority.
use std::{cell::Cell, collections::BTreeMap, ops::Range};

use rusqlite::{
    Connection, DatabaseName, OptionalExtension, Transaction, TransactionState, params,
};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{
    archive_status::optional_setting,
    local_archive_build,
    render::{
        self, CompactClock, ConversationMeta, MaskedText, OracleFailure, OutboundMessage,
        OutboundSchema, OutboundSegment,
    },
    valid_archive,
};

const BASE: &str = include_str!("../../src/ai_memory/archive-schema-v1.sql");
const REVISIONS: &str = include_str!("../../src/ai_memory/archive-schema-revisions.sql");
const MAX_BYTES: usize = 2 * 1024 * 1024;
const MAX_WORDS: usize = 500_000;

/// Mirrors the application outbound policy. This legacy native renderer
/// understands only masked policy 3; it must not claim current publications.
#[doc(hidden)]
pub const CURRENT_OUTBOUND_POLICY: i64 = 4;

#[doc(hidden)]
pub const fn supports_current_publication() -> bool {
    CURRENT_OUTBOUND_POLICY == 3
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Owner,
    Archive,
    Policy,
    FileStage,
}

// Implement with the pinned installed local authority. A partial detector or
// a success status without a correlated whole-document receipt is not enough.
// Implementations must not keep or transmit text outside the private oracle.
pub trait Policy3 {
    fn spans(&mut self, text: &str) -> Result<Vec<Range<usize>>, OracleFailure>;
    fn finds_secret(&mut self, text: &str) -> Result<bool, OracleFailure>;
    fn compact_clock(
        &mut self,
        timestamp: Option<&str>,
    ) -> Result<Option<CompactClock>, OracleFailure>;
    fn verify_outbound(&mut self, text: &str) -> Result<Receipt, OracleFailure>;
}

/// Attempt the conservative complete native subset before any queue or
/// filesystem effects. A policy refusal from this adapter is not a verdict.
#[doc(hidden)]
pub struct NativeDraftPolicy {
    clock: crate::local_archive_build::compact_clock::PinnedCompactClock,
}

impl NativeDraftPolicy {
    pub fn open() -> Option<Self> {
        Some(Self {
            clock: crate::local_archive_build::compact_clock::PinnedCompactClock::open()?,
        })
    }
}

impl Policy3 for NativeDraftPolicy {
    fn spans(&mut self, value: &str) -> Result<Vec<Range<usize>>, OracleFailure> {
        if crate::detector::outbound_negative::clear_field(value) {
            Ok(Vec::new())
        } else {
            Err(OracleFailure)
        }
    }

    fn finds_secret(&mut self, value: &str) -> Result<bool, OracleFailure> {
        self.spans(value).map(|_| false)
    }

    fn compact_clock(
        &mut self,
        timestamp: Option<&str>,
    ) -> Result<Option<CompactClock>, OracleFailure> {
        self.clock.compact_clock(timestamp).ok_or(OracleFailure)
    }

    fn verify_outbound(&mut self, value: &str) -> Result<Receipt, OracleFailure> {
        if !crate::detector::outbound_negative::clear(value) {
            return Err(OracleFailure);
        }
        Ok(Receipt {
            snapshot_sha256: sha(value),
            byte_length: value.len(),
        })
    }
}

pub struct Receipt {
    pub snapshot_sha256: String,
    pub byte_length: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Pending {
    pub replacement: Option<crate::first_publication_baseline::ReplacementPrior>,
    pub prior: Option<crate::first_publication_baseline::MappedPrior>,
    pub job_id: i64,
    pub segment: String,
    pub revision: i64,
    pub title: String,
    pub sha256: String,
}

fn sha(raw: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(raw))
}

fn hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn schema(db: &Connection) -> Result<Vec<(String, String, String, Option<String>)>, Error> {
    let mut query = db
        .prepare(
            "SELECT type,name,tbl_name,CASE WHEN length(sql)<=16384 THEN sql END
        FROM main.sqlite_schema ORDER BY type COLLATE BINARY,name COLLATE BINARY LIMIT 100",
        )
        .map_err(|_| Error::Archive)?;
    query
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .map_err(|_| Error::Archive)?
        .collect::<rusqlite::Result<_>>()
        .map_err(|_| Error::Archive)
}

struct Witness {
    replacement: Option<crate::first_publication_baseline::UnapprovedReplacement>,
    prior: Option<crate::first_publication_baseline::MappedPrior>,
    segment: String,
    revision: i64,
    original: String,
    created: String,
}

/// Private handoff selects either exact frozen state or exact unbuilt inputs.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum Target {
    Built {
        segment: String,
        revision: i64,
        original_hash: String,
    },
    Unbuilt {
        input: String,
    },
    PriorAppend {
        input: String,
        old_title: String,
        old_sha256: String,
    },
}

/// Exact ordered settings witness used across the sealed launcher handoff.
pub fn scope_digest(tx: &Transaction<'_>) -> rusqlite::Result<Option<String>> {
    let mut statement = tx.prepare(
        "SELECT key,value FROM main.settings WHERE key IN
         ('archive_instance_id','notebook_id','notebook_identity','notebook_login_profile',
          'storage_path','docs_web_session','tui_auto_sync','cold_archive_plan','receipt_key',
          'cold_archive_enabled','notebook_source_names','sync_preflight_errors')
         ORDER BY key COLLATE BINARY",
    )?;
    let mut rows = statement.query([])?;
    let mut hash = Sha256::new();
    while let Some(row) = rows.next()? {
        let key: String = row.get(0)?;
        let raw: String = row.get(1)?;
        if raw.len() > 65_536 || raw.contains('\0') || serde_json::from_str::<Value>(&raw).is_err()
        {
            return Ok(None);
        }
        hash.update((key.len() as u64).to_be_bytes());
        hash.update(key.as_bytes());
        hash.update((raw.len() as u64).to_be_bytes());
        hash.update(raw.as_bytes());
    }
    Ok(Some(format!("{:x}", hash.finalize())))
}

fn select(tx: &Transaction<'_>) -> Result<Option<Witness>, Error> {
    if tx.transaction_state(Some(DatabaseName::Main)).ok() != Some(TransactionState::Write) {
        return Err(Error::Owner);
    }
    valid_archive(tx).map_err(|_| Error::Archive)?;
    let reference = Connection::open_in_memory().map_err(|_| Error::Archive)?;
    reference.execute_batch(BASE).map_err(|_| Error::Archive)?;
    reference
        .execute_batch(REVISIONS)
        .map_err(|_| Error::Archive)?;
    if schema(tx)? != schema(&reference)? {
        return Ok(None);
    }
    let contaminated: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM temp.sqlite_schema)
         OR NOT EXISTS(SELECT 1 FROM main.settings WHERE key='notebook_id' AND json_valid(value))
         OR EXISTS(SELECT 1 FROM main.settings WHERE
                key IN ('docs_web_session','cold_archive_plan','cold_archive_enabled','notebook_source_names')
             OR (key='sync_preflight_errors' AND value!='[]')
             OR (key='tui_auto_sync' AND value NOT IN ('null','false')))",
        [], |r| r.get(0),
    ).map_err(|_| Error::Archive)?;
    if contaminated {
        return Ok(None);
    }
    let notebook = optional_setting(tx, "notebook_id").ok_or(Error::Archive)?;
    let instance = optional_setting(tx, "archive_instance_id").ok_or(Error::Archive)?;
    let storage = optional_setting(tx, "storage_path").ok_or(Error::Archive)?;
    if !notebook.as_ref().and_then(Value::as_str).is_some_and(|s| {
        (1..=128).contains(&s.len())
            && s.as_bytes()[0].is_ascii_alphanumeric()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    }) || !instance
        .as_ref()
        .and_then(Value::as_str)
        .is_some_and(|s| hex(s, 32))
        || !storage
            .as_ref()
            .and_then(Value::as_str)
            .is_some_and(|s| s.starts_with('/') && s.len() <= 4096 && !s.contains('\0'))
    {
        return Ok(None);
    }
    let row = tx
        .query_row(
            "SELECT s.id,s.revision,s.content_hash,s.created_at FROM main.segments s
         WHERE s.state IN ('open','sealed') AND s.revision>0
           AND NOT EXISTS(SELECT 1 FROM main.sync_jobs j WHERE j.segment_id=s.id AND j.revision=s.revision)
           AND NOT EXISTS(SELECT 1 FROM main.outbound_revisions o WHERE o.segment_id=s.id AND o.revision=s.revision)
           AND NOT EXISTS(SELECT 1 FROM main.legacy_job_snapshots)
           AND NOT EXISTS(SELECT 1 FROM main.segment_parents)
           AND EXISTS(SELECT 1 FROM main.segment_messages sm WHERE sm.segment_id=s.id)
           AND NOT EXISTS(SELECT 1 FROM main.messages msg
                 LEFT JOIN main.conversations c ON c.id=msg.conversation_id
                 WHERE c.id IS NULL OR (c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:')
                   OR NOT EXISTS(SELECT 1 FROM main.segment_messages sm
                               JOIN main.segment_metadata f ON f.segment_id=sm.segment_id
                                     AND f.conversation_id=msg.conversation_id
                                WHERE sm.message_id=msg.id))
           AND NOT EXISTS(SELECT 1 FROM main.checkpoints cp WHERE NOT EXISTS(
                 SELECT 1 FROM main.messages m WHERE cp.key='message-version:' || m.id))",
            [],
            |r| {
                Ok(Witness {
                    segment: r.get(0)?,
                    revision: r.get(1)?,
                    original: r.get(2)?,
                    prior: None,
                    replacement: None,
                    created: r.get(3)?,
                })
            },
        )
        .optional()
        .map_err(|_| Error::Archive)?;
    let Some(mut row) = row else { return Ok(None) };
    if !row
        .segment
        .strip_prefix("SEG-")
        .is_some_and(|s| (3..=18).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()))
        || !hex(&row.original, 64)
    {
        return Ok(None);
    }
    let mut check = tx
        .prepare("PRAGMA main.foreign_key_check")
        .map_err(|_| Error::Archive)?;
    if check
        .query([])
        .map_err(|_| Error::Archive)?
        .next()
        .map_err(|_| Error::Archive)?
        .is_some()
    {
        return Ok(None);
    }
    if local_archive_build::original_digest(tx, &row.segment, &row.created).as_deref()
        != Some(&row.original)
    {
        return Ok(None);
    }
    use crate::first_publication_baseline::{
        read_unapproved_baseline, read_unapproved_replacement,
    };
    match read_unapproved_baseline(tx, &row.segment) {
        Some(prior) => row.prior = prior,
        None => {
            let Some(old) = read_unapproved_replacement(tx, &row.segment) else {
                return Ok(None);
            };
            row.replacement = Some(old);
        }
    }
    Ok(Some(row))
}

fn checked_spans(
    policy: &mut impl Policy3,
    text: &str,
) -> Result<Vec<Range<usize>>, OracleFailure> {
    let spans = policy.spans(text)?;
    let mut current = 0;
    let mut chars = text.chars();
    for (index, span) in spans.iter().enumerate() {
        if span.start < current || span.start >= span.end || (index != 0 && span.start == current) {
            return Err(OracleFailure);
        }
        if chars.by_ref().take(span.start - current).count() != span.start - current {
            return Err(OracleFailure);
        }
        let mut replaced = 0;
        for ch in chars.by_ref().take(span.end - span.start) {
            if matches!(ch, '*' | '\r' | '\n') {
                return Err(OracleFailure);
            }
            replaced += 1;
        }
        if replaced != span.end - span.start {
            return Err(OracleFailure);
        }
        current = span.end;
    }
    Ok(spans)
}

fn text(policy: &mut impl Policy3, value: &str) -> Result<MaskedText, Error> {
    // render::mask_for_upload deliberately substitutes *** when its oracle
    // fails. Distinguish a canonical redaction from a lost/malformed oracle.
    let fault = Cell::new(false);
    let policy = std::cell::RefCell::new(policy);
    let value = render::mask_for_upload(
        value,
        |s| checked_spans(&mut **policy.borrow_mut(), s).inspect_err(|_| fault.set(true)),
        |s| {
            policy
                .borrow_mut()
                .finds_secret(s)
                .inspect_err(|_| fault.set(true))
        },
    );
    if fault.get() {
        Err(Error::Policy)
    } else {
        Ok(value)
    }
}

fn heading(
    policy: &mut impl Policy3,
    role: &str,
    platform: &str,
    kind: &str,
    timestamp: Option<&str>,
) -> Result<MaskedText, Error> {
    let clock = policy.compact_clock(timestamp).map_err(|_| Error::Policy)?;
    let fault = Cell::new(false);
    let policy = std::cell::RefCell::new(policy);
    let value = render::compact_message_heading(
        role,
        platform,
        kind,
        clock,
        |s| checked_spans(&mut **policy.borrow_mut(), s).inspect_err(|_| fault.set(true)),
        |s| {
            policy
                .borrow_mut()
                .finds_secret(s)
                .inspect_err(|_| fault.set(true))
        },
    )
    .map_err(|_| Error::Policy)?;
    if fault.get() {
        Err(Error::Policy)
    } else {
        Ok(value)
    }
}

fn optional(
    policy: &mut impl Policy3,
    data: &Value,
    key: &str,
) -> Result<Option<MaskedText>, Error> {
    data.get(key)
        .and_then(Value::as_str)
        .map(|s| text(policy, s))
        .transpose()
}

fn render(tx: &Transaction<'_>, row: &Witness, policy: &mut impl Policy3) -> Result<String, Error> {
    let receipt =
        local_archive_build::receipt(tx, &row.segment, row.revision).ok_or(Error::Archive)?;
    let mut source = tx
        .prepare(
            "SELECT m.conversation_id,m.sequence,m.role,m.kind,m.timestamp,m.text
         FROM main.segment_messages sm JOIN main.messages m ON m.id=sm.message_id
         WHERE sm.segment_id=? ORDER BY sm.position LIMIT 257",
        )
        .map_err(|_| Error::Archive)?;
    let mut rows = source.query([&row.segment]).map_err(|_| Error::Archive)?;
    let mut metadata = BTreeMap::<String, (ConversationMeta, String)>::new();
    let mut messages = Vec::new();
    let mut total = 0usize;
    while let Some(m) = rows.next().map_err(|_| Error::Archive)? {
        let chat: String = m.get(0).map_err(|_| Error::Archive)?;
        let sequence: u64 = m.get(1).map_err(|_| Error::Archive)?;
        let role: String = m.get(2).map_err(|_| Error::Archive)?;
        let kind: String = m.get(3).map_err(|_| Error::Archive)?;
        let timestamp: Option<String> = m.get(4).map_err(|_| Error::Archive)?;
        let body: String = m.get(5).map_err(|_| Error::Archive)?;
        total = total.saturating_add(body.len());
        if messages.len() >= 256 || total > MAX_BYTES || sequence == 0 {
            return Err(Error::Policy);
        }
        if !metadata.contains_key(&chat) {
            let data =
                local_archive_build::metadata(tx, &row.segment, &chat).ok_or(Error::Archive)?;
            let models = data["models"]
                .as_array()
                .ok_or(Error::Archive)?
                .iter()
                .map(|v| text(policy, v.as_str().ok_or(Error::Archive)?))
                .collect::<Result<_, _>>()?;
            let platform = data["platform"].as_str().unwrap_or("").to_owned();
            let meta = ConversationMeta {
                id: chat.clone(),
                platform: optional(policy, &data, "platform")?,
                title: optional(policy, &data, "title")?,
                models,
                created_at: optional(policy, &data, "created_at")?,
                updated_at: optional(policy, &data, "updated_at")?,
            };
            metadata.insert(chat.clone(), (meta, platform));
        }
        let platform = &metadata.get(&chat).ok_or(Error::Archive)?.1;
        messages.push(OutboundMessage {
            heading: heading(policy, &role, platform, &kind, timestamp.as_deref())?,
            body: text(policy, &body)?,
            sequence,
            conversation_id: chat,
        });
    }
    if messages.is_empty() {
        return Err(Error::Archive);
    }
    render::render_outbound(&OutboundSegment {
        schema: OutboundSchema::V2,
        segment_id: row.segment.clone(),
        receipt,
        max_bytes: MAX_BYTES,
        metadata: metadata.into_values().map(|(meta, _)| meta).collect(),
        messages,
    })
    .map_err(|_| Error::Policy)
}

/// Queue one already-built ordinary first job. This makes no provider call.
/// `stage_exact` must use the caller's authenticated private sync directory,
/// accept only identical existing bytes or no-clobber write+fsync, and never
/// overwrite/delete an existing file. An error requires outer rollback; a
/// matching immutable staged file may remain and is not dispatch authority.
///
/// `Ok(None)` is strictly before any effects. The caller must not publish from
/// this function or after an unknown outer commit. Preserve the existing
/// exact-selector handoff on the same cooperative archive lease.
pub fn enqueue_one(
    tx: &mut Transaction<'_>,
    policy: &mut impl Policy3,
    stage_exact: impl FnOnce(&str, &[u8]) -> Result<(), Error>,
) -> Result<Option<Pending>, Error> {
    let Some(row) = select(tx)? else {
        return Ok(None);
    };
    let text = render(tx, &row, policy)?;
    if text.len() > MAX_BYTES || render::python_word_count(&text) > MAX_WORDS {
        return Err(Error::Policy);
    }
    let digest = sha(&text);
    let receipt = policy.verify_outbound(&text).map_err(|_| Error::Policy)?;
    if receipt.byte_length != text.len() || receipt.snapshot_sha256 != digest {
        return Err(Error::Policy);
    }
    let title = format!("{}-r{}-{}.md", row.segment, row.revision, &digest[..16]);
    let scope = tx.savepoint().map_err(|_| Error::Archive)?;
    scope.execute(
        "INSERT INTO main.outbound_revisions(segment_id,revision,masking_policy,sha256,snapshot)
         VALUES(?1,?2,3,?3,?4)",
        params![row.segment,row.revision,digest,text.as_bytes()],
    ).map_err(|_| Error::Archive)?;
    scope
        .execute(
            "INSERT INTO main.sync_jobs(segment_id,revision,title) VALUES(?1,?2,?3)",
            params![row.segment, row.revision, title],
        )
        .map_err(|_| Error::Archive)?;
    let job_id = scope.last_insert_rowid();
    let replacement = match row.replacement {
        Some(old) => Some(old.prepared(&scope, job_id).ok_or(Error::Archive)?),
        None => {
            if crate::first_publication_baseline::read_baseline(&scope, &row.segment, job_id)
                .as_ref()
                != Some(&row.prior)
            {
                return Err(Error::Archive);
            }
            None
        }
    };
    stage_exact(&title, text.as_bytes())?;
    scope.commit().map_err(|_| Error::Archive)?;
    Ok(Some(Pending {
        replacement,
        prior: row.prior,
        job_id,
        segment: row.segment,
        revision: row.revision,
        title,
        sha256: digest,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::TransactionBehavior;
    use std::{
        io::Write,
        process::{Command, Stdio},
    };

    const CHAT: &str = "CG-000000000000000A";
    const CREATED: &str = "2026-12-07T11:00:00+08:00";
    const SECRET: &str = "SyntheticPrequeueScopeToken987654321";

    fn fixture(secret: bool) -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA foreign_keys=ON;")
            .unwrap();
        db.execute_batch(BASE).unwrap();
        db.execute_batch(REVISIONS).unwrap();
        db.pragma_update(None, "user_version", crate::SCHEMA_VERSION)
            .unwrap();
        db.execute_batch(
            "INSERT INTO settings VALUES('archive_instance_id','\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"');
             INSERT INTO settings VALUES('notebook_id','\"synthetic-notebook\"');
             INSERT INTO settings VALUES('storage_path','\"/synthetic/never-read\"');"
        ).unwrap();
        db.execute(
            "INSERT INTO conversations(id,external_id,platform,account,title,models)
             VALUES(?,'original','chatgpt','private account','Түүх','[]')",
            [CHAT],
        )
        .unwrap();
        let body = if secret {
            format!("Authorization: Bearer {SECRET}")
        } else {
            "Plain synthetic text".into()
        };
        db.execute(
            "INSERT INTO messages(id,conversation_id,native_id,sequence,role,kind,text,content_hash)
             VALUES('msg',?1,'msg',1,'user','text',?2,'original')",
            params![CHAT,body]
        ).unwrap();
        db.execute(
            "INSERT INTO segments VALUES('SEG-001','open',1,?,'dirty',2)",
            [CREATED],
        )
        .unwrap();
        db.execute("INSERT INTO segment_messages VALUES('SEG-001','msg',0)", [])
            .unwrap();
        let metadata = serde_json::json!({"id":CHAT,"external_id":"original","platform":"chatgpt",
            "account":"private account","title":"Түүх","models":[],"project":null,
            "created_at":null,"updated_at":null,"source_url":null});
        db.execute(
            "INSERT INTO segment_metadata VALUES('SEG-001',?,?)",
            params![CHAT, metadata.to_string()],
        )
        .unwrap();
        let original = local_archive_build::original_digest(&db, "SEG-001", CREATED).unwrap();
        db.execute("UPDATE segments SET content_hash=?", [&original])
            .unwrap();
        db
    }

    struct Policy {
        calls: usize,
        bad_receipt: bool,
        bad_field: u8,
    }

    impl Policy3 for Policy {
        fn spans(&mut self, _text: &str) -> Result<Vec<Range<usize>>, OracleFailure> {
            self.calls += 1;
            match self.bad_field {
                1 => Err(OracleFailure),
                2 => Ok(std::iter::once(0..usize::MAX).collect()),
                _ => Ok(vec![]),
            }
        }
        fn finds_secret(&mut self, _text: &str) -> Result<bool, OracleFailure> {
            Ok(false)
        }
        fn compact_clock(
            &mut self,
            _timestamp: Option<&str>,
        ) -> Result<Option<CompactClock>, OracleFailure> {
            Ok(None)
        }
        fn verify_outbound(&mut self, text: &str) -> Result<Receipt, OracleFailure> {
            Ok(Receipt {
                snapshot_sha256: sha(text),
                byte_length: text.len() + usize::from(self.bad_receipt),
            })
        }
    }

    fn counts(db: &Connection) -> (u64, u64) {
        db.query_row("SELECT (SELECT count(*) FROM main.outbound_revisions),(SELECT count(*) FROM main.sync_jobs)",
            [],|r|Ok((r.get(0)?,r.get(1)?))).unwrap()
    }

    #[test]
    fn failed_policy_and_stage_leave_no_waiting_job() {
        for (bad_receipt, bad_field) in [(true, 0), (false, 1), (false, 2), (false, 0)] {
            let mut db = fixture(false);
            let mut tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            let mut policy = Policy {
                calls: 0,
                bad_receipt,
                bad_field,
            };
            let mut staged = false;
            let result = enqueue_one(&mut tx, &mut policy, |_, _| {
                staged = true;
                Err(Error::FileStage)
            });
            assert_eq!(staged, !bad_receipt && bad_field == 0);
            assert_eq!(
                result,
                Err(if staged {
                    Error::FileStage
                } else {
                    Error::Policy
                })
            );
            assert_eq!(counts(&tx), (0, 0));
        }
    }

    #[test]
    fn unsupported_state_does_not_enter_policy_or_stage() {
        for change in [
            "UPDATE messages SET text='changed without new revision'",
            "INSERT INTO sync_jobs(segment_id,revision,title) VALUES('SEG-001',1,'retained')",
            "INSERT INTO settings VALUES('docs_web_session','true')",
            "UPDATE conversations SET external_id='dot:synthetic'",
            "CREATE TEMP VIEW hidden AS SELECT 1",
        ] {
            let mut db = fixture(false);
            db.execute_batch(change).unwrap();
            let mut tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            let mut policy = Policy {
                calls: 0,
                bad_receipt: false,
                bad_field: 0,
            };
            let before = counts(&tx);
            assert_eq!(
                enqueue_one(&mut tx, &mut policy, |_, _| panic!("unexpected file stage")).unwrap(),
                None
            );
            assert_eq!(counts(&tx), before);
            assert_eq!(policy.calls, 0);
        }
    }

    struct Installed(std::path::PathBuf);
    impl Installed {
        fn call(&self, operation: &str, text: Option<&str>) -> Result<Value, OracleFailure> {
            let mut packet = serde_json::to_vec(&serde_json::json!({
                "version":1,"policy":3,"operation":operation,"text": text,
            }))
            .map_err(|_| OracleFailure)?;
            let wire = sha(&packet);
            packet.push(b'\n');
            let mut process = Command::new(&self.0)
                .args(["-I", "-B", "-m", "ai_memory.rust_mcp_policy3_worker"])
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("LC_ALL", "C.UTF-8")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|_| OracleFailure)?;
            process
                .stdin
                .take()
                .ok_or(OracleFailure)?
                .write_all(&packet)
                .map_err(|_| OracleFailure)?;
            let output = process.wait_with_output().map_err(|_| OracleFailure)?;
            if !output.status.success() || !output.stderr.is_empty() {
                return Err(OracleFailure);
            }
            let reply: Value = serde_json::from_slice(&output.stdout).map_err(|_| OracleFailure)?;
            if reply["version"] != 1
                || reply["policy"] != 3
                || reply["operation"] != operation
                || reply["sha256"] != wire
            {
                return Err(OracleFailure);
            }
            Ok(reply["result"].clone())
        }
    }

    impl Policy3 for Installed {
        fn spans(&mut self, text: &str) -> Result<Vec<Range<usize>>, OracleFailure> {
            let result: Vec<[usize; 2]> = serde_json::from_value(self.call("spans", Some(text))?)
                .map_err(|_| OracleFailure)?;
            Ok(result.into_iter().map(|[a, b]| a..b).collect())
        }
        fn finds_secret(&mut self, text: &str) -> Result<bool, OracleFailure> {
            self.call("finds_secret", Some(text))?
                .as_bool()
                .ok_or(OracleFailure)
        }
        fn compact_clock(
            &mut self,
            timestamp: Option<&str>,
        ) -> Result<Option<CompactClock>, OracleFailure> {
            let clock: Option<[u8; 4]> =
                serde_json::from_value(self.call("compact_clock", timestamp)?)
                    .map_err(|_| OracleFailure)?;
            Ok(clock.map(|[month, day, hour, minute]| CompactClock {
                month,
                day,
                hour,
                minute,
            }))
        }
        fn verify_outbound(&mut self, text: &str) -> Result<Receipt, OracleFailure> {
            let result = self.call("verify_outbound", Some(text))?;
            Ok(Receipt {
                snapshot_sha256: result["snapshot_sha256"]
                    .as_str()
                    .ok_or(OracleFailure)?
                    .into(),
                byte_length: result["byte_length"]
                    .as_u64()
                    .and_then(|value| value.try_into().ok())
                    .ok_or(OracleFailure)?,
            })
        }
    }

    #[test]
    fn installed_canonical_oracle_issues_exact_masked_pending_bytes() {
        let Some(python) = std::env::var_os("AI_MEMORY_PREQUEUE_TEST_PYTHON") else {
            return;
        };
        let mut db = fixture(true);
        let mut tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        let mut policy = Installed(python.into());
        let mut staged = None;
        let actual = enqueue_one(&mut tx, &mut policy, |title, bytes| {
            let text = std::str::from_utf8(bytes).unwrap();
            assert!(!text.contains(SECRET));
            assert!(!text.contains("private account"));
            assert!(text.contains("Authorization: Bearer ***"));
            staged = Some((title.to_owned(), bytes.to_owned()));
            Ok(())
        })
        .unwrap()
        .unwrap();
        assert_eq!(counts(&tx), (1, 1));
        let (title, bytes) = staged.unwrap();
        assert_eq!(actual.title, title);
        assert_eq!(actual.sha256, sha(&bytes));
        tx.commit().unwrap();
        let row:(String,String,Vec<u8>)=db.query_row(
            "SELECT stage,title,snapshot FROM main.sync_jobs JOIN main.outbound_revisions USING(segment_id,revision)",
            [],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))
        ).unwrap();
        assert_eq!(row, ("pending".into(), title, bytes));
    }
}
