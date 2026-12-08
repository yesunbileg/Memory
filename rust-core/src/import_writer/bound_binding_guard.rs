//! Rehearsal of an opaque NotebookLM SQL binding witness. No external auth,
//! sync, provider call, path exposure, or production admission.

use super::{DetachedImportError, Result as WriterResult, write_settings};
use rusqlite::{Connection, DatabaseName, OptionalExtension, Transaction, TransactionBehavior};
use serde_json::Value;
use sha2::{Digest, Sha256};

const MAX_FIELD_BYTES: usize = 16 * 1024;
const KEYS: &[&str] = &[
    "archive_instance_id",
    "notebook_id",
    "notebook_identity",
    "notebook_login_profile",
    "storage_path",
    "docs_web_session",
    "tui_auto_sync",
    "cold_archive_plan",
    "receipt_key",
];

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub(super) enum BoundBindingFailure {
    Unverified,
    ScopeChanged,
    MutationFailed,
    CommitUnconfirmed,
}

type Result<T> = std::result::Result<T, BoundBindingFailure>;

pub(super) struct ReviewedBoundAttempt<'a> {
    // Borrow this particular connection exclusively from arm through commit.
    // SQLite data_version is per connection and must not be compared across FDs.
    db: &'a mut Connection,
    version: i64,
    binding: [u8; 32],
}

fn data_version(db: &Connection) -> Result<i64> {
    db.pragma_query_value(Some(DatabaseName::Main), "data_version", |r| r.get(0))
        .map_err(|_| BoundBindingFailure::Unverified)
}

fn sqlite_json_setting(db: &Connection, key: &str) -> Result<Option<(String, Value)>> {
    let raw: Option<Option<String>> = db
        .query_row(
            "SELECT CASE WHEN typeof(value)='text' AND length(CAST(value AS BLOB))<=?2
                     THEN value END FROM main.settings WHERE key=?1",
            rusqlite::params![key, MAX_FIELD_BYTES as i64],
            |r| r.get(0),
        )
        .optional()
        .map_err(|_| BoundBindingFailure::Unverified)?;
    match raw {
        None => Ok(None),
        Some(Some(raw)) => {
            let parsed = serde_json::from_str(&raw).map_err(|_| BoundBindingFailure::Unverified)?;
            Ok(Some((raw, parsed)))
        }
        Some(None) => Err(BoundBindingFailure::Unverified),
    }
}

fn is_id(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 128
        && raw.as_bytes()[0].is_ascii_alphanumeric()
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn off(setting: &Value) -> bool {
    matches!(setting, Value::Null | Value::Bool(false))
        || setting.as_str().is_some_and(str::is_empty)
}

fn admitted(key: &str, value: Option<&Value>, expected: Option<&str>) -> bool {
    match key {
        "archive_instance_id" => value.and_then(Value::as_str).is_some_and(|id| {
            id.len() == 32
                && id
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                && expected.is_none_or(|want| want == id)
        }),
        "notebook_id" => value.and_then(Value::as_str).is_some_and(is_id),
        "notebook_identity" => value.is_none_or(|v| v.is_null() || v.is_object()),
        "notebook_login_profile" | "storage_path" => {
            value.is_none_or(|v| v.is_null() || v.is_string())
        }
        "docs_web_session" | "tui_auto_sync" | "cold_archive_plan" => value.is_none_or(off),
        "receipt_key" => value.and_then(Value::as_str).is_some_and(|receipt| {
            receipt.len() == 64
                && receipt
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        }),
        _ => false,
    }
}

fn capture(tx: &Transaction<'_>, expected: Option<&str>) -> Result<[u8; 32]> {
    crate::valid_archive(tx).map_err(|_| BoundBindingFailure::Unverified)?;
    // No triggers or virtual table behavior may hide mutation side effects
    // if a future consumer builds on this prerequisite.
    if tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema
           WHERE type='trigger' OR (type='table' AND sql LIKE 'CREATE VIRTUAL TABLE%'))
         OR EXISTS(SELECT 1 FROM temp.sqlite_schema WHERE type='trigger')",
            [],
            |r| r.get::<_, bool>(0),
        )
        .map_err(|_| BoundBindingFailure::Unverified)?
    {
        return Err(BoundBindingFailure::Unverified);
    }
    let mut hash = Sha256::new();
    hash.update(b"memory-owner-sql-binding-witness-v1\0");
    for key in KEYS {
        hash.update((key.len() as u64).to_be_bytes());
        hash.update(key.as_bytes());
        let current = sqlite_json_setting(tx, key)?;
        if !admitted(key, current.as_ref().map(|(_, value)| value), expected) {
            return Err(BoundBindingFailure::Unverified);
        }
        match current {
            // Exact SQLite TEXT bytes, including the difference between
            // NULL JSON and a row which has never existed.
            Some((raw, _)) => {
                hash.update(b"T");
                hash.update((raw.len() as u64).to_be_bytes());
                hash.update(raw.as_bytes());
            }
            None => hash.update(b"M"),
        }
    }
    Ok(hash.finalize().into())
}

impl<'a> ReviewedBoundAttempt<'a> {
    pub(super) fn arm(db: &'a mut Connection, expected_archive: &str) -> Result<Self> {
        Self::arm_with(db, expected_archive, |_| Ok(())).map(|(attempt, ())| attempt)
    }

    /// Capture a narrow local observation in the same read snapshot as the
    /// binding. Remote observation (if any) is deliberately outside SQLite.
    pub(super) fn arm_with<T>(
        db: &'a mut Connection,
        expected_archive: &str,
        read: impl FnOnce(&Transaction<'_>) -> WriterResult<T>,
    ) -> Result<(Self, T)> {
        if !db.is_autocommit()
            || db
                .is_readonly(DatabaseName::Main)
                .map_err(|_| BoundBindingFailure::Unverified)?
        {
            return Err(BoundBindingFailure::Unverified);
        }
        write_settings(db, "wal").map_err(|_| BoundBindingFailure::Unverified)?;
        let before = data_version(db)?;
        let tx = db
            .transaction()
            .map_err(|_| BoundBindingFailure::Unverified)?;
        let binding = capture(&tx, Some(expected_archive))?;
        let observed = read(&tx).map_err(|_| BoundBindingFailure::Unverified)?;
        let during = data_version(&tx)?;
        tx.rollback().map_err(|_| BoundBindingFailure::Unverified)?;
        if before != during || before != data_version(db)? {
            return Err(BoundBindingFailure::ScopeChanged);
        }
        Ok((
            Self {
                db,
                version: before,
                binding,
            },
            observed,
        ))
    }

    /// ScopeChanged is retryable only after a new reviewed witness. Nothing
    /// is retried here. The callback is not invoked for a changed binding or
    /// observed intervening foreign commit, including ABA restoration.
    pub(super) fn commit_if_unchanged<T>(
        self,
        mutate: impl FnOnce(&Transaction<'_>) -> WriterResult<T>,
    ) -> Result<T> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| match super::storage(error) {
                DetachedImportError::Busy => BoundBindingFailure::ScopeChanged,
                _ => BoundBindingFailure::Unverified,
            })?;
        if data_version(&tx)? != self.version {
            return Err(BoundBindingFailure::ScopeChanged);
        }
        if capture(&tx, None).map_err(|_| BoundBindingFailure::ScopeChanged)? != self.binding {
            return Err(BoundBindingFailure::ScopeChanged);
        }
        let result = mutate(&tx).map_err(|_| BoundBindingFailure::MutationFailed)?;
        tx.commit()
            .map_err(|_| BoundBindingFailure::CommitUnconfirmed)?;
        Ok(result)
    }
}
