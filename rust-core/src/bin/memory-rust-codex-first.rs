#![forbid(unsafe_code)]

#[cfg(target_os = "linux")]
fn run() -> Result<(), &'static str> {
    use memory_rust_catalog::import_writer::codex_first_rollout::run_private_worker;
    use memory_rust_catalog::import_writer::opencode_json_rollout::{
        prepare_explicit_json_source, select_explicit_opencode_source,
    };
    use std::io::Write as _;
    let mut args = std::env::args().skip(1);
    let command = args.next();
    let probe: Option<&[u8]> = match command.as_deref() {
        Some("--codex-first-protocol") => Some(b"memory-rust-codex-first-v1\n"),
        Some("--opencode-json-protocol") => Some(b"memory-rust-opencode-json-v1\n"),
        _ => None,
    };
    if let Some(probe) = probe {
        if args.next().is_some() {
            return Err("archive_scope_refused");
        }
        return std::io::stdout()
            .write_all(probe)
            .map_err(|_| "archive_scope_refused");
    }
    // Pure source layout preparation is a private probe, not an import
    // or permission to skip the sealed packet and archive writer guards.
    if command.as_deref() == Some("--private-opencode-json-source") {
        let source = args.next().ok_or("archive_scope_refused")?;
        if args.next().is_some() {
            return Err("archive_scope_refused");
        }
        let (storage, session_id) = prepare_explicit_json_source(std::path::Path::new(&source))
            .ok_or("archive_scope_refused")?;
        let storage = storage.to_str().ok_or("archive_scope_refused")?;
        let result = serde_json::json!({"storage": storage, "session_id": session_id});
        let mut stdout = std::io::stdout().lock();
        return writeln!(stdout, "{result}").map_err(|_| "archive_scope_refused");
    }
    // Resolve the explicitly supplied source, without reading file contents
    // or granting permission for a writer. Canonical path and donor kind only.
    if command.as_deref() == Some("--private-opencode-select-source") {
        let source = args.next().ok_or("archive_scope_refused")?;
        if args.next().is_some() {
            return Err("archive_scope_refused");
        }
        let (selected, sqlite_donor) =
            select_explicit_opencode_source(std::path::Path::new(&source))
                .ok_or("archive_scope_refused")?;
        let selected = selected.to_str().ok_or("archive_scope_refused")?;
        let result = serde_json::json!({"source": selected, "sqlite_donor": sqlite_donor});
        let mut stdout = std::io::stdout().lock();
        return writeln!(stdout, "{result}").map_err(|_| "archive_scope_refused");
    }
    let fd = args.next().ok_or("archive_scope_refused")?;
    if args.next().is_some() {
        return Err("archive_scope_refused");
    }
    let result = match command.as_deref() {
        Some("--private-codex-first") => run_private_worker(&fd)?,
        Some("--private-codex-select-source") => {
            memory_rust_catalog::import_writer::codex_first_rollout::run_private_select(&fd)?
        }
        Some("--private-codex-prepare") => {
            memory_rust_catalog::import_writer::codex_first_rollout::run_private_prepare(&fd)?
        }
        Some("--private-codex-decode") => {
            memory_rust_catalog::import_writer::codex_rollout_decode::run_private_decode(&fd)?
        }
        Some("--private-opencode-select") => {
            memory_rust_catalog::import_writer::opencode_json_rollout::run_private_select(&fd)?
        }
        Some("--private-opencode-witness") => {
            memory_rust_catalog::import_writer::opencode_json_rollout::run_private_witness(&fd)?
        }
        Some("--private-opencode-decode") => {
            memory_rust_catalog::import_writer::opencode_json_decode::run_private_decode(&fd)?
        }
        Some("--private-opencode-directory-select") => {
            memory_rust_catalog::import_writer::opencode_directory_select::run_private_directory_select(&fd)?
        }
        Some("--private-opencode-mixed-write") => {
            memory_rust_catalog::import_writer::opencode_mixed_write::run_private_mixed_write(&fd)?
        }
        Some("--private-opencode-json") => {
            memory_rust_catalog::import_writer::opencode_json_rollout::run_private_worker(&fd)?
        }
        _ => return Err("archive_scope_refused"),
    };
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{result}")
        .and_then(|_| stdout.flush())
        .map_err(|_| "codex_commit_unconfirmed")
}

#[cfg(not(target_os = "linux"))]
fn run() -> Result<(), &'static str> {
    Err("codex_scope_refused")
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            std::process::ExitCode::FAILURE
        }
    }
}
