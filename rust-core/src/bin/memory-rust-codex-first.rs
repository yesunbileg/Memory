#![forbid(unsafe_code)]

#[cfg(target_os = "linux")]
fn run() -> Result<(), &'static str> {
    use memory_rust_catalog::import_writer::codex_first_rollout::run_private_worker;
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
    let fd = args.next().ok_or("archive_scope_refused")?;
    if args.next().is_some() {
        return Err("archive_scope_refused");
    }
    let result = match command.as_deref() {
        Some("--private-codex-first") => run_private_worker(&fd)?,
        Some("--private-codex-decode") => {
            memory_rust_catalog::import_writer::codex_rollout_decode::run_private_decode(&fd)?
        }
        Some("--private-opencode-decode") => {
            memory_rust_catalog::import_writer::opencode_json_decode::run_private_decode(&fd)?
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
