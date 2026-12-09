#![forbid(unsafe_code)]

use memory_rust_catalog::{
    storage::detached_chronological_first_page,
    terminal_preview::{DEFAULT_WIDTH, MAX_WIDTH, MIN_WIDTH, render},
    tui_progress::render_progress,
};
use serde_json::json;
use std::{
    env,
    ffi::OsString,
    io::{self, Write as _},
    path::PathBuf,
    process::ExitCode,
};

#[cfg(target_os = "linux")]
#[path = "memory-rust-terminal/setup_form.rs"]
mod setup_form;

#[cfg(target_os = "linux")]
#[path = "memory-rust-terminal/archive_picker.rs"]
mod archive_picker;

#[cfg(target_os = "linux")]
#[path = "memory-rust-terminal/chat_session.rs"]
mod chat_session;

#[cfg(target_os = "linux")]
#[path = "memory-rust-terminal/prompt_pilot.rs"]
mod prompt_pilot;
#[cfg(target_os = "linux")]
#[path = "memory-rust-terminal/prompt_sync.rs"]
mod prompt_sync;
#[cfg(target_os = "linux")]
#[path = "memory-rust-terminal/sync_worker.rs"]
mod sync_worker;

#[cfg(target_os = "linux")]
#[path = "memory-rust-terminal/inline_reader.rs"]
mod inline_reader;

#[cfg(target_os = "linux")]
#[path = "memory-rust-terminal/installed_mem.rs"]
mod installed_mem;

#[cfg(target_os = "linux")]
#[path = "memory-rust-terminal/leased_transcript.rs"]
mod leased_transcript;

#[cfg(target_os = "linux")]
#[path = "memory-rust-terminal/local_flow.rs"]
mod local_flow;

#[cfg(target_os = "linux")]
#[path = "../catalog_views/live_show.rs"]
mod live_show;

#[cfg(target_os = "linux")]
#[path = "../catalog_views/messages.rs"]
mod messages;

#[cfg(target_os = "linux")]
#[path = "memory-rust-terminal/service_shell.rs"]
mod service_shell;

#[cfg(target_os = "linux")]
#[path = "memory-rust-terminal/sync_monitor.rs"]
mod sync_monitor;

#[cfg(target_os = "linux")]
#[path = "memory-rust-terminal/owned_sync.rs"]
mod owned_sync;

#[cfg(target_os = "linux")]
#[path = "memory-rust-terminal/configured_connect.rs"]
mod configured_connect;

#[cfg(target_os = "linux")]
#[path = "memory-rust-terminal/provider_picker.rs"]
mod provider_picker;

#[path = "memory-rust-terminal/job_frame.rs"]
mod job_frame;

#[path = "memory-rust-terminal/help_frame.rs"]
mod help_frame;

#[path = "memory-rust-terminal/provider_view.rs"]
mod provider_view;

const USAGE: &str = "Usage: memory-rust-terminal --snapshot PATH [--limit 1..100] [--width 32..120] [--demo-progress]\n       memory-rust-terminal --protected-live ABSOLUTE_PATH (Linux; protected WAL, tty only)\n       memory-rust-terminal --watch-sync ARCHIVE (Linux; read-only monitor)\n\n--snapshot needs a closed backup. Browse up to 50 chats in a Linux terminal;\nredirect stdin or stdout for the metadata-only preview.";

struct Request {
    snapshot: PathBuf,
    limit: usize,
    width: Option<usize>,
    demo: bool,
}

fn parse(args: Vec<OsString>) -> Option<Request> {
    let mut args = args.into_iter();
    let (mut snapshot, mut limit, mut width, mut demo) = (None, None, None, false);
    while let Some(option) = args.next() {
        match option.to_str()? {
            "--snapshot" if snapshot.is_none() => {
                let path = args.next()?;
                if path.is_empty() {
                    return None;
                }
                snapshot = Some(PathBuf::from(path));
            }
            "--limit" if limit.is_none() => {
                limit = Some(
                    args.next()?
                        .to_str()?
                        .parse()
                        .ok()
                        .filter(|n| (1..=100).contains(n))?,
                );
            }
            "--width" if width.is_none() => {
                width = Some(
                    args.next()?
                        .to_str()?
                        .parse()
                        .ok()
                        .filter(|n| (MIN_WIDTH..=MAX_WIDTH).contains(n))?,
                );
            }
            "--demo-progress" if !demo => demo = true,
            _ => return None,
        }
    }
    Some(Request {
        snapshot: snapshot?,
        limit: limit.unwrap_or(50),
        width,
        demo,
    })
}

fn fallback_width() -> usize {
    env::var("COLUMNS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(DEFAULT_WIDTH)
        .clamp(MIN_WIDTH, MAX_WIDTH)
}

// The shared message query's parser uses the same conversation ID contract as
// chronology. This helper is local to the binary's Linux browse mode.
#[cfg(target_os = "linux")]
fn valid_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    bytes.len() == 19
        && matches!(
            &bytes[..3],
            b"CG-" | b"CL-" | b"CX-" | b"CV-" | b"GM-" | b"OC-"
        )
        && bytes[3..]
            .iter()
            .all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(b))
}

#[cfg(target_os = "linux")]
type CatalogResult<T> = Result<T, &'static str>;

#[cfg(target_os = "linux")]
use memory_rust_catalog::SCHEMA_VERSION;

#[cfg(target_os = "linux")]
fn parse_limit(limit: &str) -> Option<usize> {
    limit.parse().ok().filter(|n| (1..=100).contains(n))
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if args == ["--mem-native-launcher-protocol"] {
        println!("memory-rust-mem-launcher-v1");
        return ExitCode::SUCCESS;
    }
    #[cfg(target_os = "linux")]
    if !matches!(args.as_slice(), [verb, _, _] if verb == "--enrolled-snapshot-probe") {
        if let Some(code) = installed_mem::dispatch_if_installed(&args) {
            return code;
        }
    }
    #[cfg(target_os = "linux")]
    if args.len() == 1 && args[0] == "--offline-help-view" {
        return match help_frame::offline_interactive() {
            Ok(()) => ExitCode::SUCCESS,
            Err(code) => {
                eprintln!("{code}");
                ExitCode::from(2)
            }
        };
    }
    if args.len() == 1 && args[0] == "--help" {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    #[cfg(target_os = "linux")]
    if args
        .first()
        .is_some_and(|arg| arg == "--isolated-socket" || arg == "--probe-isolated-socket")
    {
        return match if args[0] == "--isolated-socket" {
            service_shell::run(&args[1..])
        } else {
            service_shell::probe(&args[1..])
        } {
            Ok(()) => ExitCode::SUCCESS,
            Err(code) => {
                eprintln!("{code}");
                ExitCode::FAILURE
            }
        };
    }
    if args.len() == 1 && args[0] == "--terminal-protocol" {
        println!("memory-rust-terminal 7");
        return ExitCode::SUCCESS;
    }
    #[cfg(target_os = "linux")]
    if args.len() == 2 && args[0] == "--inline-reader-v1" {
        let result = args[1]
            .to_str()
            .ok_or("invalid_reader_packet")
            .and_then(inline_reader::run);
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(code) => {
                eprintln!("{code}");
                ExitCode::FAILURE
            }
        };
    }
    #[cfg(target_os = "linux")]
    if args.len() == 3 && args[0] == "--provider-picker-v1" {
        let result = args[1]
            .to_str()
            .zip(args[2].to_str())
            .ok_or("invalid_provider_picker")
            .and_then(|(request, result)| provider_picker::run(request, result));
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(code) => {
                eprintln!("{code}");
                ExitCode::FAILURE
            }
        };
    }
    #[cfg(target_os = "linux")]
    if args.len() == 3
        && matches!(
            args[0].to_str(),
            Some("--enrolled-snapshot-probe" | "--enrolled-snapshot")
        )
    {
        let probe = args[0] == "--enrolled-snapshot-probe";
        let result = args[2]
            .to_str()
            .ok_or("invalid_enrollment_stamp")
            .and_then(|stamp| {
                let path = std::path::Path::new(&args[1]);
                if probe {
                    chat_session::probe_enrolled(path, stamp)
                } else {
                    chat_session::run_enrolled(path, stamp)
                }
            });
        return match result {
            Ok(()) => {
                if probe {
                    println!("memory-rust-enrolled-archive 1");
                }
                ExitCode::SUCCESS
            }
            Err(code) => {
                eprintln!("{code}");
                ExitCode::FAILURE
            }
        };
    }
    #[cfg(target_os = "linux")]
    if args.len() == 1 && args[0] == "--archive-search-protocol" {
        println!("memory-rust-archive-search 1");
        return ExitCode::SUCCESS;
    }
    #[cfg(target_os = "linux")]
    if args.len() == 1 && args[0] == "--command-palette-protocol" {
        println!("memory-rust-command-palette 1");
        return ExitCode::SUCCESS;
    }
    #[cfg(target_os = "linux")]
    if args.len() == 1 && args[0] == "--citation-picker-protocol" {
        println!("memory-rust-citation-picker 1");
        return ExitCode::SUCCESS;
    }
    #[cfg(target_os = "linux")]
    if args.len() == 1 && args[0] == "--citation-picker-v2-protocol" {
        println!("memory-rust-citation-picker 2");
        return ExitCode::SUCCESS;
    }
    #[cfg(target_os = "linux")]
    if args.len() == 2 && args[0] == "--citation-passage-v1" {
        let result = args[1]
            .to_str()
            .ok_or("invalid_citation_passage")
            .and_then(inline_reader::run_passage);
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(code) => {
                eprintln!("{code}");
                ExitCode::FAILURE
            }
        };
    }
    #[cfg(target_os = "linux")]
    if args.len() == 3
        && matches!(
            args[0].to_str(),
            Some(
                "--archive-search-v1"
                    | "--command-palette-v1"
                    | "--citation-picker-v1"
                    | "--citation-picker-v2"
            )
        )
    {
        let mode = match args[0].to_str() {
            Some("--archive-search-v1") => archive_picker::Mode::Archive,
            Some("--command-palette-v1") => archive_picker::Mode::Commands,
            Some("--citation-picker-v2") => archive_picker::Mode::SourcesTyped,
            _ => archive_picker::Mode::Sources,
        };
        let result = args[1]
            .to_str()
            .zip(args[2].to_str())
            .ok_or("invalid_archive_picker")
            .and_then(|(request, result)| archive_picker::run(request, result, mode));
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(code) => {
                eprintln!("{code}");
                ExitCode::FAILURE
            }
        };
    }
    #[cfg(target_os = "linux")]
    if args.len() == 1 && args[0] == "--owned-sync-protocol" {
        println!("memory-rust-owned-sync 1");
        return ExitCode::SUCCESS;
    }
    #[cfg(target_os = "linux")]
    if args.len() == 3 && args[0] == "--owned-sync-v1" {
        let result = args[1]
            .to_str()
            .zip(args[2].to_str())
            .ok_or("invalid_owned_sync")
            .and_then(|(updates, result)| owned_sync::run(updates, result));
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(code) => {
                eprintln!("{code}");
                ExitCode::FAILURE
            }
        };
    }
    if args.len() == 1 && args[0] == "--sync-frame-v1" {
        let result = job_frame::run().and_then(|bytes| {
            io::stdout()
                .lock()
                .write_all(&bytes)
                .map_err(|_| "output_unavailable")
        });
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(code) => {
                eprintln!("{code}");
                ExitCode::FAILURE
            }
        };
    }
    #[cfg(target_os = "linux")]
    if args.len() == 1 && args[0] == "--help-terminal-protocol" {
        println!("memory-rust-help-terminal 1");
        return ExitCode::SUCCESS;
    }
    #[cfg(target_os = "linux")]
    if args.len() == 2 && args[0] == "--help-terminal-v1" {
        return match args[1]
            .to_str()
            .ok_or("invalid_help_frame")
            .and_then(help_frame::interactive)
        {
            Ok(()) => ExitCode::SUCCESS,
            Err(code) => {
                eprintln!("{code}");
                ExitCode::FAILURE
            }
        };
    }
    #[cfg(target_os = "linux")]
    if args.len() == 1 && args[0] == "--local-flow-protocol" {
        println!("memory-rust-local-flow 1");
        return ExitCode::SUCCESS;
    }
    #[cfg(target_os = "linux")]
    if args.len() == 1 && args[0] == "--configured-flow-protocol" {
        println!("memory-rust-configured-flow 2");
        return ExitCode::SUCCESS;
    }
    #[cfg(target_os = "linux")]
    if args.len() == 1 && args[0] == "--configured-connect-protocol" {
        println!("memory-rust-configured-connect 1");
        return ExitCode::SUCCESS;
    }
    #[cfg(target_os = "linux")]
    if args.len() == 3
        && matches!(
            args[0].to_str(),
            Some("--configured-connect-v1" | "--configured-flow-v1" | "--configured-flow-v2")
        )
    {
        let result = args[1]
            .to_str()
            .zip(args[2].to_str())
            .ok_or("invalid_configured_connect")
            .and_then(|(updates, result)| {
                configured_connect::run(
                    updates,
                    result,
                    args[0] != "--configured-connect-v1",
                    args[0] == "--configured-flow-v2",
                )
            });
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(code) => {
                eprintln!("{code}");
                ExitCode::FAILURE
            }
        };
    }
    #[cfg(target_os = "linux")]
    if args.len() == 1 && args[0] == "--local-connect-protocol" {
        println!("memory-rust-local-connect 1");
        return ExitCode::SUCCESS;
    }
    #[cfg(target_os = "linux")]
    if args.len() == 3 && (args[0] == "--local-flow-v1" || args[0] == "--local-connect-v1") {
        let result = args[1]
            .to_str()
            .zip(args[2].to_str())
            .ok_or("invalid_local_flow")
            .and_then(|(request, result)| {
                local_flow::run(request, result, args[0] == "--local-connect-v1")
            });
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(code) => {
                eprintln!("{code}");
                ExitCode::FAILURE
            }
        };
    }
    if args.len() == 1 && args[0] == "--help-frame-v1" {
        let result = help_frame::run().and_then(|bytes| {
            io::stdout()
                .lock()
                .write_all(&bytes)
                .map_err(|_| "output_unavailable")
        });
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(code) => {
                eprintln!("{code}");
                ExitCode::FAILURE
            }
        };
    }
    if args.len() == 1 && args[0] == "--provider-view-v1" {
        let result = provider_view::run().and_then(|bytes| {
            io::stdout()
                .lock()
                .write_all(&bytes)
                .map_err(|_| "output_unavailable")
        });
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(code) => {
                eprintln!("{code}");
                ExitCode::FAILURE
            }
        };
    }
    #[cfg(target_os = "linux")]
    if args.len() == 4 && args[0] == "--leased-transcript" {
        let result = args[2]
            .to_str()
            .zip(args[3].to_str())
            .ok_or("invalid_arguments")
            .and_then(|(cid, revision)| {
                leased_transcript::render(std::path::Path::new(&args[1]), cid, revision)
            })
            .and_then(|bytes| {
                io::stdout()
                    .lock()
                    .write_all(&bytes)
                    .map_err(|_| "output_unavailable")
            });
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(code) => {
                eprintln!("{code}");
                ExitCode::FAILURE
            }
        };
    }
    if args.len() == 2 && args[0] == "--protected-live" {
        #[cfg(target_os = "linux")]
        let result = if chat_session::interactive() {
            chat_session::run_protected(PathBuf::from(&args[1]), 50, None)
        } else {
            Err("protected_terminal_requires_tty")
        };
        #[cfg(not(target_os = "linux"))]
        let result: Result<(), &str> = Err("protected_terminal_requires_linux");
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(code) => {
                eprintln!("{code}");
                ExitCode::FAILURE
            }
        };
    }
    if args.len() == 2 && args[0] == "--watch-sync" {
        #[cfg(target_os = "linux")]
        let result = sync_monitor::watch(std::path::Path::new(&args[1]));
        #[cfg(not(target_os = "linux"))]
        let result: Result<(), &str> = Err("watch_sync_requires_linux");
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(code) => {
                eprintln!("{code}");
                ExitCode::FAILURE
            }
        };
    }
    let Some(request) = parse(args) else {
        eprintln!("invalid_arguments");
        return ExitCode::from(2);
    };
    #[cfg(target_os = "linux")]
    if !request.demo && chat_session::interactive() {
        return match chat_session::run(&request.snapshot, request.limit, request.width) {
            Ok(()) => ExitCode::SUCCESS,
            Err(code) => {
                eprintln!("{code}");
                ExitCode::FAILURE
            }
        };
    }
    let width = request.width.unwrap_or_else(fallback_width);
    let page = match detached_chronological_first_page(&request.snapshot, request.limit) {
        Ok(page) => page,
        Err(code) => {
            eprintln!("{code}");
            return ExitCode::FAILURE;
        }
    };
    let demo = request.demo.then(|| {
        render_progress(
            &json!({"phase":"readiness", "tasks_processed":1, "tasks_total":4,
                    "upload_bytes_acknowledged":8192, "upload_seconds":2}),
            width < 72,
            true,
        )
    });
    if io::stdout()
        .lock()
        .write_all(render(&page, width, demo.as_ref()).as_bytes())
        .is_err()
    {
        eprintln!("output_unavailable");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
