//! Read-only discovery/check/capture preflight worker. Detached modes are available
//! for snapshots; browser modes require a trusted parent holding a live WAL lease.
#![forbid(unsafe_code)]

#[cfg(target_os = "linux")]
#[path = "memory-rust-native-discovery/isolated_stdio.rs"]
mod isolated_stdio;

#[cfg(target_os = "linux")]
#[path = "memory-rust-native-discovery/ordinary_stdio.rs"]
mod ordinary_stdio;

#[cfg(target_os = "linux")]
#[path = "memory-rust-native-discovery/ordinary_registration.rs"]
mod ordinary_registration;

#[cfg(target_os = "linux")]
#[path = "memory-rust-native-discovery/ordinary_install.rs"]
mod ordinary_install;

#[cfg(target_os = "linux")]
#[path = "../catalog_views/live_show.rs"]
mod live_show;

use memory_rust_catalog::{
    native_discovery_envelope::{
        AccountPlanRead, CaptureRead, DiscoveryError, PairedRead, admit_discovery,
        paired_account_plan_requested, paired_capture_requested, paired_check_requested,
        write_discovery_response,
    },
    storage::inspect_detached_snapshot,
};
use rusqlite::{OptionalExtension as _, Transaction};
use std::{
    env,
    fmt::Write as _,
    fs,
    io::{self, Write as _},
    path::Path,
};

#[cfg(target_os = "linux")]
type CatalogResult<T> = Result<T, &'static str>;

const MAX_ID_BYTES: i64 = 64 * 1024;
const ARCHIVE_CHANGED: &str = "archive_changed";

fn matches_detached_identity(path: &Path, expected: &str) -> bool {
    // The existing Python host denies a final-component symlink. Do so
    // before the shared detached guard can canonicalize the path.
    if !fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file()) {
        return false;
    }

    inspect_detached_snapshot(path, |tx| identity_matches(tx, expected)).unwrap_or(false)
}

fn archive_identity(tx: &Transaction<'_>) -> Result<Option<String>, &'static str> {
    let database_json: Option<Option<String>> = tx
        .query_row(
            "SELECT CASE WHEN typeof(value)='text'
                          AND length(CAST(value AS BLOB))<=?1 THEN value END
               FROM main.settings WHERE key='archive_instance_id'",
            [MAX_ID_BYTES],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| ARCHIVE_CHANGED)?;
    match database_json {
        None => Ok(None),
        Some(Some(value)) => serde_json::from_str::<String>(&value)
            .map(Some)
            .map_err(|_| ARCHIVE_CHANGED),
        Some(None) => Err(ARCHIVE_CHANGED),
    }
}

fn identity_matches(tx: &Transaction<'_>, expected: &str) -> Result<bool, &'static str> {
    Ok(archive_identity(tx)?.as_deref() == Some(expected))
}

fn browser_identity(path: &Path, expected: &str) -> Result<bool, &'static str> {
    #[cfg(target_os = "linux")]
    {
        live_show::inspect_leased(path, |tx| identity_matches(tx, expected))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (path, expected);
        Err("archive_unavailable")
    }
}

fn success(archive_id: &str) -> String {
    let mut id = String::new();
    // Match json.dumps(..., separators=(',', ':')) ASCII wire encoding
    // without changing the UTF-8 identity comparison above.
    for unit in serde_json::to_string(archive_id)
        .expect("Rust strings always serialize to JSON")
        .encode_utf16()
    {
        if unit <= 0x7e {
            id.push(char::from(unit as u8));
        } else {
            let _ = write!(id, "\\u{unit:04x}");
        }
    }
    format!(r#"{{"status":"ok","service":"ai-memory","schema":2,"archive_instance_id":{id}}}"#)
}

fn capture_reply(
    path: &Path,
    archive_id: &str,
    request: Result<CaptureRead, memory_rust_catalog::native_discovery_envelope::DiscoveryError>,
) -> String {
    let changed = || format!(r#"{{"error":"{ARCHIVE_CHANGED}"}}"#);
    match request {
        Err(error) => format!(r#"{{"error":"{}"}}"#, error.code()),
        Ok(CaptureRead::ArchiveChanged) => changed(),
        Ok(request) => match browser_identity(path, archive_id) {
            Ok(false) | Err(ARCHIVE_CHANGED | "live_show_archive_changed") => changed(),
            Err(_) => r#"{"error":"archive_unavailable"}"#.to_owned(),
            Ok(true) => match request {
                CaptureRead::ArchiveChanged => changed(),
                CaptureRead::InvalidCapture => r#"{"error":"invalid_payload"}"#.to_owned(),
                CaptureRead::Capture(digest) => {
                    format!(r#"{{"capture":"admitted","sha256":"{digest}"}}"#)
                }
            },
        },
    }
}

fn account_plan_reply(
    path: &Path,
    archive_id: &str,
    request: Result<AccountPlanRead, DiscoveryError>,
) -> String {
    let changed = || format!(r#"{{"error":"{ARCHIVE_CHANGED}"}}"#);
    match request {
        Err(error) => format!(r#"{{"error":"{}"}}"#, error.code()),
        Ok(AccountPlanRead::ArchiveChanged) => changed(),
        Ok(request) => match browser_identity(path, archive_id) {
            Ok(false) | Err(ARCHIVE_CHANGED | "live_show_archive_changed") => changed(),
            Err(_) => r#"{"error":"archive_unavailable"}"#.to_owned(),
            Ok(true) => match request {
                AccountPlanRead::ArchiveChanged => changed(),
                AccountPlanRead::InvalidCapture => r#"{"error":"invalid_payload"}"#.to_owned(),
                AccountPlanRead::Capture { digest, accounts } => {
                    serde_json::json!({"capture": "accounts-v1", "sha256": digest, "accounts": accounts})
                        .to_string()
                }
            },
        },
    }
}

fn main() -> io::Result<()> {
    let args = env::args_os().skip(1).collect::<Vec<_>>();
    #[cfg(unix)]
    if args
        .first()
        .is_some_and(|mode| mode == "--codex-plugin-dispatch")
    {
        use memory_rust_catalog::codex_plugin::{START_FAILURE_MESSAGE, dispatch_from_environment};
        // Fixed first-position mode: appended browser arguments cannot select dispatch.
        let Err(_) = dispatch_from_environment(args.get(1).and_then(|mode| mode.to_str()));
        eprintln!("{START_FAILURE_MESSAGE}");
        std::process::exit(1);
    }
    if args.len() == 1 && args[0] == "--native-discovery-protocol" {
        let mut output = io::stdout().lock();
        output.write_all(b"memory-rust-native-discovery-v1\n")?;
        return output.flush();
    }
    if args.len() == 1 && args[0] == "--browser-account-plan-protocol" {
        let mut output = io::stdout().lock();
        output.write_all(b"memory-rust-browser-account-plan-v1\n")?;
        return output.flush();
    }
    #[cfg(target_os = "linux")]
    if args.len() == 1 && args[0] == "--ordinary-connect-fresh-protocol" {
        return io::stdout()
            .lock()
            .write_all(b"memory-rust-ordinary-connect-fresh-v1\n");
    }
    #[cfg(target_os = "linux")]
    if args
        .first()
        .is_some_and(|mode| mode == "--ordinary-connect-fresh")
    {
        return writeln!(
            io::stdout().lock(),
            "{}",
            ordinary_install::run_fresh(&args[1..]).unwrap_or_else(str::to_owned)
        );
    }
    #[cfg(target_os = "linux")]
    if args.len() == 1 && args[0] == "--ordinary-repair-one-launcher-protocol" {
        return io::stdout()
            .lock()
            .write_all(b"memory-rust-ordinary-repair-one-launcher-v1\n");
    }
    #[cfg(target_os = "linux")]
    if args
        .first()
        .is_some_and(|mode| mode == "--ordinary-repair-one-launcher")
    {
        return writeln!(
            io::stdout().lock(),
            "{}",
            ordinary_install::ordinary_repair::run(&args[1..], false).unwrap_or_else(str::to_owned)
        );
    }
    #[cfg(target_os = "linux")]
    if args.len() == 1 && args[0] == "--ordinary-repair-paired-protocol" {
        return io::stdout()
            .lock()
            .write_all(b"memory-rust-ordinary-repair-paired-v1\n");
    }
    #[cfg(target_os = "linux")]
    if args
        .first()
        .is_some_and(|mode| mode == "--ordinary-repair-paired")
    {
        return writeln!(
            io::stdout().lock(),
            "{}",
            ordinary_install::ordinary_repair::run(&args[1..], true).unwrap_or_else(str::to_owned)
        );
    }
    #[cfg(target_os = "linux")]
    if args.len() == 1 && args[0] == "--ordinary-install-protocol" {
        return io::stdout()
            .lock()
            .write_all(b"memory-rust-ordinary-install-v1\n");
    }
    #[cfg(target_os = "linux")]
    if args
        .first()
        .is_some_and(|mode| mode == "--ordinary-registration-install")
    {
        return writeln!(
            io::stdout().lock(),
            "{}",
            ordinary_install::run(&args[1..]).unwrap_or_else(|error| error)
        );
    }
    #[cfg(target_os = "linux")]
    if args.len() == 1 && args[0] == "--ordinary-registration-protocol" {
        return io::stdout()
            .lock()
            .write_all(b"memory-rust-ordinary-registration-v1\n");
    }
    #[cfg(target_os = "linux")]
    if args
        .first()
        .is_some_and(|mode| mode == "--ordinary-registration-plan")
    {
        return match ordinary_registration::run(&args[1..]) {
            Some(artifacts) => writeln!(io::stdout().lock(), "{artifacts}"),
            None => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "registration plan refused",
            )),
        };
    }
    #[cfg(target_os = "linux")]
    if args.len() == 1 && args[0] == "--ordinary-repair-descriptor-protocol" {
        return io::stdout()
            .lock()
            .write_all(b"memory-rust-ordinary-repair-descriptor-v1\n");
    }
    #[cfg(target_os = "linux")]
    if args
        .first()
        .is_some_and(|mode| mode == "--ordinary-repair-descriptor")
    {
        return match ordinary_registration::repair_descriptor(&args[1..], &mut io::stdin().lock()) {
            Some(receipt) => writeln!(io::stdout().lock(), "{receipt}"),
            None => writeln!(io::stdout().lock(), "descriptor_refused"),
        };
    }
    #[cfg(target_os = "linux")]
    if args.len() == 1 && args[0] == "--ordinary-repair-single-protocol" {
        return writeln!(io::stdout().lock(), "memory-rust-ordinary-repair-single-v1");
    }
    #[cfg(target_os = "linux")]
    if args
        .first()
        .is_some_and(|mode| mode == "--ordinary-repair-single")
    {
        return writeln!(
            io::stdout().lock(),
            "{}",
            ordinary_install::repair_single(&args[1..]).unwrap_or_else(|error| error)
        );
    }
    #[cfg(target_os = "linux")]
    if args
        .first()
        .is_some_and(|mode| mode == "--ordinary-repair-pair")
    {
        return writeln!(
            io::stdout().lock(),
            "{}",
            ordinary_install::repair_pair(&args[1..]).unwrap_or_else(|error| error)
        );
    }
    #[cfg(target_os = "linux")]
    if args.len() == 1 && args[0] == "--ordinary-repair-protocol" {
        return io::stdout()
            .lock()
            .write_all(b"memory-rust-ordinary-repair-v1\n");
    }
    #[cfg(target_os = "linux")]
    if args
        .first()
        .is_some_and(|mode| mode == "--ordinary-repair-check")
    {
        return writeln!(
            io::stdout().lock(),
            "{}",
            ordinary_stdio::repair_check(&args[1..])
        );
    }
    #[cfg(target_os = "linux")]
    if args.len() == 1 && args[0] == "--ordinary-native-protocol" {
        return io::stdout()
            .lock()
            .write_all(b"memory-rust-ordinary-native-stdio-v1\n");
    }
    #[cfg(target_os = "linux")]
    if args
        .first()
        .is_some_and(|mode| mode == "--ordinary-native-stdio")
    {
        let payload = match ordinary_stdio::run(&args[1..], &mut io::stdin().lock()) {
            Ok(payload) => payload,
            Err(isolated_stdio::UNCONFIRMED) => std::process::exit(isolated_stdio::NO_ACK_EXIT),
            Err(error) => format!(r#"{{"error":"{error}"}}"#),
        };
        let mut output = io::stdout().lock();
        write_discovery_response(&mut output, payload.as_bytes())?;
        return output.flush();
    }
    #[cfg(target_os = "linux")]
    if args
        .first()
        .is_some_and(|mode| mode == "--isolated-native-stdio")
    {
        let payload = match isolated_stdio::run(&args[1..], &mut io::stdin().lock()) {
            Ok(payload) => payload,
            // A structured browser error clears the extension's persisted
            // writePending before quarantine. Disconnect without a receipt
            // only after an ambiguous capture, preserving that restart fence.
            Err(isolated_stdio::UNCONFIRMED) => std::process::exit(isolated_stdio::NO_ACK_EXIT),
            Err(error) => format!(r#"{{"error":"{error}"}}"#),
        };
        let mut output = io::stdout().lock();
        write_discovery_response(&mut output, payload.as_bytes())?;
        return output.flush();
    }
    #[cfg(target_os = "linux")]
    if args.len() == 1 && args[0] == "--isolated-native-protocol" {
        let mut output = io::stdout().lock();
        output.write_all(b"memory-rust-isolated-native-stdio-v1\n")?;
        return output.flush();
    }
    let [mode, db, archive_id, allowed_origin, origin] = args.as_slice() else {
        return usage();
    };
    let (discovery, browser, capture) = match mode.to_str() {
        Some("--detached-snapshot") => (true, false, false),
        Some("--detached-check") => (false, false, false),
        Some("--browser-lease-discover") => (true, true, false),
        Some("--browser-lease-check") => (false, true, false),
        Some("--browser-lease-capture" | "--browser-lease-account-plan") => (false, true, true),
        _ => return usage(),
    };
    let (Some(archive_id), Some(allowed_origin), Some(origin)) = (
        archive_id.to_str(),
        allowed_origin.to_str(),
        origin.to_str(),
    ) else {
        return usage();
    };

    let mut input = io::stdin().lock();
    if capture {
        let path = Path::new(db);
        let payload = if mode == "--browser-lease-account-plan" {
            account_plan_reply(
                path,
                archive_id,
                paired_account_plan_requested(allowed_origin, origin, archive_id, &mut input),
            )
        } else {
            capture_reply(
                path,
                archive_id,
                paired_capture_requested(allowed_origin, origin, archive_id, &mut input),
            )
        };
        let mut output = io::stdout().lock();
        write_discovery_response(&mut output, payload.as_bytes())?;
        return output.flush();
    }
    let request = if discovery {
        admit_discovery(allowed_origin, origin, &mut input).map(|()| PairedRead::Check)
    } else {
        paired_check_requested(allowed_origin, origin, archive_id, &mut input)
    };
    let payload = match request {
        Err(error) => format!(r#"{{"error":"{}"}}"#, error.code()),
        Ok(PairedRead::ArchiveChanged) => format!(r#"{{"error":"{ARCHIVE_CHANGED}"}}"#),
        Ok(request) => {
            let path = Path::new(db);
            let identity = if browser {
                browser_identity(path, archive_id)
            } else {
                Ok(matches_detached_identity(path, archive_id))
            };
            match (identity, request) {
                (Ok(false) | Err(ARCHIVE_CHANGED) | Err("live_show_archive_changed"), _) => {
                    format!(r#"{{"error":"{ARCHIVE_CHANGED}"}}"#)
                }
                (Err(_), _) => r#"{"error":"archive_unavailable"}"#.to_owned(),
                (Ok(true), PairedRead::Check) => success(archive_id),
                (Ok(true), _) => r#"{"error":"invalid_payload"}"#.to_owned(),
            }
        }
    };

    let mut output = io::stdout().lock();
    write_discovery_response(&mut output, payload.as_bytes())?;
    output.flush()
}

fn usage<T>() -> io::Result<T> {
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "usage: memory-rust-native-discovery (--detached-snapshot|--detached-check|--browser-lease-discover|--browser-lease-check|--browser-lease-capture|--browser-lease-account-plan) PATH EXPECTED_ID ALLOWED_ORIGIN ORIGIN",
    ))
}
