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
#[path = "memory-rust-terminal/sync_monitor.rs"]
mod sync_monitor;

const USAGE: &str = "Usage: memory-rust-terminal --snapshot PATH [--limit 1..100] [--width 32..120] [--demo-progress]\n       memory-rust-terminal --watch-sync ARCHIVE (Linux; read-only monitor)";

struct Request {
    snapshot: PathBuf,
    limit: usize,
    width: usize,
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
        width: width.unwrap_or_else(|| {
            env::var("COLUMNS")
                .ok()
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(DEFAULT_WIDTH)
                .clamp(MIN_WIDTH, MAX_WIDTH)
        }),
        demo,
    })
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if args.len() == 1 && args[0] == "--help" {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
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
            request.width < 72,
            true,
        )
    });
    if io::stdout()
        .lock()
        .write_all(render(&page, request.width, demo.as_ref()).as_bytes())
        .is_err()
    {
        eprintln!("output_unavailable");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
