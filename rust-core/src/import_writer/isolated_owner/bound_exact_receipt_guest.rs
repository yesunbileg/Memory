//! Test-only durable replay using an independent control channel. The actual
//! shipping host still speaks its unchanged normalized browser protocol.

use super::{
    BrowserWriterListener, IO_LIMIT, IsolatedOwner, Lookup, Request, VERSION, request, respond,
};
use crate::{
    browser_capture_normalize::normalize_direct_chatgpt_capture,
    import_writer::{
        DetachedBrowserReceipt, DetachedImportError,
        bound_binding_guard::{BoundBindingFailure, ReviewedBoundAttempt},
        bound_receipt_review::{AdapterObservation, review},
        matched_conversation, matched_prefix, model_bytes, prepare_packet,
        reviewed_bound_pipeline::append,
        storage,
    },
};
use rusqlite::{OptionalExtension, Transaction, params};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    env,
    io::{self, BufRead, Read},
    path::{Path, PathBuf},
    time::Instant,
};

const ARCHIVE: &str = "ff0123456789abcdef0123456789abcd";
const CLIENT: u32 = 23002;
const SERVICE: u32 = 23001;
const NO: DetachedImportError = DetachedImportError::RequiresReconciliation;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TrustedFrame {
    pid: u32,
    uid: u32,
    archive: String,
    raw: String,
    raw_sha256: String,
}

fn sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn epoch(tx: &Transaction<'_>) -> crate::import_writer::Result<i64> {
    let (generation, automatic): (i64, String) = tx
        .query_row(
            "SELECT epoch,(SELECT value FROM settings WHERE key='tui_auto_sync')
         FROM synthetic_queue_generation WHERE singleton=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(storage)?;
    (generation >= 0 && automatic == "false")
        .then_some(generation)
        .ok_or(NO)
}

fn cached(
    tx: &Transaction<'_>,
    raw: &str,
    projection: &str,
    generation: i64,
    queue: &str,
) -> crate::import_writer::Result<DetachedBrowserReceipt> {
    let receipt = tx
        .query_row(
            "SELECT conversations,created,updated,unchanged
         FROM synthetic_exact_browser_receipt WHERE archive=?1 AND caller_uid=?2 AND raw_sha=?3
           AND projection_sha=?4 AND queue_epoch=?5 AND queue_sha=?6",
            params![ARCHIVE, CLIENT, raw, projection, generation, queue],
            |row| {
                Ok(DetachedBrowserReceipt {
                    conversations: row.get(0)?,
                    created: row.get(1)?,
                    updated: row.get(2)?,
                    unchanged: row.get(3)?,
                })
            },
        )
        .optional()
        .map_err(storage)?
        .ok_or(NO)?;
    if receipt
        != (DetachedBrowserReceipt {
            conversations: 1,
            created: 0,
            updated: 1,
            unchanged: 0,
        })
    {
        return Err(NO);
    }
    Ok(receipt)
}

fn queue_hash(tx: &Transaction<'_>) -> crate::import_writer::Result<String> {
    let bytes: (String, String, String, String) = tx
        .query_row(
            "SELECT (SELECT value FROM settings WHERE key='notebook_id'),
         (SELECT value FROM settings WHERE key='receipt_key'),
         (SELECT json_array(id,segment_id,revision,title,stage,new_source_id,attempts,
                  prior_source_ids,old_source_ids,error,failure_phase) FROM sync_jobs WHERE id=1),
         (SELECT json_array(source_id,segment_id,revision,masking_policy,sha256,verified_at,
                  remote_state) FROM source_receipts WHERE source_id='synthetic-provider-alias')",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .map_err(storage)?;
    Ok(sha(&serde_json::to_vec(&bytes).map_err(|_| NO)?))
}

#[test]
#[ignore = "test-only owner attestation and generation, disposable distinct-UID guest"]
fn smoke_generated_bound_exact_receipt() {
    let root = PathBuf::from(env::var_os("MEMORY_BOUND_EXACT_TEST_ROOT").unwrap());
    assert_eq!(root.canonicalize().unwrap(), root);
    assert_eq!(root.parent().unwrap(), Path::new("/run"));
    assert!(
        root.file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("memory-bound-exact-")
    );
    assert_eq!(rustix::process::geteuid().as_raw(), SERVICE);
    let mut owner = IsolatedOwner::open_preprovisioned(&root.join("a"), CLIENT).unwrap();
    assert_eq!(
        owner.describe_archive(),
        Err(DetachedImportError::UnsupportedState)
    );
    let marker: String = owner
        .db
        .query_row(
            "SELECT value FROM settings WHERE key='bound_exact_marker'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(marker, "\"supervisor-only\"");
    let listener = BrowserWriterListener::bind(&owner, &root.join("s/w")).unwrap();
    let phase = env::var("MEMORY_BOUND_EXACT_TEST_PHASE").unwrap();
    let initial = phase == "initial";
    assert!(matches!(phase.as_str(), "initial" | "replay" | "changed"));
    let wanted = if initial || phase == "changed" { 1 } else { 4 };
    // The anonymous stdin pipe is owned by the trusted test supervisor,
    // never the browser UID or the accepted Unix peer.
    let mut attestation = io::stdin().lock();
    let denied = || json!({"version":VERSION,"error":"requires_reconciliation"});
    let mut captures = 0;
    for _ in 0..24 {
        let (mut peer, _) = listener.listener.accept().unwrap();
        if owner.authenticate_peer(&peer).is_err() {
            continue;
        }
        match request(&mut peer, Instant::now() + IO_LIMIT).unwrap() {
            Request::Lookup(lookup @ (Lookup::Identity { .. } | Lookup::Check { .. })) => {
                owner.paths.check().unwrap();
                let raw: String = owner
                    .db
                    .query_row(
                        "SELECT value FROM settings WHERE key='archive_instance_id'",
                        [],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(serde_json::from_str::<String>(&raw).unwrap(), ARCHIVE);
                let okay = match lookup {
                    Lookup::Check {
                        archive_instance_id,
                        ..
                    } => archive_instance_id == ARCHIVE,
                    Lookup::Identity { .. } => true,
                    _ => unreachable!(),
                };
                respond(
                    &mut peer,
                    if okay {
                        json!({"version":VERSION,"status":"ok","archive_instance_id":ARCHIVE})
                    } else {
                        json!({"version":VERSION,"error":"archive_changed"})
                    },
                )
                .unwrap();
            }
            Request::Capture(packet) => {
                captures += 1;
                let mut line = String::new();
                attestation
                    .by_ref()
                    .take(96 * 1024)
                    .read_line(&mut line)
                    .unwrap();
                let Ok(proof) = serde_json::from_str::<TrustedFrame>(&line) else {
                    assert_eq!(phase, "replay");
                    assert_eq!(captures, wanted);
                    respond(&mut peer, denied()).unwrap();
                    break;
                };
                let credentials = super::super::socket_peercred(&peer).unwrap();
                let raw_frame = [
                    (proof.raw.len() as u32).to_ne_bytes().as_slice(),
                    proof.raw.as_bytes(),
                ]
                .concat();
                let raw_sha = sha(&raw_frame);
                let normalized = normalize_direct_chatgpt_capture(proof.raw.as_bytes());
                if proof.uid != CLIENT
                    || proof.archive != ARCHIVE
                    || packet.archive_instance_id != ARCHIVE
                    || credentials.uid.as_raw() != proof.uid
                    || credentials.pid.as_raw_nonzero().get() as u32 != proof.pid
                    || raw_sha != proof.raw_sha256
                    || normalized.as_ref() != Some(&packet.conversations)
                {
                    assert_eq!(phase, "replay");
                    assert_eq!(captures, 3);
                    respond(&mut peer, denied()).unwrap();
                    continue;
                }
                let projection = sha(&serde_json::to_vec(&packet.conversations).unwrap());
                let records = prepare_packet(&packet.conversations).unwrap();
                let [record] = records.as_slice() else {
                    panic!("one capture only");
                };
                let paths = &owner.paths;
                paths.check().unwrap();
                let total = owner.db.total_changes();
                let (attempt, (seen_epoch, seen_queue, provider)) =
                    ReviewedBoundAttempt::arm_with(&mut owner.db, ARCHIVE, |tx| {
                        Ok((epoch(tx)?, queue_hash(tx)?, review(tx, 1, &record.id)?))
                    })
                    .unwrap();
                assert!(provider.matches(AdapterObservation {
                    notebook: "synthetic-bound-provider",
                    source: "synthetic-provider-alias",
                    ready: true,
                    snapshot: b"synthetic committed snapshot\n",
                }));
                let result = attempt.commit_if_unchanged(|tx| {
                    paths.check()?;
                    if epoch(tx)? != seen_epoch || queue_hash(tx)? != seen_queue
                        || review(tx, 1, &record.id)? != provider {
                        return Err(NO);
                    }
                    if !initial {
                        let existing = matched_conversation(tx, record, &model_bytes(&record.models))?
                            .filter(|old| !old.clock_advanced)
                            .ok_or(NO)?;
                        let prefix = matched_prefix(tx, record, false, existing.advanced_from.as_deref())?;
                        if prefix.length != record.messages.len()
                            || !prefix.advance_versions.is_empty()
                            || !prefix.restore_versions.is_empty()
                        {
                            return Err(NO);
                        }
                        return cached(tx, &raw_sha, &projection, seen_epoch, &seen_queue);
                    }
                    let result = append(tx, &packet.conversations)?;
                    tx.execute(
                        "INSERT INTO synthetic_exact_browser_receipt VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                        params![ARCHIVE, CLIENT, raw_sha, projection, seen_epoch, seen_queue,
                            result.conversations, result.created, result.updated, result.unchanged],
                    ).map_err(storage)?;
                    if epoch(tx)? != seen_epoch || queue_hash(tx)? != seen_queue
                        || review(tx, 1, &record.id)? != provider {
                        return Err(NO);
                    }
                    paths.check()?;
                    Ok(result)
                });
                if initial {
                    assert_eq!(result.unwrap().updated, 1);
                    // Atomic append and receipt persist; no response is sent.
                } else {
                    assert_eq!(owner.db.total_changes(), total);
                    if phase == "replay" && captures == 1 {
                        let result = result.unwrap();
                        respond(&mut peer, json!({"version":VERSION,"archive_instance_id":ARCHIVE,
                            "receipt":{"conversations":result.conversations,"created":result.created,
                                       "updated":result.updated,"unchanged":result.unchanged}})).unwrap();
                    } else {
                        assert_eq!(result, Err(BoundBindingFailure::MutationFailed));
                        respond(&mut peer, denied()).unwrap();
                    }
                }
                if captures == wanted {
                    break;
                }
            }
            _ => panic!("unexpected synthetic host operation"),
        }
    }
    assert_eq!(captures, wanted);
}
