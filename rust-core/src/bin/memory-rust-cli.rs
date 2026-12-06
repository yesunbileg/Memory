#![forbid(unsafe_code)]

//! Verified native reads for the managed frontend and explicit detached status.

#[cfg(target_os = "linux")]
#[path = "../catalog_views/live_show.rs"]
mod live_show;
#[cfg(target_os = "linux")]
use memory_rust_catalog::show::live_show_pretty;

use memory_rust_catalog::{archive_status, storage::inspect_detached_snapshot};
use std::{
    env, fs,
    io::{self, ErrorKind, Write as _},
    path::{Path, PathBuf},
    process::ExitCode,
};

#[cfg(target_os = "linux")]
type CatalogResult<T> = Result<T, &'static str>;

const UNKNOWN_CHAT: &str = "{\"error\": {\"code\": \"invalid_configuration\", \"message\": \"Invalid input or configuration; check the selected archive and command arguments.\"}}\n";
const ABSENT: &str = "{\n  \"error\": {\n    \"code\": \"archive_not_found\",\n    \"message\": \"Archive does not exist.\"\n  }\n}\n";
const UNAVAILABLE: &str = "{\"error\": {\"code\": \"native_show_unavailable\", \"message\": \"This native show requires a protected existing WAL archive. Use the separately installed Python command for an ordinary archive.\"}}\n";

const STATUS_SCOPE_UNPORTED: &str = "{\"error\": {\"code\": \"native_status_scope_unported\", \"message\": \"This archive configuration is not yet supported by native status.\"}}\n";
const STATUS_UNAVAILABLE: &str = "{\"error\": {\"code\": \"native_status_unavailable\", \"message\": \"This archive does not qualify for the native status reader.\"}}\n";
const USAGE: &str = "usage: memory-rust-cli --db PATH {show ID|status}\n       memory-rust-cli --snapshot PATH status";

fn output(bytes: &[u8], exit: ExitCode) -> ExitCode {
    if io::stdout().lock().write_all(bytes).is_ok() {
        exit
    } else {
        ExitCode::FAILURE
    }
}

fn invalid_arguments() -> ExitCode {
    eprintln!("{USAGE}");
    eprintln!("memory-rust-cli: invalid arguments. Run memory-rust-cli --help for syntax.");
    ExitCode::from(2)
}

fn absolute_file(path: &Path) -> io::Result<PathBuf> {
    // Canonicalize only the parent. The owner guard must see and reject a
    // symlink or hardlink substituted for the archive filename itself.
    let base = if path.is_absolute() {
        path.to_owned()
    } else {
        env::current_dir()?.join(path)
    };
    let parent = base
        .parent()
        .ok_or_else(|| io::Error::other("archive parent unavailable"))?
        .canonicalize()?;
    let leaf = base
        .file_name()
        .ok_or_else(|| io::Error::other("archive filename unavailable"))?;
    Ok(parent.join(leaf))
}

fn status_projection(
    tx: &rusqlite::Transaction<'_>,
    live: bool,
) -> Result<Option<Vec<u8>>, &'static str> {
    match archive_status::cli_pretty(tx, live) {
        Ok(encoded) => Ok(Some(encoded)),
        // This is an admission result, not a read error. Do not publish it
        // until the archive inspector completes its final identity checks.
        Err(archive_status::SCOPE_UNPORTED) => Ok(None),
        Err(error) => Err(error),
    }
}

fn status(path: &Path, detached: bool) -> ExitCode {
    let result = if detached {
        inspect_detached_snapshot(path, |tx| status_projection(tx, false))
    } else {
        #[cfg(target_os = "linux")]
        {
            live_show::inspect(path, "", true, |tx, _| status_projection(tx, true))
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err("native_status_unavailable")
        }
    };
    match result {
        Ok(Some(encoded)) => output(&encoded, ExitCode::SUCCESS),
        Ok(None) => output(STATUS_SCOPE_UNPORTED.as_bytes(), ExitCode::FAILURE),
        Err(_) => output(STATUS_UNAVAILABLE.as_bytes(), ExitCode::FAILURE),
    }
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if args == ["--supports-status"] {
        return output(b"memory-rust-status-v1\n", ExitCode::SUCCESS);
    }
    if args == ["--help"] {
        return output(format!("{USAGE}\n").as_bytes(), ExitCode::SUCCESS);
    }
    let (path, id, detached) = match args.as_slice() {
        [db, path, show, id] if db == "--db" && show == "show" => {
            let Some(id) = id
                .to_str()
                .filter(|id| !id.is_empty() && !id.starts_with('-'))
            else {
                return invalid_arguments();
            };
            (path, Some(id), false)
        }
        [mode, path, status] if (mode == "--db" || mode == "--snapshot") && status == "status" => {
            (path, None, mode == "--snapshot")
        }
        _ => return invalid_arguments(),
    };
    if path.is_empty() || path.as_encoded_bytes().first() == Some(&b'-') {
        return invalid_arguments();
    }
    let path =
        match absolute_file(Path::new(path)).and_then(|p| fs::symlink_metadata(&p).map(|_| p)) {
            Ok(path) => path,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return output(ABSENT.as_bytes(), ExitCode::FAILURE);
            }
            Err(_) => {
                return output(
                    (if id.is_some() {
                        UNAVAILABLE
                    } else {
                        STATUS_UNAVAILABLE
                    })
                    .as_bytes(),
                    ExitCode::FAILURE,
                );
            }
        };
    let Some(id) = id else {
        return status(&path, detached);
    };
    #[cfg(target_os = "linux")]
    match live_show::inspect(&path, id, true, live_show_pretty) {
        Ok(encoded) => output(&encoded, ExitCode::SUCCESS),
        Err("chat_missing") => output(UNKNOWN_CHAT.as_bytes(), ExitCode::FAILURE),
        Err(_) => output(UNAVAILABLE.as_bytes(), ExitCode::FAILURE),
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (path, id, UNKNOWN_CHAT);
        output(UNAVAILABLE.as_bytes(), ExitCode::FAILURE)
    }
}
