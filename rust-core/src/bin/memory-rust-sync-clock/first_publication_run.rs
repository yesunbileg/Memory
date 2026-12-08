use std::{
    fs::File,
    io::{Write, stdin},
    os::fd::{AsFd, AsRawFd},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use memory_rust_catalog::{
    archive_status,
    first_publication_baseline::MappedPrior,
    sync_registered_completion::{
        Completion, ReadyPredecessor, complete_tracked, complete_tracked_replacement,
        complete_tracked_with_predecessor,
    },
    tracked_sdk_upload::{ResidentUpload, Source},
};
use rusqlite::params;
use rustix::fs::{self, MemfdFlags, SealFlags};
use serde_json::json;

use super::{
    claim_markdown_wire::{
        first_publication_tracked::{Approved, FirstOutcome, run_on},
        notebook_digest,
    },
    finish_cleanup_wire::scoped_owner_transaction,
    first_publication_entry::read_reserved,
    first_publication_policy::verified,
};

fn prompt_progress(
    out: &mut impl Write,
    packet: &super::first_publication_entry::Packet,
    phase: &str,
    ack: Option<(usize, f64)>,
) {
    if packet.prompt_binding.is_none() {
        return;
    }
    let frame = json!({
        "protocol":"memory-native-prompt-progress-v1", "device":packet.device, "inode":packet.inode,
        "phase":phase, "owner":std::process::id(), "ack_bytes":ack.map(|(bytes, _)| bytes), "grant_seconds":ack.map(|(_, seconds)| seconds),
    });
    // Advisory only. Output loss never authorizes a re-send or changes outcome.
    let _ = writeln!(out, "{frame}").and_then(|()| out.flush());
}

fn raw(db: &rusqlite::Connection, key: &str) -> Option<String> {
    db.query_row(
        "SELECT value FROM main.settings WHERE key=?1",
        [key],
        |row| row.get(0),
    )
    .ok()
}

pub(super) enum Disposition {
    Done,
    CleanupPending,
    UnqualifiedInventory,
}

fn admitted_prior(sources: &[Source], prior: &MappedPrior, new_title: &str) -> bool {
    matches!(sources, [source]
        if source.id == prior.source_id && source.ready && source.drive_document_id.is_none()
        && source.title.as_deref() == Some(prior.title.as_str()) && prior.title != new_title)
}

pub(super) fn run(fd: &str, out: impl Write) -> Option<Disposition> {
    run_reserved(read_reserved(fd)?, out)
}

pub(super) fn run_reserved(
    mut owner: super::first_publication_entry::Reserved,
    mut out: impl Write,
) -> Option<Disposition> {
    let committed_policy = owner.committed_policy_matches();
    let packet = &owner.packet;
    let lock = File::from(stdin().as_fd().try_clone_to_owned().ok()?);
    let generation = owner.generation;
    let db = &mut owner.database;
    let generation_of = |db: &rusqlite::Connection| {
        db.pragma_query_value(None, "data_version", |row| row.get::<_, i64>(0))
            .ok()
    };
    let raw_instance = raw(db, "archive_instance_id")?;
    let raw_storage = raw(db, "storage_path")?;
    let notebook_sha256 = notebook_digest(db)?;
    let deadline = Instant::now() + Duration::from_secs(540);
    if generation_of(db) != Some(generation) {
        return None;
    }
    let verified_policy = match committed_policy {
        Some(matches) => matches,
        None => verified(
            &packet.python,
            &owner.bytes,
            &packet.sha256,
            Instant::now() + Duration::from_secs(8),
        ),
    };
    if !verified_policy || generation_of(db) != Some(generation) {
        return None;
    }
    prompt_progress(&mut out, packet, "reconcile", None);
    let mut session = ResidentUpload::open(
        &packet.python,
        &packet.notebook,
        Some(&packet.storage),
        deadline,
    )?;
    let mut predecessor = None;
    if generation_of(db) != Some(generation) {
        return None;
    }
    let replacement = packet.replacement.as_ref().map(|(old, _)| old);
    if let Some(old) = replacement {
        let exact = |sources: &[Source]| {
            matches!(sources, [source] if source.id == old.source_id && source.ready
                && source.drive_document_id.is_none()
                && source.title.as_deref() == Some(old.title.as_str())
                && old.title != packet.title)
        };
        if !exact(session.inventory().0) {
            return (session.decline(deadline) && generation_of(db) == Some(generation))
                .then_some(Disposition::UnqualifiedInventory);
        }
        session = session.relist(deadline)?;
        if generation_of(db) != Some(generation)
            || !old.verify_old(db)
            || !exact(session.inventory().0)
        {
            let _ = session.decline(deadline);
            return None;
        }
    }
    if let Some(prior) = &packet.prior {
        if !admitted_prior(session.inventory().0, prior, &packet.title) {
            return (session.decline(deadline) && generation_of(db) == Some(generation))
                .then_some(Disposition::UnqualifiedInventory);
        }
        // Incumbent mapped reconciliation touches verified_at after the
        // first strict ready observation. Update only the validated row on
        // this same PRIMARY connection, before the separate fresh listing.
        let verified_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_secs_f64();
        let mut refreshed = prior.clone();
        refreshed.verified_bits = verified_at.to_bits();
        let outcome =
            scoped_owner_transaction(db, &packet.archive, packet.device, packet.inode, |tx| {
                if generation_of(tx) != Some(generation) || !prior.verify_unchanged(tx) {
                    return Some(false);
                }
                if tx
                    .execute(
                        "UPDATE main.source_receipts SET verified_at=?1
                 WHERE source_id=?2 AND segment_id=?3 AND revision=?4
                   AND masking_policy=3 AND sha256=?5 AND remote_state='ready'",
                        params![
                            verified_at,
                            prior.source_id,
                            prior.segment,
                            prior.revision,
                            prior.sha256
                        ],
                    )
                    .ok()?
                    != 1
                    || !refreshed.verify_unchanged(tx)
                {
                    return Some(false);
                }
                Some(true)
            })?;
        if outcome != "committed" || generation_of(db) != Some(generation) {
            return None;
        }
        // Past the local mutation boundary: do not return the pre-effect
        // fallback status even if the new SDK read rejects or times out.
        let known = ReadyPredecessor::read(db, packet.job_id, &packet.segment)?;
        if known.source_id() != refreshed.source_id {
            return None;
        }
        session = session.relist(deadline)?;
        if generation_of(db) != Some(generation)
            || !admitted_prior(session.inventory().0, &refreshed, &packet.title)
        {
            let _ = session.decline(deadline);
            return None;
        }
        predecessor = Some(known.with_resident(&session)?);
    }
    let (sources, witness) = session.inventory();
    if packet.prior.is_none()
        && (sources.len() >= 49
            || sources.iter().any(|source| {
                source
                    .title
                    .as_deref()
                    .is_none_or(|title| title.trim().is_empty() || title == packet.title)
            }))
    {
        // A clean read-only decline is allowed only before making a claim.
        return (session.decline(deadline) && generation_of(db) == Some(generation))
            .then_some(Disposition::UnqualifiedInventory);
    }
    // Retain every observed ID in SDK order, including unready and Drive
    // sources. Foreign IDs are evidence, never ownership or deletion targets.
    let prior_ids: Vec<String> = sources.iter().map(|source| source.id.clone()).collect();
    let prior_json = serde_json::to_string(&prior_ids).ok()?;
    let old_json = match replacement {
        Some(old) => serde_json::to_string(&[old.source_id.as_str()]).ok()?,
        None => "[]".to_owned(),
    };
    let claim = json!({
        "version": 1, "archive": packet.archive, "device": packet.device, "inode": packet.inode,
        "job_id": packet.job_id, "segment": packet.segment, "revision": packet.revision,
        "title": packet.title, "snapshot_sha256": packet.sha256, "notebook_sha256": notebook_sha256,
        "prior_sources": prior_json, "old_sources": old_json, "masking_policy": 3,
    });
    let mut claim_fd = File::from(
        fs::memfd_create(
            "memory-claim-markdown",
            MemfdFlags::ALLOW_SEALING | MemfdFlags::CLOEXEC,
        )
        .ok()?,
    );
    claim_fd
        .write_all(serde_json::to_string(&claim).ok()?.as_bytes())
        .ok()?;
    fs::fcntl_add_seals(
        &claim_fd,
        SealFlags::SEAL | SealFlags::WRITE | SealFlags::GROW | SealFlags::SHRINK,
    )
    .ok()?;
    let approved = Approved {
        snapshot: &owner.bytes,
        notebook_id: &packet.notebook,
        archive_instance_json: &raw_instance,
        storage_path_json: Some(&raw_storage),
        inventory: &prior_ids,
        replacement,
    };
    prompt_progress(&mut out, packet, "upload", None);
    let FirstOutcome::Body { resident, scope } = run_on(
        db,
        &claim_fd.as_raw_fd().to_string(),
        approved,
        generation,
        session,
        witness,
        deadline,
    ) else {
        return None;
    };
    // Body only exists after the SDK confirms the exact approved body and
    // run_on durably settles that acknowledgement on the primary connection.
    prompt_progress(
        &mut out,
        packet,
        "readiness",
        Some((owner.bytes.len(), resident.grant_to_ack().as_secs_f64())),
    );
    let result = match (replacement, predecessor) {
        (Some(old), None) => {
            complete_tracked_replacement(db, &packet.archive, &lock, scope, resident, deadline, old)
        }
        (None, Some(known)) => complete_tracked_with_predecessor(
            db,
            &packet.archive,
            &lock,
            scope,
            resident,
            deadline,
            known,
        ),
        (None, None) => complete_tracked(db, &packet.archive, &lock, scope, resident, deadline),
        (Some(_), Some(_)) => return None,
    };
    match result.ok()? {
        Completion::Done => (),
        Completion::CleanupPending => {
            if packet.prompt_binding.is_none() {
                // The old source still exists. Report the current local status
                // on the same archive, and never label deferred cleanup done.
                let mut status = None;
                let state = scoped_owner_transaction(
                    db,
                    &packet.archive,
                    packet.device,
                    packet.inode,
                    |tx| {
                        if generation_of(tx) == Some(generation) {
                            status = archive_status::cli_pretty(tx, false).ok();
                        }
                        Some(false)
                    },
                )?;
                if state != "conflict" {
                    return None;
                }
                let mut status: serde_json::Value = serde_json::from_slice(&status?).ok()?;
                status["sync_status"] = json!("pending");
                let result = json!({
                    "completed": 0, "deferred": 1, "blocked": [],
                    "cleanup_pending": true, "status": status,
                });
                writeln!(out, "{result}").ok()?;
                out.flush().ok()?;
            }
            return Some(Disposition::CleanupPending);
        }
        Completion::HeldMissing | Completion::HeldUnready => return None,
    }
    let mut output = None;
    let state = scoped_owner_transaction(db, &packet.archive, packet.device, packet.inode, |tx| {
        if generation_of(tx) != Some(generation) {
            return Some(false);
        }
        output = archive_status::cli_pretty(tx, false).ok();
        Some(false)
    })?;
    if state != "conflict" {
        return None;
    }
    let published = output?;
    // The paired prompt consumes the trusted completion exit, not CLI JSON.
    if packet.prompt_binding.is_some() {
        return Some(Disposition::Done);
    }
    let status = std::str::from_utf8(&published)
        .ok()?
        .trim_end()
        .replace('\n', "\n  ");
    writeln!(
        out,
        "{{\n  \"completed\": 1,\n  \"deferred\": 0,\n  \"blocked\": [],\n  \"status\": {status}\n}}",
    ).ok()?;
    out.flush().ok()?;
    Some(Disposition::Done)
}
