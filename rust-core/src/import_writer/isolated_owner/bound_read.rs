//! Narrow bound read admission; no provider or write authority.

use super::{DetachedImportError as Error, Result, supported_identity};
use rusqlite::{OptionalExtension, Transaction};
use serde_json::Value;
use sha2::{Digest, Sha256};

#[derive(PartialEq, Eq)]
pub(super) struct Scope {
    archive: String,
    notebook: String,
    binding: [u8; 32],
}

fn setting(tx: &Transaction<'_>, key: &str) -> Result<Option<(String, Value)>> {
    let raw: Option<Option<String>> = tx
        .query_row(
            "SELECT CASE WHEN typeof(value)='text' AND length(CAST(value AS BLOB))<=16384 THEN value END FROM main.settings WHERE key=?1",
            [key],
            |row| row.get(0),
        )
        .optional()
        .map_err(super::storage)?;
    match raw {
        None => Ok(None),
        Some(Some(raw)) => serde_json::from_str(&raw)
            .map(|value| Some((raw, value)))
            .map_err(|_| Error::UnsupportedState),
        Some(None) => Err(Error::UnsupportedState),
    }
}

impl Scope {
    pub(super) fn capture(tx: &Transaction<'_>) -> Result<Self> {
        crate::valid_archive(tx).map_err(|_| Error::UnsupportedArchive)?;
        // No autonomous provider work or unknown executable schema in this
        // narrow local read service. Existing publication rows are permitted.
        for key in ["tui_auto_sync", "docs_web_session", "cold_archive_plan"] {
            if !matches!(
                setting(tx, key)?,
                None | Some((_, Value::Null | Value::Bool(false)))
            ) {
                return Err(Error::UnsupportedState);
            }
        }
        let unsafe_schema: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='trigger' OR (type='table' AND sql LIKE 'CREATE VIRTUAL TABLE%'))",
            [], |row| row.get(0),
        ).map_err(super::storage)?;
        if unsafe_schema {
            return Err(Error::UnsupportedState);
        }
        let Some((_, Value::String(notebook))) = setting(tx, "notebook_id")? else {
            return Err(Error::UnsupportedState);
        };
        if notebook.is_empty()
            || notebook.len() > 128
            || !notebook.as_bytes()[0].is_ascii_alphanumeric()
            || !notebook
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            return Err(Error::UnsupportedState);
        }
        // Pin the exact bounded binding settings, without retaining or
        // returning their raw values. A new provider/account/storage scope
        // requires a new explicit read admission, never a write admission.
        let mut hash = Sha256::new();
        hash.update(b"memory-bound-read-scope-v1\0");
        for key in [
            "notebook_identity",
            "notebook_login_profile",
            "storage_path",
            "receipt_key",
            "tui_auto_sync",
            "docs_web_session",
            "cold_archive_plan",
        ] {
            hash.update((key.len() as u64).to_be_bytes());
            hash.update(key.as_bytes());
            match setting(tx, key)? {
                None => hash.update(b"M"),
                Some((raw, value)) => {
                    let valid = match key {
                        "notebook_identity" => value.is_null() || value.is_object(),
                        "notebook_login_profile" | "storage_path" => {
                            value.is_null() || value.is_string()
                        }
                        "receipt_key" => value.as_str().is_some_and(|s| {
                            s.len() == 64
                                && s.bytes()
                                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                        }),
                        _ => value.is_null() || value == Value::Bool(false),
                    };
                    if !valid {
                        return Err(Error::UnsupportedState);
                    }
                    hash.update(b"T");
                    hash.update((raw.len() as u64).to_be_bytes());
                    hash.update(raw.as_bytes());
                }
            }
        }
        Ok(Self {
            archive: supported_identity(tx)?,
            notebook,
            binding: hash.finalize().into(),
        })
    }

    pub(super) fn verify(&self, tx: &Transaction<'_>) -> Result<()> {
        if Self::capture(tx)? != *self {
            return Err(Error::UnsupportedState);
        }
        Ok(())
    }

    pub(super) fn matches_archive(&self, archive: &str) -> bool {
        self.archive == archive
    }
}
