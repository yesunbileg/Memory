//! One bounded scalar DTO on stdin; no archive, provider, or terminal control.
#![forbid(unsafe_code)]

use memory_rust_catalog::sync_decision::{
    Access, Action, Archive, Binding, Decision, Docs, Input, Local, LocalStatus, Mode, Need,
    Reason, Recovery, Schedule, decide,
};
use memory_rust_catalog::sync_queue::{hold_lineages, retry};
use memory_rust_catalog::sync_recovery::{
    MAX_RECONCILIATION_CANDIDATES, MatchEvidence, reconciliation_candidate,
};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::io::{self, Read, Write};
use std::process::ExitCode;

const VERSION: u64 = 1;
const MAX_REQUEST: usize = 4096;
const MAX_HOLD_REQUEST: usize = 160 * 1024;
const INVALID: &str = "invalid_request";
type WireResult<T> = Result<T, &'static str>;

fn object_request(data: &[u8]) -> WireResult<Map<String, Value>> {
    let dto: Map<String, Value> = serde_json::from_slice(data).map_err(|_| INVALID)?;
    let text = std::str::from_utf8(data).map_err(|_| INVALID)?;
    // The v1 vocabulary consists entirely of literal ASCII keys/enum strings.
    // Refuse escapes and duplicate member names before interpreting any facts.
    if text.contains('\\') {
        return Err(INVALID);
    }
    let mut seen = BTreeSet::new();
    let mut parts = text.split('"').skip(1);
    while let (Some(name), Some(after)) = (parts.next(), parts.next()) {
        if after.trim_start().starts_with(':') && !seen.insert(name) {
            return Err(INVALID);
        }
    }
    Ok(dto)
}

fn request(data: &[u8]) -> WireResult<Input> {
    let dto = object_request(data)?;
    // All 17 keys are required; optional values are explicitly null/unknown.
    if dto.len() != 17 {
        return Err(INVALID);
    }
    let get = |name: &str| dto.get(name).ok_or(INVALID);
    let string = |name: &str| get(name)?.as_str().ok_or(INVALID);
    let integer = |name: &str| get(name)?.as_u64().ok_or(INVALID);
    let optional_count = |name: &str| match get(name)? {
        Value::Null => Ok(None),
        other => other.as_u64().map(Some).ok_or(INVALID),
    };
    let schedule = |name: &str| match get(name)? {
        Value::Null => Ok(Schedule::None),
        Value::String(value) if value == "unknown" => Ok(Schedule::Unknown),
        other => other.as_f64().map(Schedule::At).ok_or(INVALID),
    };
    if integer("version")? != VERSION {
        return Err("unsupported_version");
    }
    Ok(Input {
        mode: match string("mode")? {
            "automatic" => Mode::Automatic,
            "manual" => Mode::Manual,
            _ => return Err(INVALID),
        },
        now: get("now")?.as_f64().ok_or(INVALID)?,
        archive: match string("archive")? {
            "readable" => Archive::Readable,
            "busy" => Archive::Busy,
            "unavailable" => Archive::Unavailable,
            _ => return Err(INVALID),
        },
        local: Local {
            status: match string("local_status")? {
                "pending" => LocalStatus::Pending,
                "up_to_date" => LocalStatus::UpToDate,
                "no_sources" => LocalStatus::NoSources,
                "unknown" => LocalStatus::Unknown,
                _ => return Err(INVALID),
            },
            unassigned_messages: integer("unassigned_messages")?,
            pending_conversations: integer("pending_conversations")?,
            pending_jobs: integer("pending_jobs")?,
            eligible_sources: optional_count("eligible_sources")?,
            recovery: match string("recovery")? {
                "none" => Recovery::None,
                "missing_only" => Recovery::MissingOnly,
                "in_flight" => Recovery::InFlight,
                "unknown" => Recovery::Unknown,
                _ => return Err(INVALID),
            },
            import_failures: optional_count("import_failures")?,
        },
        binding: match string("binding")? {
            "bound" => Binding::Bound,
            "unbound" => Binding::Unbound,
            "unknown" => Binding::Unknown,
            _ => return Err(INVALID),
        },
        opted_in: match get("opted_in")? {
            Value::Null => None,
            other => Some(other.as_bool().ok_or(INVALID)?),
        },
        schedule: schedule("auto_due")?,
        manual_schedule: schedule("manual_due")?,
        notebook: access(string("notebook_access")?)?,
        docs: match string("docs_access")? {
            "not_needed" => Docs::NotNeeded,
            "route_unknown" => Docs::RouteUnknown,
            other => Docs::Required(access(other)?),
        },
    })
}

fn access(value: &str) -> WireResult<Access> {
    Ok(match value {
        // IPC cannot verify provider permissions; do not admit a caller's assertion.
        "verified" => return Err("untrusted_access_claim"),
        "unknown" => Access::Unknown,
        "auth_required" => Access::AuthRequired,
        "account_mismatch" => Access::AccountMismatch,
        "read_only" => Access::ReadOnly,
        "unavailable" => Access::Unavailable,
        _ => return Err(INVALID),
    })
}

fn response(decision: Decision) -> WireResult<Value> {
    let action = match decision.action {
        Action::Due => return Err("untrusted_access_claim"),
        Action::NoOp => "no_op",
        Action::Blocked => "blocked",
        Action::Reconcile => "reconcile",
        Action::Unknown => "unknown",
    };
    let need = match decision.local_need {
        Need::Pending => "pending",
        Need::Reconcile => "reconcile",
        Need::NoKnownWork => "no_known_work",
        Need::Unknown => "unknown",
    };
    let reason = match decision.reason {
        Reason::LocalWork => return Err("untrusted_access_claim"),
        Reason::NotOptedIn => "not_opted_in",
        Reason::RetryLater => "retry_later",
        Reason::Idle => "idle",
        Reason::MissingBinding => "missing_binding",
        Reason::BindingUnverified => "binding_unverified",
        Reason::ScheduleUnverified => "schedule_unverified",
        Reason::ArchiveBusy => "archive_busy",
        Reason::ArchiveUnavailable => "archive_unavailable",
        Reason::MissingHold => "missing_hold",
        Reason::ExistingAttempt => "existing_attempt",
        Reason::ManualInventoryCheck => "manual_inventory_check",
        Reason::ScheduledInventoryCheck => "scheduled_inventory_check",
        Reason::LocalStateUnverified => "local_state_unverified",
        Reason::DocsRouteUnverified => "docs_route_unverified",
        Reason::NotebookAccess(access) => match access {
            Access::Verified | Access::Unknown => "notebook_access_unknown",
            Access::AuthRequired => "notebook_auth_required",
            Access::AccountMismatch => "notebook_account_mismatch",
            Access::ReadOnly => "notebook_read_only",
            Access::Unavailable => "notebook_unavailable",
        },
        Reason::DocsAccess(access) => match access {
            Access::Verified | Access::Unknown => "docs_access_unknown",
            Access::AuthRequired => "docs_auth_required",
            Access::AccountMismatch => "docs_account_mismatch",
            Access::ReadOnly => "docs_read_only",
            Access::Unavailable => "docs_unavailable",
        },
    };
    Ok(json!({
        "version": VERSION,
        "advisory_only": true,
        "action": action,
        "reason": reason,
        "local_need": need,
        "next_at": decision.next_at,
        "eligible_sources": decision.eligible_sources,
        "import_failures": decision.import_failures,
    }))
}

fn retry_receipt(data: &[u8]) -> WireResult<Value> {
    let dto = object_request(data)?;
    if dto.len() != 3 {
        return Err(INVALID);
    }
    if dto.get("version").and_then(Value::as_u64) != Some(VERSION) {
        return Err("unsupported_version");
    }
    let bits = dto.get("now_bits").and_then(Value::as_u64).ok_or(INVALID)?;
    let attempts = dto.get("attempts").and_then(Value::as_i64).ok_or(INVALID)?;
    let receipt = retry(f64::from_bits(bits), attempts)?;
    Ok(json!({
        "version": VERSION,
        "attempts": receipt.attempts,
        "next_bits": receipt.next_attempt.to_bits(),
    }))
}

fn hold_receipt(data: &[u8]) -> WireResult<Value> {
    let dto = object_request(data)?;
    if dto.len() != 3 {
        return Err(INVALID);
    }
    if dto.get("version").and_then(Value::as_u64) != Some(VERSION) {
        return Err("unsupported_version");
    }
    let roots = dto.get("roots").and_then(Value::as_array).ok_or(INVALID)?;
    let roots = roots
        .iter()
        .map(|v| v.as_str().ok_or(INVALID))
        .collect::<Result<Vec<_>, _>>()?;
    let edges = dto.get("edges").and_then(Value::as_array).ok_or(INVALID)?;
    let edges = edges
        .iter()
        .map(|v| match v.as_array().map(Vec::as_slice) {
            Some([parent, child]) => Ok((
                parent.as_str().ok_or(INVALID)?,
                child.as_str().ok_or(INVALID)?,
            )),
            _ => Err(INVALID),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let held = hold_lineages(&roots, &edges)?;
    Ok(json!({ "version": VERSION, "held": held }))
}

fn reconcile_receipt(data: &[u8]) -> WireResult<Value> {
    let dto = object_request(data)?;
    if dto.len() != 2 {
        return Err(INVALID);
    }
    if dto.get("version").and_then(Value::as_u64) != Some(VERSION) {
        return Err("unsupported_version");
    }
    let evidence = dto
        .get("evidence")
        .and_then(Value::as_array)
        .ok_or(INVALID)?;
    if evidence.len() > MAX_RECONCILIATION_CANDIDATES {
        return Err("sync_recovery_evidence_limit");
    }
    let candidates: Result<Vec<_>, _> = evidence
        .iter()
        .map(|item| match item.as_u64() {
            Some(0) => Ok(MatchEvidence::NoMatch),
            Some(1) => Ok(MatchEvidence::ExactUnclaimed),
            Some(2) => Ok(MatchEvidence::ExactClaimed),
            Some(3) => Ok(MatchEvidence::Unreadable),
            _ => Err(INVALID),
        })
        .collect();
    Ok(json!({
        "version": VERSION,
        "candidate": reconciliation_candidate(&candidates?)?
    }))
}

fn run() -> WireResult<()> {
    let mut args = std::env::args_os().skip(1);
    let (limit, process): (usize, fn(&[u8]) -> WireResult<Value>) = match args.next() {
        None => (MAX_REQUEST, |data| response(decide(request(data)?)?)),
        Some(option) if option == "--retry-receipt" && args.next().is_none() => {
            (MAX_REQUEST, retry_receipt)
        }
        Some(option) if option == "--reconcile-receipt" && args.next().is_none() => {
            (MAX_REQUEST, reconcile_receipt)
        }
        Some(option) if option == "--upload-holds" && args.next().is_none() => {
            (MAX_HOLD_REQUEST, hold_receipt)
        }
        _ => return Err("invalid_arguments"),
    };
    let mut data = Vec::new();
    io::stdin()
        .lock()
        .take((limit + 1) as u64)
        .read_to_end(&mut data)
        .map_err(|_| "wire_io_error")?;
    if data.len() > limit {
        return Err("request_too_large");
    }
    let result = process(&data)?;
    let mut out = io::stdout().lock();
    writeln!(out, "{result}").map_err(|_| "wire_io_error")?;
    out.flush().map_err(|_| "wire_io_error")
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _ = writeln!(
                io::stderr().lock(),
                "{}",
                json!({"version": VERSION, "error": error})
            );
            ExitCode::from(if error == "wire_io_error" { 1 } else { 2 })
        }
    }
}
