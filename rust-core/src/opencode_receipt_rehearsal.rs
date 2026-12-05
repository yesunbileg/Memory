//! Synthetic composition of a bounded normalized writer and one source receipt.
//! No product caller: an SQLite write lock does not fence legacy processes.

use super::{Result, Summary, wal_packet};
use crate::import_writer::{DetachedImportError, storage};
use rusqlite::{Connection, DatabaseName, OptionalExtension, TransactionBehavior, params};
use serde_json::Value;
use std::path::{Component, Path};

#[derive(Clone, Copy)]
struct SourceReceipt<'a> {
    /// The opened owner's independently checked logical archive ID, not one
    /// recovered from a backup or supplied by the source.
    archive_id: &'a str,
    account: &'a str,
    selected_source: &'a Path,
    previous: Option<&'a str>,
    /// Fingerprint sampled before parsing this exact source.
    parsed_fingerprint: &'a str,
}

#[derive(Debug, PartialEq, Eq)]
enum CollectProof {
    Unchanged,
    Imported(Summary),
}

fn lower_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

impl SourceReceipt<'_> {
    fn key(&self) -> Result<String> {
        let invalid = DetachedImportError::RequiresReconciliation;
        // Single explicit OpenCode session file only. Discovery and selected
        // source resolution remain with the real caller and cannot be inferred
        // from a checksum, normalized conversation or archive.
        let path = self
            .selected_source
            .to_str()
            .filter(|value| {
                self.selected_source.is_absolute()
                    && self
                        .selected_source
                        .extension()
                        .is_some_and(|ext| ext == "json")
                    && self.selected_source.components().all(|component| {
                        matches!(component, Component::RootDir | Component::Normal(_))
                    })
                    && value.len() <= 8192
                    && !value.contains('\0')
            })
            .ok_or(invalid)?;
        if self.account.is_empty()
            || self.account.len() > 1024
            || self.account.contains(['\0', ':'])
            || !lower_hex(self.archive_id, 32)
            || !lower_hex(self.parsed_fingerprint, 64)
            || self.previous.is_some_and(|value| !lower_hex(value, 64))
        {
            return Err(invalid);
        }
        Ok(format!("opencode:{}:{path}", self.account))
    }
}

/// Only exercised on the synthetic WAL owner in the parent module. A real
/// caller must prove the writer lease and fingerprint dependencies through the
/// same approved selection before/after parsing; this closure stands for that
/// boundary, not a new scan or source ownership proof.
fn rehearse(
    connection: &mut Connection,
    receipt: SourceReceipt<'_>,
    normalized: &[Value],
    mut verify_dependencies: impl FnMut() -> Result<String>,
) -> Result<CollectProof> {
    let key = receipt.key()?;
    if normalized.is_empty()
        || normalized.iter().any(|candidate| {
            candidate.get("platform").and_then(Value::as_str) != Some("opencode")
                || candidate.get("account").and_then(Value::as_str) != Some(receipt.account)
        })
    {
        return Err(DetachedImportError::RequiresReconciliation);
    }
    if !connection.is_autocommit()
        || connection
            .is_readonly(DatabaseName::Main)
            .map_err(storage)?
    {
        return Err(DetachedImportError::OwnerRequired);
    }
    let tx = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(storage)?;
    let owner_id: Option<String> = tx
        .query_row(
            "SELECT value FROM main.settings WHERE key='archive_instance_id'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(storage)?;
    // Never use restored_from identity or transfer a challenge across archive
    // identities. Keep SQLite's JSON storage representation byte-exact.
    if owner_id.as_deref() != Some(&format!("\"{}\"", receipt.archive_id)) {
        return Err(DetachedImportError::OwnerRequired);
    }
    let previous: Option<String> = tx
        .query_row(
            "SELECT value FROM main.checkpoints WHERE key=?1 COLLATE BINARY",
            [&key],
            |row| row.get(0),
        )
        .optional()
        .map_err(storage)?;
    // Do not overwrite a more recent collector's receipt after the parse;
    // reject unexpected/malformed previous values instead of treating as new.
    if previous.as_deref() != receipt.previous
        || verify_dependencies()? != receipt.parsed_fingerprint
    {
        return Err(DetachedImportError::RequiresReconciliation);
    }
    // wal_packet enforces synthetic ownership/SQLite durability and delegates
    // to the same strict prepared import. This must happen even on an exact
    // receipt in this rehearsal, to exercise the same proof and reject any
    // inconsistent packet; production's no-parse route needs its own test.
    let sum = wal_packet(&tx, normalized)?;
    let unchanged = receipt.previous == Some(receipt.parsed_fingerprint);
    if unchanged && sum.exact_replays != normalized.len() {
        return Err(DetachedImportError::RequiresReconciliation);
    }
    if verify_dependencies()? != receipt.parsed_fingerprint {
        return Err(DetachedImportError::RequiresReconciliation);
    }
    if !unchanged {
        tx.execute(
            "INSERT INTO main.checkpoints(key,value) VALUES (?1,?2)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![key, receipt.parsed_fingerprint],
        )
        .map_err(storage)?;
    }
    tx.commit()
        .map_err(|_| DetachedImportError::CommitUnconfirmed)?;
    Ok(if unchanged {
        CollectProof::Unchanged
    } else {
        CollectProof::Imported(sum)
    })
}

const ARCHIVE_A: &str = "0123456789abcdef0123456789abcdef";
const ARCHIVE_B: &str = "fedcba9876543210fedcba9876543210";
const INITIAL: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const NEXT: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn receipt(previous: Option<&'static str>, fingerprint: &'static str) -> SourceReceipt<'static> {
    SourceReceipt {
        archive_id: ARCHIVE_A,
        account: "fixture/account",
        selected_source: Path::new("/synthetic/Монгол/storage/session/demo/ses_source.json"),
        previous,
        parsed_fingerprint: fingerprint,
    }
}

fn identity(db: &Connection, value: &str) {
    db.execute(
        "INSERT INTO settings(key,value) VALUES ('archive_instance_id',?1)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        [serde_json::to_string(value).unwrap()],
    )
    .unwrap();
}

fn packets() -> Vec<Value> {
    let mut packet = super::input();
    for candidate in &mut packet {
        candidate["platform"] = "opencode".into();
    }
    packet
}

fn count(db: &Connection) -> i64 {
    db.query_row(
        "SELECT COUNT(*) FROM conversations WHERE platform='opencode'",
        [],
        |row| row.get(0),
    )
    .unwrap()
}

fn stored(db: &Connection, request: SourceReceipt<'_>) -> Option<String> {
    db.query_row(
        "SELECT value FROM checkpoints WHERE key=?1",
        [request.key().unwrap()],
        |row| row.get(0),
    )
    .optional()
    .unwrap()
}

#[test]
fn exact_replay_retains_receipt_and_stale_receipt_is_never_overwritten() {
    let (fixture, mut db) = super::Fixture::new();
    identity(&db, ARCHIVE_A);
    let rows = packets();
    let first = receipt(None, INITIAL);
    assert_eq!(
        rehearse(&mut db, first, &rows[..1], || Ok(INITIAL.into())),
        Ok(CollectProof::Imported(Summary {
            inserted: 1,
            ..Summary::default()
        }))
    );
    drop(db);
    let mut reopened = super::open_existing(&fixture.path());
    assert_eq!(stored(&reopened, first).as_deref(), Some(INITIAL));
    assert_eq!(count(&reopened), 1);
    assert_eq!(
        rehearse(
            &mut reopened,
            receipt(Some(INITIAL), INITIAL),
            &rows[..1],
            || Ok(INITIAL.into())
        ),
        Ok(CollectProof::Unchanged)
    );
    assert_eq!(
        rehearse(
            &mut reopened,
            receipt(None, NEXT),
            &rows,
            || Ok(NEXT.into())
        ),
        Err(DetachedImportError::RequiresReconciliation)
    );
    assert_eq!(stored(&reopened, first).as_deref(), Some(INITIAL));
    assert_eq!(count(&reopened), 1);
}

#[test]
fn changed_dependency_after_write_rolls_back_rows_and_preserves_last_receipt() {
    let (fixture, mut db) = super::Fixture::new();
    identity(&db, ARCHIVE_A);
    let rows = packets();
    let first = receipt(None, INITIAL);
    rehearse(&mut db, first, &rows[..1], || Ok(INITIAL.into())).unwrap();
    let mut probes = 0;
    let next = receipt(Some(INITIAL), NEXT);
    assert_eq!(
        rehearse(&mut db, next, &rows, || {
            probes += 1;
            Ok(if probes == 1 { NEXT } else { INITIAL }.into())
        }),
        Err(DetachedImportError::RequiresReconciliation)
    );
    assert_eq!(probes, 2);
    drop(db);
    let mut reopened = super::open_existing(&fixture.path());
    assert_eq!(stored(&reopened, first).as_deref(), Some(INITIAL));
    assert_eq!(count(&reopened), 1);
    assert_eq!(
        rehearse(&mut reopened, next, &rows, || Ok(NEXT.into())),
        Ok(CollectProof::Imported(Summary {
            inserted: 1,
            exact_replays: 1,
            ..Summary::default()
        }))
    );
    assert_eq!(stored(&reopened, next).as_deref(), Some(NEXT));
    assert_eq!(count(&reopened), 2);
}

#[test]
fn restored_identity_cannot_adopt_original_receipt_challenge() {
    let (_fixture, mut db) = super::Fixture::new();
    identity(&db, ARCHIVE_B);
    let old = receipt(Some(INITIAL), NEXT);
    db.execute(
        "INSERT INTO checkpoints(key,value) VALUES (?1,?2)",
        params![old.key().unwrap(), INITIAL],
    )
    .unwrap();
    assert_eq!(
        rehearse(&mut db, old, &packets(), || panic!(
            "wrong archive must not scan dependencies"
        )),
        Err(DetachedImportError::OwnerRequired)
    );
    assert_eq!(stored(&db, old).as_deref(), Some(INITIAL));
    assert_eq!(count(&db), 0);
}

#[test]
#[ignore = "requires Python 3.12 with Memory runtime dependencies and Node 24"]
fn ordinary_opencode_cli_reuses_rust_receipt_without_reparse() {
    use std::{env, process::Command};

    let python = env::var_os("AI_MEMORY_IMPORT_RESUME_TEST_PYTHON")
        .expect("set AI_MEMORY_IMPORT_RESUME_TEST_PYTHON to the test interpreter");
    let core = Path::new(env!("CARGO_MANIFEST_DIR"));
    let oracle = |mode: &str, args: &[&Path]| {
        let output = Command::new(&python)
            .arg(core.join("tests/opencode_receipt_python_oracle.py"))
            .arg(mode)
            .args(args)
            .env("PYTHONPATH", core.parent().unwrap().join("src"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let (fixture, mut db) = super::Fixture::new();
    identity(&db, ARCHIVE_A);
    let data = oracle("setup", &[&fixture.0]);
    let source = Path::new(data["source"].as_str().unwrap());
    let fingerprint = data["fingerprint"].as_str().unwrap();
    let packet = data["packet"].as_array().unwrap();
    let request = SourceReceipt {
        archive_id: ARCHIVE_A,
        account: "local",
        selected_source: source,
        previous: None,
        parsed_fingerprint: fingerprint,
    };
    assert_eq!(
        rehearse(&mut db, request, packet, || {
            Ok(oracle("fingerprint", &[source]).as_str().unwrap().into())
        }),
        Ok(CollectProof::Imported(Summary {
            inserted: 1,
            ..Summary::default()
        }))
    );
    assert_eq!(stored(&db, request).as_deref(), Some(fingerprint));
    drop(db);
    assert_eq!(
        oracle("replay", &[&fixture.path(), source])["unchanged"],
        true
    );
}
