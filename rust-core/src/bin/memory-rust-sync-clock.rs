#![forbid(unsafe_code)]

//! Read-only scheduling and replacement cleanup decisions.

use std::{env, io, process::ExitCode, time::Duration};

use memory_rust_catalog::{archive_clock::deadline, valid_archive};
use rusqlite::{Connection, OpenFlags};

#[path = "memory-rust-sync-clock/entropy_proof_wire.rs"]
mod entropy_proof_wire;
#[path = "memory-rust-sync-clock/env_profile_wire.rs"]
mod env_profile_wire;
#[path = "memory-rust-sync-clock/google_cookie_wire.rs"]
mod google_cookie_wire;
#[path = "memory-rust-sync-clock/json_profile_wire.rs"]
mod json_profile_wire;
#[path = "memory-rust-sync-clock/mask_shape.rs"]
mod mask_shape;
#[path = "memory-rust-sync-clock/mixed_profiles_wire.rs"]
mod mixed_profiles_wire;
#[path = "memory-rust-sync-clock/pem_guard_wire.rs"]
mod pem_guard_wire;
#[path = "memory-rust-sync-clock/provider_assignment_wire.rs"]
mod provider_assignment_wire;
#[path = "memory-rust-sync-clock/provider_cookie_wire.rs"]
mod provider_cookie_wire;
#[path = "memory-rust-sync-clock/provider_guard_wire.rs"]
mod provider_guard_wire;
#[path = "memory-rust-sync-clock/provider_url_wire.rs"]
mod provider_url_wire;
#[path = "memory-rust-sync-clock/residual_proof_wire.rs"]
mod residual_proof_wire;
#[path = "memory-rust-sync-clock/simple_password_wire.rs"]
mod simple_password_wire;
#[path = "memory-rust-sync-clock/yaml_guard_wire.rs"]
mod yaml_guard_wire;
#[path = "memory-rust-sync-clock/yaml_profile_wire.rs"]
mod yaml_profile_wire;

// Same dirty/unassigned conditions and bounded sample as the automatic clock.
// The full fallback remains authoritative when the sample may omit messages.
// Recovery and remote inventory are separate from local rendering.
const PREPARE: &str = "
WITH candidate_sample(id) AS (
        SELECT m.id FROM main.conversations c
        CROSS JOIN main.messages m ON m.conversation_id=c.id
        WHERE NOT (c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:')
        LIMIT 33
    )
SELECT EXISTS(SELECT 1 FROM main.segments WHERE state!='retired' AND content_hash='')
    OR CASE WHEN (SELECT count(*) FROM candidate_sample)<33
    THEN EXISTS(SELECT 1 FROM candidate_sample m
        WHERE NOT EXISTS(SELECT 1 FROM main.segment_messages sm
            WHERE sm.message_id=m.id AND sm.segment_id IN (
                SELECT s.id FROM main.segments s WHERE s.state!='retired')))
    ELSE EXISTS(SELECT 1 FROM main.messages m
        WHERE NOT EXISTS(SELECT 1 FROM main.segment_messages sm
            WHERE sm.message_id=m.id AND sm.segment_id IN (
                SELECT s.id FROM main.segments s WHERE s.state!='retired'))
          AND EXISTS(SELECT 1 FROM main.conversations c WHERE c.id=m.conversation_id
            AND NOT (c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:')))
    END
";

enum Answer {
    Idle,
    Due(f64),
    Prepare(bool),
}

fn run() -> Option<Answer> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [path, policy, mode] = args.as_slice() else {
        return None;
    };
    let policy: i64 = policy.to_str()?.parse().ok()?;
    if policy < 1 || !std::path::Path::new(path).is_absolute() {
        return None;
    }
    let mut conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    conn.busy_timeout(Duration::from_millis(150)).ok()?;
    conn.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON;")
        .ok()?;
    let db = conn.transaction().ok()?;
    valid_archive(&db).ok()?;
    let mode_db: String = db
        .pragma_query_value(None, "journal_mode", |r| r.get(0))
        .ok()?;
    if mode_db != "wal" {
        return None;
    }
    match mode.to_str()? {
        "auto" => Some(deadline(&db, policy)?.map_or(Answer::Idle, Answer::Due)),
        "prepare" => db
            .query_row(PREPARE, [], |row| row.get(0))
            .map(Answer::Prepare)
            .ok(),
        _ => None,
    }
}

// This mode reads observations only. The caller retains ownership checks,
// journal transitions, and all network and archive effects.
mod cleanup_wire {
    use std::{
        fmt,
        io::{Read, Write},
        marker::PhantomData,
    };

    use memory_rust_catalog::sync_cleanup::{DriveLink, Hold, Predecessor, Step, plan};
    use serde::{
        Deserialize, Deserializer,
        de::{MapAccess, Visitor, value::MapAccessDeserializer},
    };
    use serde_json::json;

    const MAX_BYTES: usize = 1024 * 1024;
    const MAX_ITEMS: usize = 1024;
    const MAX_ID_BYTES: usize = 256;

    // Derived structs can otherwise also decode positional JSON arrays. Keep
    // this protocol objects-only while retaining unknown/duplicate field checks.
    pub(super) fn object<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
        d: D,
    ) -> Result<T, D::Error> {
        struct Object<T>(PhantomData<T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for Object<T> {
            type Value = T;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<T, M::Error> {
                T::deserialize(MapAccessDeserializer::new(map))
            }
        }
        d.deserialize_map(Object(PhantomData))
    }

    #[derive(Deserialize)]
    struct Request(#[serde(deserialize_with = "object")] Input);
    #[derive(Deserialize)]
    struct Old(#[serde(deserialize_with = "object")] Candidate);
    #[derive(Deserialize)]
    struct Link(#[serde(deserialize_with = "object")] Document);

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Input {
        predecessors: Vec<Old>,
        drive_links: Vec<Link>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Candidate {
        id: String,
        owned: bool,
        present: bool,
        replacement: bool,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Document {
        source_id: String,
        expected_document_id: Option<String>,
        observed_document_id: Option<String>,
    }

    fn valid_id(id: &str) -> bool {
        id.len() <= MAX_ID_BYTES && !id.chars().any(char::is_control)
    }

    pub fn run(input: impl Read, mut output: impl Write) -> Option<()> {
        let mut data = Vec::new();
        input
            .take(MAX_BYTES as u64 + 1)
            .read_to_end(&mut data)
            .ok()?;
        if data.len() > MAX_BYTES {
            return None;
        }
        let Request(input) = serde_json::from_slice(&data).ok()?;
        if input.predecessors.len() > MAX_ITEMS || input.drive_links.len() > MAX_ITEMS {
            return None;
        }
        let mut predecessors = Vec::with_capacity(input.predecessors.len());
        for Old(source) in &input.predecessors {
            if source.id.is_empty() || !valid_id(&source.id) {
                return None;
            }
            predecessors.push(Predecessor {
                id: &source.id,
                owned: source.owned,
                present: source.present,
                replacement: source.replacement,
            });
        }
        let mut drive_links = Vec::with_capacity(input.drive_links.len());
        for Link(link) in &input.drive_links {
            let expected = link.expected_document_id.as_deref();
            let observed = link.observed_document_id.as_deref();
            if link.source_id.is_empty()
                || !valid_id(&link.source_id)
                || !expected.into_iter().chain(observed).all(valid_id)
            {
                return None;
            }
            drive_links.push(DriveLink {
                source_id: &link.source_id,
                expected_document_id: expected,
                observed_document_id: observed,
            });
        }
        let answer = match plan(&predecessors, &drive_links) {
            Ok(steps) => {
                let steps: Vec<_> = steps
                    .into_iter()
                    .map(|step| {
                        let (kind, id) = match step {
                            Step::VerifyDeleteThenDetach(id) => ("verify_delete_then_detach", id),
                            Step::DetachAbsent(id) => ("detach_absent", id),
                        };
                        json!({"kind": kind, "id": id})
                    })
                    .collect();
                json!({"status": "ok", "steps": steps})
            }
            Err(reason) => {
                let reason = match reason {
                    Hold::InvalidObservation => "invalid_observation",
                    Hold::UnverifiedReplacementLink => "unverified_replacement_link",
                };
                json!({"status": "hold", "reason": reason})
            }
        };
        serde_json::to_writer(&mut output, &answer).ok()?;
        output.write_all(b"\n").ok()?;
        output.flush().ok()
    }
}

fn reconcile_receipt(input: impl io::Read, mut output: impl io::Write) -> Option<()> {
    use std::io::Read as _;

    use memory_rust_catalog::sync_recovery::{
        MAX_RECONCILIATION_CANDIDATES, MatchEvidence, reconciliation_candidate,
    };
    use serde::Deserialize;

    // The production request never includes account identifiers, title, path,
    // text, or source IDs. Limit bytes before parsing and reject extra fields.
    #[derive(Deserialize)]
    struct Request(#[serde(deserialize_with = "cleanup_wire::object")] Ordinals);
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Ordinals {
        version: u8,
        evidence: Vec<u8>,
    }

    const MAX_WIRE: usize = 256;
    let mut packet = Vec::new();
    input
        .take(MAX_WIRE as u64 + 1)
        .read_to_end(&mut packet)
        .ok()?;
    if packet.len() > MAX_WIRE {
        return None;
    }
    let Request(request) = serde_json::from_slice(&packet).ok()?;
    if request.version != 1 || request.evidence.len() > MAX_RECONCILIATION_CANDIDATES {
        return None;
    }
    let evidence = request
        .evidence
        .into_iter()
        .map(|value| match value {
            0 => Some(MatchEvidence::NoMatch),
            1 => Some(MatchEvidence::ExactUnclaimed),
            2 => Some(MatchEvidence::ExactClaimed),
            3 => Some(MatchEvidence::Unreadable),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    let candidate = reconciliation_candidate(&evidence).ok()?;
    let reply = serde_json::json!({"version": 1, "candidate": candidate});
    writeln!(output, "{reply}").ok()?;
    output.flush().ok()
}

#[path = "../sync_inventory_policy.rs"]
mod sync_inventory_policy;

fn inventory_receipt(input: impl io::Read, mut output: impl io::Write) -> Option<()> {
    use serde::Deserialize;
    use std::io::Read as _;

    // Only ordinal evidence from the existing inventory and local journal.
    // No provider IDs, payloads, auth, or actual provider operation.
    #[derive(Deserialize)]
    struct Request(#[serde(deserialize_with = "cleanup_wire::object")] Inventory);
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Inventory {
        version: u8,
        facts: Vec<(Option<bool>, u8)>,
        groups: Vec<Vec<usize>>,
    }

    const MAX_ROWS: usize = 16_384;
    const MAX_WIRE: usize = 512 * 1024;
    let mut packet = Vec::new();
    input
        .take(MAX_WIRE as u64 + 1)
        .read_to_end(&mut packet)
        .ok()?;
    if packet.len() > MAX_WIRE {
        return None;
    }
    let Request(request) = serde_json::from_slice(&packet).ok()?;
    if request.version != 1 || request.facts.len() > MAX_ROWS || request.groups.len() > MAX_ROWS {
        return None;
    }

    let facts = request
        .facts
        .iter()
        .map(|&(readiness, drive)| sync_inventory_policy::observation(readiness, drive))
        .collect::<Option<Vec<_>>>()?;
    let states: Vec<_> = facts.iter().map(|item| item.state).collect();

    let mut seen = vec![false; request.facts.len()];
    let mut recover = Vec::with_capacity(request.groups.len());
    for group in request.groups {
        if group.is_empty() {
            return None;
        }
        let mut complete = true;
        for row in group {
            if std::mem::replace(seen.get_mut(row)?, true) {
                return None;
            }
            complete &= facts[row].exact;
        }
        recover.push(complete);
    }
    if !seen.into_iter().all(|covered| covered) {
        return None;
    }
    let reply = serde_json::json!({"version": 1, "states": states, "recover": recover});
    writeln!(output, "{reply}").ok()?;
    output.flush().ok()
}

#[path = "memory-rust-sync-clock/queue_order_wire.rs"]
mod queue_order_wire;

#[path = "memory-rust-sync-clock/dispatch_journal_wire.rs"]
mod dispatch_journal_wire;

#[path = "memory-rust-sync-clock/inventory_journal_wire.rs"]
mod inventory_journal_wire;

#[cfg(target_os = "linux")]
#[path = "memory-rust-sync-clock/adopt_retained_wire.rs"]
mod adopt_retained_wire;

#[cfg(target_os = "linux")]
#[path = "memory-rust-sync-clock/claim_markdown_wire.rs"]
mod claim_markdown_wire;

#[cfg(target_os = "linux")]
#[path = "memory-rust-sync-clock/append_fresh_wire.rs"]
mod append_fresh_wire;
#[cfg(target_os = "linux")]
#[path = "memory-rust-sync-clock/checkpoint_wait_wire.rs"]
mod checkpoint_wait_wire;

#[cfg(target_os = "linux")]
#[path = "memory-rust-sync-clock/mapped_failure_wire.rs"]
mod mapped_failure_wire;

#[cfg(target_os = "linux")]
#[path = "memory-rust-sync-clock/pending_revision_wire.rs"]
mod pending_revision_wire;

#[cfg(target_os = "linux")]
#[path = "memory-rust-sync-clock/successor_wire.rs"]
mod successor_wire;

#[cfg(target_os = "linux")]
#[path = "memory-rust-sync-clock/supersede_unsent_wire.rs"]
mod supersede_unsent_wire;

#[cfg(target_os = "linux")]
#[path = "memory-rust-sync-clock/finish_cleanup_wire.rs"]
mod finish_cleanup_wire;

#[cfg(target_os = "linux")]
#[path = "memory-rust-sync-clock/mapped_inventory_wire.rs"]
mod mapped_inventory_wire;

#[cfg(target_os = "linux")]
#[path = "memory-rust-sync-clock/archive_queue_wire.rs"]
mod archive_queue_wire;
#[cfg(target_os = "linux")]
#[path = "memory-rust-sync-clock/failure_journal_wire.rs"]
mod failure_journal_wire;
#[cfg(target_os = "linux")]
#[path = "memory-rust-sync-clock/read_retry_wire.rs"]
mod read_retry_wire;

#[cfg(target_os = "linux")]
#[path = "memory-rust-sync-clock/archive_queue_refresh_wire.rs"]
mod archive_queue_refresh_wire;

#[cfg(target_os = "linux")]
#[path = "memory-rust-sync-clock/register_upload_wire.rs"]
mod register_upload_wire;

#[cfg(target_os = "linux")]
#[path = "memory-rust-sync-clock/link_ready_wire.rs"]
mod link_ready_wire;

#[cfg(target_os = "linux")]
#[path = "memory-rust-sync-clock/docs_enable_wire.rs"]
mod docs_enable_wire;
#[cfg(target_os = "linux")]
#[path = "memory-rust-sync-clock/docs_ready_inventory_wire.rs"]
mod docs_ready_inventory_wire;

#[cfg(target_os = "linux")]
#[path = "memory-rust-sync-clock/adopt_docs_repair_wire.rs"]
mod adopt_docs_repair_wire;
#[cfg(target_os = "linux")]
#[path = "memory-rust-sync-clock/confirm_docs_write_wire.rs"]
mod confirm_docs_write_wire;
#[cfg(target_os = "linux")]
#[path = "memory-rust-sync-clock/finish_docs_index_wire.rs"]
mod finish_docs_index_wire;
#[cfg(target_os = "linux")]
#[path = "memory-rust-sync-clock/finish_docs_written_wire.rs"]
mod finish_docs_written_wire;
#[cfg(target_os = "linux")]
#[path = "memory-rust-sync-clock/reserve_docs_repair_model_wire.rs"]
mod reserve_docs_repair_model_wire;

#[cfg(target_os = "linux")]
#[path = "memory-rust-sync-clock/claim_docs_pending_wire.rs"]
mod claim_docs_pending_wire;

#[cfg(target_os = "linux")]
#[path = "memory-rust-sync-clock/claim_docs_endpoint_wire.rs"]
mod claim_docs_endpoint_wire;

#[cfg(target_os = "linux")]
#[path = "memory-rust-sync-clock/finish_docs_link_wire.rs"]
mod finish_docs_link_wire;

#[cfg(target_os = "linux")]
#[path = "memory-rust-sync-clock/finish_docs_create_wire.rs"]
mod finish_docs_create_wire;

fn main() -> ExitCode {
    let mut args = env::args_os().skip(1);
    match args.next().as_deref().and_then(std::ffi::OsStr::to_str) {
        #[cfg(target_os = "linux")]
        Some("--raw-publication-protocol") if args.next().is_none() => {
            use std::io::Write;
            return match io::stdout()
                .lock()
                .write_all(b"memory-policy4-portable-publication-v1\n")
            {
                Ok(()) => ExitCode::SUCCESS,
                Err(_) => ExitCode::FAILURE,
            };
        }
        #[cfg(target_os = "linux")]
        Some("--first-publication-owner-protocol") if args.next().is_none() => {
            use std::io::Write;
            if !memory_rust_catalog::local_sync_prequeue::supports_current_publication() {
                return ExitCode::FAILURE;
            }
            return match io::stdout()
                .lock()
                .write_all(b"memory-first-publication-owner-v2\n")
            {
                Ok(()) => ExitCode::SUCCESS,
                Err(_) => ExitCode::FAILURE,
            };
        }
        #[cfg(target_os = "linux")]
        Some("--owned-first-publication-v2") => {
            let (Some(fd), None) = (args.next(), args.next()) else {
                return ExitCode::FAILURE;
            };
            return match fd
                .to_str()
                .and_then(|fd| first_publication_run::run(fd, io::stdout().lock()))
            {
                Some(first_publication_run::Disposition::Done) => ExitCode::SUCCESS,
                Some(first_publication_run::Disposition::CleanupPending) => ExitCode::from(
                    memory_rust_catalog::prompt_sync_binding::PUBLICATION_CLEANUP_PENDING_EXIT,
                ),
                Some(first_publication_run::Disposition::UnqualifiedInventory) => {
                    ExitCode::from(79)
                }
                None => ExitCode::FAILURE,
            };
        }
        #[cfg(target_os = "linux")]
        Some("--first-prequeue-protocol") if args.next().is_none() => {
            use std::io::Write;
            if !memory_rust_catalog::local_sync_prequeue::supports_current_publication() {
                return ExitCode::FAILURE;
            }
            return match io::stdout().lock().write_all(b"memory-first-prequeue-v6\n") {
                Ok(()) => ExitCode::SUCCESS,
                Err(_) => ExitCode::FAILURE,
            };
        }
        #[cfg(target_os = "linux")]
        Some("--owned-first-prequeue-v6") => {
            let (Some(fd), None) = (args.next(), args.next()) else {
                return ExitCode::FAILURE;
            };
            return match fd.to_str().and_then(first_publication_entry::prepare) {
                Some(first_publication_entry::Prequeue::Declined) => ExitCode::from(79),
                Some(first_publication_entry::Prequeue::Ready(owner)) => {
                    match first_publication_run::run_reserved(owner, io::stdout().lock()) {
                        Some(first_publication_run::Disposition::Done) => ExitCode::SUCCESS,
                        Some(first_publication_run::Disposition::CleanupPending) => ExitCode::from(
                            memory_rust_catalog::prompt_sync_binding::PUBLICATION_CLEANUP_PENDING_EXIT
                        ),
                        // The local enqueue already committed. Never enter a second sender.
                        _ => ExitCode::FAILURE,
                    }
                }
                None => ExitCode::FAILURE,
            };
        }
        Some("--mask-bounded-assignments") => {
            if args.next().is_none()
                && simple_password_wire::render(io::stdin().lock(), io::stdout().lock()).is_some()
            {
                return ExitCode::SUCCESS;
            }
            return ExitCode::FAILURE;
        }
        Some("--validate-bounded-assignments") => {
            if args.next().is_none()
                && simple_password_wire::run_bounded(io::stdin().lock(), io::stdout().lock())
                    .is_some()
            {
                return ExitCode::SUCCESS;
            }
            return ExitCode::FAILURE;
        }
        Some("--validate-simple-password") => {
            if args.next().is_none()
                && simple_password_wire::run(io::stdin().lock(), io::stdout().lock()).is_some()
            {
                return ExitCode::SUCCESS;
            }
            return ExitCode::FAILURE;
        }
        Some("--mask-provider-assignment-tail") => {
            if args.next().is_none()
                && provider_assignment_wire::run(io::stdin().lock(), io::stdout().lock()).is_some()
            {
                return ExitCode::SUCCESS;
            }
            return ExitCode::FAILURE;
        }
        Some("--mask-provider-url-tail") => {
            if args.next().is_none()
                && provider_url_wire::run(io::stdin().lock(), io::stdout().lock()).is_some()
            {
                return ExitCode::SUCCESS;
            }
            return ExitCode::FAILURE;
        }
        Some("--mask-provider-cookie-tail") => {
            if args.next().is_none()
                && provider_cookie_wire::run(io::stdin().lock(), io::stdout().lock()).is_some()
            {
                return ExitCode::SUCCESS;
            }
            return ExitCode::FAILURE;
        }
        Some("--mask-google-cookie-tail") => {
            if args.next().is_none()
                && google_cookie_wire::render(io::stdin().lock(), io::stdout().lock()).is_some()
            {
                return ExitCode::SUCCESS;
            }
            return ExitCode::FAILURE;
        }
        Some("--validate-google-cookie") => {
            if args.next().is_none()
                && google_cookie_wire::run(io::stdin().lock(), io::stdout().lock()).is_some()
            {
                return ExitCode::SUCCESS;
            }
            return ExitCode::FAILURE;
        }
        Some("--mask-provider-tail") => {
            if args.next().is_none()
                && provider_guard_wire::render(io::stdin().lock(), io::stdout().lock()).is_some()
            {
                return ExitCode::SUCCESS;
            }
            return ExitCode::FAILURE;
        }
        Some("--validate-provider-token") => {
            if args.next().is_none()
                && provider_guard_wire::run(io::stdin().lock(), io::stdout().lock()).is_some()
            {
                return ExitCode::SUCCESS;
            }
            return ExitCode::FAILURE;
        }
        Some("--mask-mixed-profiles") => {
            if args.next().is_none()
                && mixed_profiles_wire::run(io::stdin().lock(), io::stdout().lock()).is_some()
            {
                return ExitCode::SUCCESS;
            }
            return ExitCode::FAILURE;
        }
        Some("--mask-yaml-profile") => {
            if args.next().is_none()
                && yaml_profile_wire::run(io::stdin().lock(), io::stdout().lock()).is_some()
            {
                return ExitCode::SUCCESS;
            }
            return ExitCode::FAILURE;
        }
        Some("--mask-json-credentials") => {
            if args.next().is_none()
                && json_profile_wire::run(io::stdin().lock(), io::stdout().lock()).is_some()
            {
                return ExitCode::SUCCESS;
            }
            return ExitCode::FAILURE;
        }
        Some("--mask-env-profile") => {
            if args.next().is_none()
                && env_profile_wire::run(io::stdin().lock(), io::stdout().lock()).is_some()
            {
                return ExitCode::SUCCESS;
            }
            return ExitCode::FAILURE;
        }
        Some("--prove-ascii-prose-negative") => {
            if args.next().is_some() {
                return ExitCode::from(2);
            }
            return if residual_proof_wire::run(io::stdin().lock(), io::stdout().lock()).is_some() {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(2)
            };
        }
        Some("--prove-no-entropy-runs") => {
            if args.next().is_none()
                && entropy_proof_wire::run(io::stdin().lock(), io::stdout().lock()).is_some()
            {
                return ExitCode::SUCCESS;
            }
            return ExitCode::FAILURE;
        }
        Some("--mask-pem-tail") => {
            if args.next().is_none()
                && pem_guard_wire::render(io::stdin().lock(), io::stdout().lock()).is_some()
            {
                return ExitCode::SUCCESS;
            }
            return ExitCode::FAILURE;
        }
        Some("--validate-pem-key") => {
            if args.next().is_none()
                && pem_guard_wire::run(io::stdin().lock(), io::stdout().lock()).is_some()
            {
                return ExitCode::SUCCESS;
            }
            return ExitCode::FAILURE;
        }
        Some("--validate-yaml-secret-default") => {
            if args.next().is_none()
                && yaml_guard_wire::run(io::stdin().lock(), io::stdout().lock()).is_some()
            {
                return ExitCode::SUCCESS;
            }
            return ExitCode::FAILURE;
        }
        Some("--render-mask-shapes") => {
            if args.next().is_none()
                && mask_shape::run_batch(io::stdin().lock(), io::stdout().lock()).is_some()
            {
                return ExitCode::SUCCESS;
            }
            return ExitCode::FAILURE;
        }
        Some("--render-mask-shape") => {
            if args.next().is_none()
                && mask_shape::run(io::stdin().lock(), io::stdout().lock()).is_some()
            {
                return ExitCode::SUCCESS;
            }
            return ExitCode::FAILURE;
        }
        #[cfg(target_os = "linux")]
        Some("--adopt-sync-retained") => {
            let rest = args.collect::<Vec<_>>();
            let argv = rest
                .iter()
                .map(|arg| arg.to_str())
                .collect::<Option<Vec<_>>>();
            return match argv.as_deref() {
                Some([claim, gate, receipt])
                    if adopt_retained_wire::run(claim, gate, receipt, io::stdout().lock())
                        .is_some() =>
                {
                    ExitCode::SUCCESS
                }
                _ => ExitCode::FAILURE,
            };
        }
        #[cfg(target_os = "linux")]
        Some("--claim-markdown-upload") => {
            let rest = args.collect::<Vec<_>>();
            let arguments = rest
                .iter()
                .map(|arg| arg.to_str())
                .collect::<Option<Vec<_>>>();
            return match arguments.as_deref() {
                Some([claim, gate, callback])
                    if claim_markdown_wire::run(
                        claim,
                        gate,
                        callback,
                        None,
                        io::stdout().lock(),
                    )
                    .is_some() =>
                {
                    ExitCode::SUCCESS
                }
                Some([claim, gate, callback, next_claim, next_callback])
                    if claim_markdown_wire::run(
                        claim,
                        gate,
                        callback,
                        Some((next_claim, next_callback)),
                        io::stdout().lock(),
                    )
                    .is_some() =>
                {
                    ExitCode::SUCCESS
                }
                _ => ExitCode::FAILURE,
            };
        }
        #[cfg(target_os = "linux")]
        Some("--checkpoint-sync-wait") => {
            let rest = args.collect::<Vec<_>>();
            return match rest.as_slice() {
                [packet, gate] => match (packet.to_str(), gate.to_str()) {
                    (Some(packet), Some(gate))
                        if checkpoint_wait_wire::run(packet, gate, io::stdout().lock())
                            .is_some() =>
                    {
                        ExitCode::SUCCESS
                    }
                    _ => ExitCode::FAILURE,
                },
                _ => ExitCode::FAILURE,
            };
        }
        #[cfg(target_os = "linux")]
        Some("--append-fresh-outbound") => {
            let rest = args.collect::<Vec<_>>();
            return match rest.as_slice() {
                [owner, gate, batch] => match (owner.to_str(), gate.to_str(), batch.to_str()) {
                    (Some(owner), Some(gate), Some(batch))
                        if append_fresh_wire::run(
                            owner,
                            gate,
                            batch,
                            None,
                            io::stdout().lock(),
                        )
                        .is_some() =>
                    {
                        ExitCode::SUCCESS
                    }
                    _ => ExitCode::FAILURE,
                },
                [owner, gate, batch, witness] => {
                    match (
                        owner.to_str(),
                        gate.to_str(),
                        batch.to_str(),
                        witness.to_str(),
                    ) {
                        (Some(owner), Some(gate), Some(batch), Some(witness))
                            if append_fresh_wire::run(
                                owner,
                                gate,
                                batch,
                                Some(witness),
                                io::stdout().lock(),
                            )
                            .is_some() =>
                        {
                            ExitCode::SUCCESS
                        }
                        _ => ExitCode::FAILURE,
                    }
                }
                _ => ExitCode::FAILURE,
            };
        }
        #[cfg(target_os = "linux")]
        Some("--supersede-unsent") => {
            let fd = args.next();
            return if args.next().is_none()
                && fd
                    .as_deref()
                    .and_then(std::ffi::OsStr::to_str)
                    .and_then(|fd| supersede_unsent_wire::run(fd, io::stdout().lock()))
                    .is_some()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        #[cfg(target_os = "linux")]
        Some("--pending-revision-capability-v2") => {
            use std::io::Write as _;
            return if args.next().is_none()
                && writeln!(io::stdout().lock(), "memory-sync-pending-revision-v2").is_ok()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        #[cfg(target_os = "linux")]
        Some("--commit-sync-pending-revision-v2") => {
            return match args.next().and_then(|fd| {
                if args.next().is_some() {
                    return None;
                }
                pending_revision_wire::run(fd.to_str()?, io::stdout().lock())
            }) {
                Some(()) => ExitCode::SUCCESS,
                None => ExitCode::FAILURE,
            };
        }
        #[cfg(target_os = "linux")]
        Some("--successor-capability-v1") => {
            use std::io::Write as _;
            return if args.next().is_none()
                && writeln!(io::stdout().lock(), "memory-sync-successor-v1").is_ok()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        #[cfg(target_os = "linux")]
        Some("--prepare-sync-successor") => {
            return match args.next().and_then(|fd| {
                if args.next().is_some() {
                    return None;
                }
                successor_wire::run(fd.to_str()?, io::stdout().lock())
            }) {
                Some(()) => ExitCode::SUCCESS,
                None => ExitCode::FAILURE,
            };
        }
        #[cfg(target_os = "linux")]
        Some("--mapped-failure-capability-v2") => {
            use std::io::Write as _;
            return if args.next().is_none()
                && writeln!(io::stdout().lock(), "memory-mapped-failure-v2").is_ok()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        #[cfg(target_os = "linux")]
        Some("--requeue-mapped-failure") => {
            let fd = args.next();
            return if args.next().is_none()
                && fd
                    .as_deref()
                    .and_then(std::ffi::OsStr::to_str)
                    .and_then(|fd| mapped_failure_wire::run(fd, io::stdout().lock()))
                    .is_some()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        #[cfg(target_os = "linux")]
        Some("--failure-journal-capability-v3") => {
            use std::io::Write as _;
            return if args.next().is_none()
                && writeln!(io::stdout().lock(), "memory-failure-journal-v3").is_ok()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        #[cfg(target_os = "linux")]
        Some("--failure-journal-capability-v4") => {
            use std::io::Write as _;
            return if args.next().is_none()
                && writeln!(io::stdout().lock(), "memory-failure-journal-v4").is_ok()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        #[cfg(target_os = "linux")]
        Some("--failure-journal-capability-v5") => {
            use std::io::Write as _;
            return if args.next().is_none()
                && writeln!(io::stdout().lock(), "memory-failure-journal-v5").is_ok()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        #[cfg(target_os = "linux")]
        Some("--failure-journal-capability-v6") => {
            use std::io::Write as _;
            return if args.next().is_none()
                && writeln!(io::stdout().lock(), "memory-failure-journal-v6").is_ok()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        #[cfg(target_os = "linux")]
        Some("--archive-queue-capability-v1") => {
            use std::io::Write as _;
            return if args.next().is_none()
                && writeln!(io::stdout().lock(), "memory-archive-queue-v1").is_ok()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        #[cfg(target_os = "linux")]
        Some("--observe-sync-read-retry") => {
            let fd = args.next();
            return if args.next().is_none()
                && fd
                    .as_deref()
                    .and_then(std::ffi::OsStr::to_str)
                    .and_then(|fd| read_retry_wire::run(fd, io::stdout().lock()))
                    .is_some()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        #[cfg(target_os = "linux")]
        Some("--select-archive-queue") => {
            let fd = args.next();
            return if args.next().is_none()
                && fd
                    .as_deref()
                    .and_then(std::ffi::OsStr::to_str)
                    .and_then(|fd| archive_queue_wire::run(fd, io::stdout().lock()))
                    .is_some()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        #[cfg(target_os = "linux")]
        Some("--archive-queue-refresh-capability-v1") => {
            use std::io::Write as _;
            return if args.next().is_none()
                && writeln!(io::stdout().lock(), "memory-archive-queue-refresh-v1").is_ok()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        #[cfg(target_os = "linux")]
        Some("--refresh-archive-queue") => {
            let fd = args.next();
            return if args.next().is_none()
                && fd
                    .as_deref()
                    .and_then(std::ffi::OsStr::to_str)
                    .and_then(|fd| archive_queue_refresh_wire::run(fd, io::stdout().lock()))
                    .is_some()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        #[cfg(target_os = "linux")]
        Some("--archive-queue-admission-capability-v1") => {
            use std::io::Write as _;
            return if args.next().is_none()
                && writeln!(io::stdout().lock(), "memory-archive-queue-admission-v1").is_ok()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        #[cfg(target_os = "linux")]
        Some("--admit-archive-queue") => {
            let fd = args.next();
            return if args.next().is_none()
                && fd
                    .as_deref()
                    .and_then(std::ffi::OsStr::to_str)
                    .and_then(|fd| {
                        archive_queue_refresh_wire::run_admission(fd, io::stdout().lock())
                    })
                    .is_some()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        #[cfg(target_os = "linux")]
        Some("--archive-run-result-capability-v1") => {
            use std::io::Write as _;
            return if args.next().is_none()
                && writeln!(io::stdout().lock(), "memory-archive-run-result-v1").is_ok()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        #[cfg(target_os = "linux")]
        Some("--archive-run-result") => {
            let fd = args.next();
            return if args.next().is_none()
                && fd
                    .as_deref()
                    .and_then(std::ffi::OsStr::to_str)
                    .and_then(|fd| {
                        archive_queue_refresh_wire::run_result_status(fd, io::stdout().lock())
                    })
                    .is_some()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        #[cfg(target_os = "linux")]
        Some("--record-sync-failure-bound") => {
            let rest = args.collect::<Vec<_>>();
            return match rest.as_slice() {
                [packet, gate] => match (packet.to_str(), gate.to_str()) {
                    (Some(packet), Some(gate))
                        if failure_journal_wire::run_bound(packet, gate, io::stdout().lock())
                            .is_some() =>
                    {
                        ExitCode::SUCCESS
                    }
                    _ => ExitCode::FAILURE,
                },
                _ => ExitCode::FAILURE,
            };
        }
        #[cfg(target_os = "linux")]
        Some("--record-sync-failure") => {
            let fd = args.next();
            return if args.next().is_none()
                && fd
                    .as_deref()
                    .and_then(std::ffi::OsStr::to_str)
                    .and_then(|fd| failure_journal_wire::run(fd, io::stdout().lock()))
                    .is_some()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        #[cfg(target_os = "linux")]
        Some("--cleanup-detach-capability-v3") => {
            use std::io::Write as _;
            return if args.next().is_none()
                && writeln!(io::stdout().lock(), "memory-cleanup-detach-v3").is_ok()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        #[cfg(target_os = "linux")]
        Some("--cleanup-detach-capability-v4") => {
            use std::io::Write as _;
            return if args.next().is_none()
                && writeln!(io::stdout().lock(), "memory-cleanup-detach-v4").is_ok()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        #[cfg(target_os = "linux")]
        Some("--finish-sync-cleanup") => {
            let fd = args.next();
            return if args.next().is_none()
                && fd
                    .as_deref()
                    .and_then(std::ffi::OsStr::to_str)
                    .and_then(|fd| finish_cleanup_wire::run(fd, io::stdout().lock()))
                    .is_some()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        #[cfg(target_os = "linux")]
        Some("--commit-mapped-inventory") => {
            let fd = args.next();
            return if args.next().is_none()
                && fd
                    .as_deref()
                    .and_then(std::ffi::OsStr::to_str)
                    .and_then(|fd| mapped_inventory_wire::run(fd, io::stdout().lock()))
                    .is_some()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        #[cfg(target_os = "linux")]
        Some("--register-sync-upload") => {
            let fd = args.next();
            return if args.next().is_none()
                && fd
                    .as_deref()
                    .and_then(std::ffi::OsStr::to_str)
                    .and_then(|fd| register_upload_wire::run(fd, io::stdout().lock()))
                    .is_some()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        #[cfg(target_os = "linux")]
        Some("--link-sync-ready-bound") => {
            let rest = args.collect::<Vec<_>>();
            return match rest.as_slice() {
                [packet, gate] => match (packet.to_str(), gate.to_str()) {
                    (Some(packet), Some(gate))
                        if link_ready_wire::run_bound(packet, gate, io::stdout().lock())
                            .is_some() =>
                    {
                        ExitCode::SUCCESS
                    }
                    _ => ExitCode::FAILURE,
                },
                _ => ExitCode::FAILURE,
            };
        }
        #[cfg(target_os = "linux")]
        Some("--link-sync-ready") => {
            let fd = args.next();
            return if args.next().is_none()
                && fd
                    .as_deref()
                    .and_then(std::ffi::OsStr::to_str)
                    .and_then(|fd| link_ready_wire::run(fd, io::stdout().lock()))
                    .is_some()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        #[cfg(target_os = "linux")]
        Some("--finish-docs-create") => {
            let fd = args.next();
            return if args.next().is_none()
                && fd
                    .as_deref()
                    .and_then(std::ffi::OsStr::to_str)
                    .and_then(|fd| finish_docs_create_wire::run(fd, io::stdout().lock()))
                    .is_some()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        #[cfg(target_os = "linux")]
        Some("--finish-docs-link") => {
            let fd = args.next();
            return if args.next().is_none()
                && fd
                    .as_deref()
                    .and_then(std::ffi::OsStr::to_str)
                    .and_then(|fd| finish_docs_link_wire::run(fd, io::stdout().lock()))
                    .is_some()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        #[cfg(target_os = "linux")]
        Some("--claim-docs-endpoint") => {
            let fd = args.next();
            return if args.next().is_none()
                && fd
                    .as_deref()
                    .and_then(std::ffi::OsStr::to_str)
                    .and_then(|fd| claim_docs_endpoint_wire::run(fd, io::stdout().lock()))
                    .is_some()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        #[cfg(target_os = "linux")]
        Some("--claim-docs-pending") => {
            let fd = args.next();
            return if args.next().is_none()
                && fd
                    .as_deref()
                    .and_then(std::ffi::OsStr::to_str)
                    .and_then(|fd| claim_docs_pending_wire::run(fd, io::stdout().lock()))
                    .is_some()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        #[cfg(target_os = "linux")]
        Some("--refresh-sync-docs-ready-session") => {
            let values = [args.next(), args.next(), args.next()];
            return if args.next().is_none()
                && values
                    .each_ref()
                    .map(|item| item.as_deref().and_then(std::ffi::OsStr::to_str))
                    .into_iter()
                    .collect::<Option<Vec<_>>>()
                    .and_then(|fds| {
                        docs_ready_inventory_wire::session(
                            fds[0],
                            [fds[1], fds[2]],
                            io::stdout().lock(),
                        )
                    })
                    .is_some()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        #[cfg(target_os = "linux")]
        Some("--docs-enable-capability-v1") => {
            if args.next().is_some() {
                return ExitCode::FAILURE;
            }
            println!("memory-docs-enable-v1");
            return ExitCode::SUCCESS;
        }
        #[cfg(target_os = "linux")]
        Some("--commit-docs-enable") => {
            let fd = args.next();
            return if args.next().is_none()
                && fd
                    .as_deref()
                    .and_then(std::ffi::OsStr::to_str)
                    .and_then(|fd| docs_enable_wire::run(fd, 1, io::stdout().lock()))
                    .is_some()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        #[cfg(target_os = "linux")]
        Some("--docs-enable-capability-v2") => {
            if args.next().is_some() {
                return ExitCode::FAILURE;
            }
            println!("memory-docs-enable-v2");
            return ExitCode::SUCCESS;
        }
        #[cfg(target_os = "linux")]
        Some("--normalize-docs-enable") => {
            let fd = args.next();
            return if args.next().is_none()
                && fd
                    .as_deref()
                    .and_then(std::ffi::OsStr::to_str)
                    .and_then(|fd| docs_enable_wire::run(fd, 2, io::stdout().lock()))
                    .is_some()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        #[cfg(target_os = "linux")]
        Some("--docs-ready-writer-capability-v1") => {
            if args.next().is_some() {
                return ExitCode::FAILURE;
            }
            println!("memory-docs-ready-writer-v1");
            return ExitCode::SUCCESS;
        }
        #[cfg(target_os = "linux")]
        Some("--refresh-sync-docs-ready") => {
            let fd = args.next();
            return if args.next().is_none()
                && fd
                    .as_deref()
                    .and_then(std::ffi::OsStr::to_str)
                    .and_then(|fd| docs_ready_inventory_wire::run(fd, io::stdout().lock()))
                    .is_some()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        #[cfg(target_os = "linux")]
        Some("--confirm-docs-write") => {
            let fd = args.next();
            return if args.next().is_none()
                && fd
                    .as_deref()
                    .and_then(std::ffi::OsStr::to_str)
                    .and_then(|fd| confirm_docs_write_wire::run(fd, io::stdout().lock()))
                    .is_some()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        #[cfg(target_os = "linux")]
        Some("--adopt-docs-repair") => {
            return match (args.next(), args.next(), args.next()) {
                (Some(packet), Some(gate), None) => {
                    match packet
                        .to_str()
                        .zip(gate.to_str())
                        .and_then(|(packet, gate)| {
                            adopt_docs_repair_wire::run(packet, gate, io::stdout().lock())
                        }) {
                        Some(()) => ExitCode::SUCCESS,
                        None => ExitCode::FAILURE,
                    }
                }
                _ => ExitCode::FAILURE,
            };
        }
        #[cfg(target_os = "linux")]
        Some("--reserve-docs-repair-model") => {
            return match (args.next(), args.next(), args.next()) {
                (Some(packet), Some(gate), None) => {
                    match packet
                        .to_str()
                        .zip(gate.to_str())
                        .and_then(|(packet, gate)| {
                            reserve_docs_repair_model_wire::run(packet, gate, io::stdout().lock())
                        }) {
                        Some(()) => ExitCode::SUCCESS,
                        None => ExitCode::FAILURE,
                    }
                }
                _ => ExitCode::FAILURE,
            };
        }
        #[cfg(target_os = "linux")]
        Some("--finish-docs-written") => {
            return match (args.next(), args.next(), args.next()) {
                (Some(packet), Some(gate), None) => {
                    match packet
                        .to_str()
                        .zip(gate.to_str())
                        .and_then(|(packet, gate)| {
                            finish_docs_written_wire::run(packet, gate, io::stdout().lock())
                        }) {
                        Some(()) => ExitCode::SUCCESS,
                        None => ExitCode::FAILURE,
                    }
                }
                _ => ExitCode::FAILURE,
            };
        }
        #[cfg(target_os = "linux")]
        Some("--finish-docs-index") => {
            return match (args.next(), args.next(), args.next()) {
                (Some(packet), Some(gate), None) => {
                    match packet
                        .to_str()
                        .zip(gate.to_str())
                        .and_then(|(packet, gate)| {
                            finish_docs_index_wire::run(packet, gate, io::stdout().lock())
                        }) {
                        Some(()) => ExitCode::SUCCESS,
                        None => ExitCode::FAILURE,
                    }
                }
                _ => ExitCode::FAILURE,
            };
        }
        Some("--inventory-journal") => {
            return if args.next().is_none()
                && inventory_journal_wire::run(io::stdin().lock(), io::stdout().lock()).is_some()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        Some("--dispatch-journal") => {
            return if args.next().is_none()
                && dispatch_journal_wire::run(io::stdin().lock(), io::stdout().lock()).is_some()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        Some(
            mode @ ("--plan-cleanup"
            | "--reconcile-receipt"
            | "--inventory-readiness"
            | "--queue-order"
            | "--upload-holds"),
        ) => {
            if args.next().is_some() {
                return ExitCode::FAILURE;
            }
            let input = io::stdin().lock();
            let output = io::stdout().lock();
            let result = match mode {
                "--plan-cleanup" => cleanup_wire::run(input, output),
                "--reconcile-receipt" => reconcile_receipt(input, output),
                "--queue-order" => queue_order_wire::run(input, output),
                "--upload-holds" => queue_order_wire::run_holds(input, output),
                _ => inventory_receipt(input, output),
            };
            return if result.is_some() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        _ => {}
    }
    match run() {
        Some(Answer::Idle) => println!("idle"),
        Some(Answer::Due(value)) if value.is_finite() && value >= 0.0 => println!("due {value:?}"),
        Some(Answer::Prepare(true)) => println!("prepare"),
        Some(Answer::Prepare(false)) => println!("unchanged"),
        _ => return ExitCode::FAILURE,
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::PREPARE;
    use memory_rust_catalog::archive_clock::QUERY;
    use rusqlite::Connection;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[test]
    fn reconciliation_wire_is_bounded_and_fail_closed() {
        for (evidence, expected) in [
            ("[0,1]", "1"),
            ("[1,1]", "null"),
            ("[1,2]", "null"),
            ("[1,3]", "null"),
            ("[]", "null"),
        ] {
            let request = format!(r#"{{"version":1,"evidence":{evidence}}}"#);
            let mut output = Vec::new();
            assert_eq!(
                super::reconcile_receipt(request.as_bytes(), &mut output),
                Some(())
            );
            assert_eq!(
                String::from_utf8(output).unwrap(),
                format!("{{\"candidate\":{expected},\"version\":1}}\n")
            );
        }
        for request in [
            r#"{"version":1,"evidence":[true]}"#.to_string(),
            r#"{"version":1,"evidence":[4]}"#.to_string(),
            r#"{"version":1,"version":1,"evidence":[1]}"#.to_string(),
            r#"{"version":2,"evidence":[1]}"#.to_string(),
            r#"{"version":1,"evidence":[1],"text":"unknown"}"#.to_string(),
            "[1,[1]]".to_string(),
            format!(r#"{{"version":1,"evidence":[{}0]}}"#, "0,".repeat(50)),
            " ".repeat(257),
        ] {
            let mut output = Vec::new();
            assert_eq!(
                super::reconcile_receipt(request.as_bytes(), &mut output),
                None
            );
            assert!(output.is_empty());
        }
    }

    #[test]
    fn inventory_wire_rejects_incomplete_or_ambiguous_partitions() {
        for request in [
            r#"{"version":1,"facts":[[true,0]],"groups":[[0],[0]]}"#,
            r#"{"version":1,"facts":[[true,0]],"groups":[[1]]}"#,
            r#"{"version":1,"facts":[[true,0]],"groups":[[]]}"#,
            r#"{"version":1,"facts":[[true,0],[true,0]],"groups":[[0]]}"#,
            r#"{"version":1,"facts":[[true,0]],"groups":[],"groups":[[0]]}"#,
            r#"{"version":1,"facts":[[true,3]],"groups":[[0]]}"#,
            r#"{"version":1,"facts":[[null,2]],"groups":[[0]]}"#,
            r#"{"version":1,"facts":[[1,0]],"groups":[[0]]}"#,
            r#"[1,[[true,0]],[[0]]]"#,
        ] {
            let mut output = Vec::new();
            assert_eq!(
                super::inventory_receipt(request.as_bytes(), &mut output),
                None
            );
            assert!(output.is_empty());
        }
    }

    #[test]
    fn cleanup_plan_clock_preserves_parent_fence_and_retry() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(include_str!("../../tests/fixtures/import_writer_v3.sql"))
            .unwrap();
        db.execute_batch(
            r#"INSERT INTO settings VALUES
                ('tui_auto_sync','true'),('notebook_id','"fixture"'),
                ('cold_archive_enabled','true'),('docs_web_session','{}'),
                ('cold_archive_plan','{"parents":["P"],"children":["C"],"cleanup":1}');
               UPDATE settings SET value='{"fixture":true}' WHERE key='docs_web_session';
               INSERT INTO segments(id,state,revision,created_at,content_hash)
                 VALUES('P','sealed',1,'2026',''),('C','sealed',1,'2026','digest');
               INSERT INTO sync_jobs(id,segment_id,revision,title,stage,next_attempt)
                 VALUES(1,'C',1,'fixture','cleanup',123);"#,
        )
        .unwrap();
        let tx = db.transaction().unwrap();
        assert_eq!(super::deadline(&tx, 3), Some(Some(123.0)));
        tx.execute("UPDATE sync_jobs SET stage='done'", []).unwrap();
        assert_eq!(super::deadline(&tx, 3), Some(None));
        tx.execute(
            "UPDATE settings SET value=? WHERE key='cold_archive_plan'",
            [r#"{"parents":["P"],"children":["C"]}"#],
        )
        .unwrap();
        assert_eq!(
            super::deadline(&tx, 3),
            None,
            "pre-cleanup readiness still needs the authoritative clock"
        );
        tx.execute(
            "UPDATE settings SET value=? WHERE key='cold_archive_plan'",
            [r#"{"parents":[1],"children":["C"],"cleanup":1}"#],
        )
        .unwrap();
        assert_eq!(
            super::deadline(&tx, 3),
            None,
            "malformed ownership information must fall back"
        );
    }

    #[test]
    fn sparse_publishable_history_skips_private_message_sweep() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(include_str!("../../tests/fixtures/import_writer_v3.sql"))
            .unwrap();
        db.execute_batch(
            "INSERT INTO conversations(id,external_id,platform,account,models)
               VALUES('local','dot:fixture','chatgpt','synthetic','[]'),
                     ('ordinary','fixture','chatgpt','synthetic','[]');
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<10000)
               INSERT INTO messages(id,conversation_id,native_id,sequence,role,kind,text,content_hash)
               SELECT 'm'||i,'local','n'||i,i,'user','text','fixture','digest' FROM n;
             INSERT INTO messages(id,conversation_id,native_id,sequence,role,kind,text,content_hash)
               VALUES('ordinary-message','ordinary','ordinary',1,'user','text','fixture','digest');",
        )
        .unwrap();
        let callbacks = Arc::new(AtomicUsize::new(0));
        let observed = callbacks.clone();
        db.progress_handler(
            100,
            Some(move || {
                observed.fetch_add(1, Ordering::Relaxed);
                false
            }),
        );
        for assigned in [false, true] {
            if assigned {
                db.execute_batch(
                    "INSERT INTO segments(id,state,revision,created_at,content_hash)
                       VALUES('S','sealed',1,'2026','digest');
                     INSERT INTO segment_messages VALUES('S','ordinary-message',0);
                     INSERT INTO source_map VALUES('S','source',1);
                     INSERT INTO source_receipts VALUES('source','S',1,3,'sha','2026','ready');",
                )
                .unwrap();
            }
            callbacks.store(0, Ordering::Relaxed);
            assert_eq!(
                db.query_row(PREPARE, [], |row| row.get::<_, bool>(0))
                    .unwrap(),
                !assigned
            );
            let steps = callbacks.load(Ordering::Relaxed) * 100;
            assert!(
                steps < 2_000,
                "sparse prepare used at least {steps} VM steps"
            );

            callbacks.store(0, Ordering::Relaxed);
            let checked: (bool, Option<f64>, bool) = db
                .query_row(QUERY, rusqlite::params![3, "{}", "[]"], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
                .unwrap();
            assert_eq!(checked, (!assigned, None, false));
            let steps = callbacks.load(Ordering::Relaxed) * 100;
            // The queued legacy-ownership check may still inspect old Dot rows.
            assert!(
                steps < 100_000,
                "sparse automatic check used at least {steps} VM steps"
            );
        }
    }

    #[test]
    fn full_candidate_sample_cannot_hide_work_after_the_sample() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(include_str!("../../tests/fixtures/import_writer_v3.sql"))
            .unwrap();
        db.execute_batch(
            "INSERT INTO conversations(id,external_id,platform,account,models)
               VALUES('ordinary','fixture','chatgpt','synthetic','[]');
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<33)
               INSERT INTO messages(id,conversation_id,native_id,sequence,role,kind,text,content_hash)
               SELECT printf('m%03d',i),'ordinary','n'||i,i,'user','text','fixture','digest' FROM n;
             INSERT INTO segments(id,state,revision,created_at,content_hash)
                 VALUES('S','sealed',1,'2026','digest');
             INSERT INTO segment_messages SELECT 'S',id,sequence FROM messages;
             INSERT INTO source_map VALUES('S','source',1);
             INSERT INTO source_receipts VALUES('source','S',1,3,'sha','2026','ready');",
        ).unwrap();
        assert!(
            !db.query_row(PREPARE, [], |row| row.get::<_, bool>(0))
                .unwrap()
        );
        db.execute(
            "INSERT INTO messages(id,conversation_id,native_id,sequence,role,kind,text,content_hash)
             VALUES('z-tail','ordinary','tail',34,'user','text','fixture','digest')",
            [],
        ).unwrap();
        assert!(
            db.query_row(PREPARE, [], |row| row.get::<_, bool>(0))
                .unwrap()
        );
        let checked: bool = db
            .query_row(QUERY, rusqlite::params![3, "{}", "[]"], |row| row.get(0))
            .unwrap();
        assert!(checked);
    }

    #[test]
    fn prepare_does_not_sweep_local_only_message_history() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(include_str!("../../tests/fixtures/import_writer_v3.sql"))
            .unwrap();
        db.execute_batch(
            "INSERT INTO conversations(id,external_id,platform,account,models)
               VALUES('local','dot:fixture','chatgpt','synthetic','[]');
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<10000)
               INSERT INTO messages(id,conversation_id,native_id,sequence,role,kind,text,content_hash)
               SELECT 'm'||i,'local','n'||i,i,'user','text','fixture','digest' FROM n;",
        )
        .unwrap();
        let callbacks = Arc::new(AtomicUsize::new(0));
        let observed = callbacks.clone();
        db.progress_handler(
            100,
            Some(move || {
                observed.fetch_add(1, Ordering::Relaxed);
                false
            }),
        );
        assert!(
            !db.query_row(PREPARE, [], |row| row.get::<_, bool>(0))
                .unwrap()
        );
        let steps = callbacks.load(Ordering::Relaxed) * 100;
        assert!(
            steps < 2_000,
            "local-only preparation used at least {steps} VM steps"
        );
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "memory-rust-sync-clock/first_publication_policy.rs"]
mod first_publication_policy;

#[cfg(target_os = "linux")]
#[path = "memory-rust-sync-clock/first_publication_entry.rs"]
mod first_publication_entry;

#[cfg(target_os = "linux")]
#[path = "memory-rust-sync-clock/first_publication_run.rs"]
mod first_publication_run;
