#![forbid(unsafe_code)]

//! Verified native reads for the managed frontend and explicit detached status.

#[cfg(target_os = "linux")]
#[path = "../catalog_views/live_show.rs"]
mod live_show;
#[cfg(target_os = "linux")]
use memory_rust_catalog::show::live_show_pretty;
#[path = "memory-rust-cli/docs_mirror_plan.rs"]
mod docs_mirror_plan;
#[cfg(target_os = "linux")]
#[path = "memory-rust-cli/installed_command.rs"]
mod installed_command;
#[path = "memory-rust-cli/segment_plan.rs"]
mod segment_plan;
#[cfg(target_os = "linux")]
#[path = "memory-rust-cli/service_read.rs"]
mod service_read;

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
#[cfg(target_os = "linux")]
const SHOW_SCOPE_UNPORTED: &str = "{\"error\":{\"code\":\"native_show_scope_unported\"}}\n";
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

#[cfg(target_os = "linux")]
fn auto_projection(tx: &rusqlite::Transaction<'_>) -> Result<Vec<u8>, &'static str> {
    let enabled = archive_status::optional_setting(tx, "tui_auto_sync")
        .ok_or("archive_unavailable")?
        == Some(serde_json::Value::Bool(true));
    let bound = archive_status::optional_setting(tx, "notebook_id")
        .ok_or("archive_unavailable")?
        .as_ref()
        .is_some_and(archive_status::truthy);
    Ok(format!(
        "{{\n  \"automatic_publication\": {enabled},\n  \"notebook_configured\": {bound}\n}}\n"
    )
    .into_bytes())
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
    status_reply(result)
}

fn status_reply(result: Result<Option<Vec<u8>>, &'static str>) -> ExitCode {
    match result {
        Ok(Some(encoded)) => output(&encoded, ExitCode::SUCCESS),
        Ok(None) => output(STATUS_SCOPE_UNPORTED.as_bytes(), ExitCode::FAILURE),
        Err(_) => output(STATUS_UNAVAILABLE.as_bytes(), ExitCode::FAILURE),
    }
}

#[cfg(target_os = "linux")]
fn staged_backup(archive: &Path, stage: &Path) -> ExitCode {
    let result = absolute_file(archive)
        .map_err(|_| "archive_unavailable")
        .and_then(|archive| {
            live_show::inspect_leased(&archive, |tx| {
                memory_rust_catalog::backup_archive::backup_pinned(tx, stage).map(|_| ())
            })
        });
    match result {
        Ok(()) => output(b"memory-rust-backup-v1\n", ExitCode::SUCCESS),
        Err(_) => ExitCode::FAILURE,
    }
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if args == ["--classify-docs-mirror"] {
        return if docs_mirror_plan::serve().is_ok() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }
    if args == ["--native-launcher-protocol"] {
        #[cfg(target_os = "linux")]
        return output(
            memory_rust_catalog::prompt_sync_binding::CLEANUP_LAUNCHER_PROTOCOL,
            ExitCode::SUCCESS,
        );
        #[cfg(not(target_os = "linux"))]
        return output(b"ai-memory-native-launcher-v3\n", ExitCode::SUCCESS);
    }
    #[cfg(target_os = "linux")]
    if let Some(code) = service_read::from_args(&args) {
        return code;
    }
    #[cfg(target_os = "linux")]
    if let Some(code) = installed_command::main_if_installed(&args) {
        return code;
    }
    #[cfg(target_os = "linux")]
    if let [mode, archive, stage] = args.as_slice() {
        if mode == "--owner-backup-staging" {
            return staged_backup(Path::new(archive), Path::new(stage));
        }
        if mode == "--owner-show" {
            let Some(id) = stage.to_str() else {
                return output(SHOW_SCOPE_UNPORTED.as_bytes(), ExitCode::FAILURE);
            };
            let result = absolute_file(Path::new(archive))
                .map_err(|_| "archive_unavailable")
                .and_then(|archive| {
                    live_show::inspect_leased(&archive, |tx| match live_show_pretty(tx, id) {
                        Ok(data) => Ok(Some(data)),
                        Err(
                            "chat_missing"
                            | "invalid_show_id"
                            | "show_too_large"
                            | "unsupported_show_value",
                        ) => Ok(None),
                        Err(error) => Err(error),
                    })
                });
            return match result {
                Ok(Some(data)) => output(&data, ExitCode::SUCCESS),
                Ok(None) => output(SHOW_SCOPE_UNPORTED.as_bytes(), ExitCode::FAILURE),
                Err(_) => output(UNAVAILABLE.as_bytes(), ExitCode::FAILURE),
            };
        }
    }
    if args == ["--plan-segment-membership"] {
        return if segment_plan::serve().is_ok() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }
    if args == ["--render-masked-outbound"] || args == ["--render-raw-outbound"] {
        use memory_rust_catalog::render::{
            MAX_OWNER_PACKET, render_masked_owner_packet, render_raw_owner_packet,
        };
        use std::io::Read;
        let mut packet = Vec::new();
        if io::stdin()
            .lock()
            .take(MAX_OWNER_PACKET as u64 + 1)
            .read_to_end(&mut packet)
            .is_err()
        {
            return ExitCode::FAILURE;
        }
        let rendered = if args[0] == "--render-raw-outbound" {
            render_raw_owner_packet(&packet)
        } else {
            render_masked_owner_packet(&packet)
        };
        return match rendered {
            Ok(markdown) => output(markdown.as_bytes(), ExitCode::SUCCESS),
            Err(_) => ExitCode::FAILURE,
        };
    }
    if args == ["--package-cli-protocol"] {
        return output(b"memory-rust-cli-v7\n", ExitCode::SUCCESS);
    }
    #[cfg(target_os = "linux")]
    if let [mode, archive] = args.as_slice() {
        if mode == "--owner-detach-restore-staging" {
            return match memory_rust_catalog::restore_archive::detach_staged_restore(Path::new(
                archive,
            )) {
                Ok(()) => output(b"memory-rust-restore-v1\n", ExitCode::SUCCESS),
                Err(_) => ExitCode::FAILURE,
            };
        }
        if mode == "--owner-auto-status" {
            let answer = absolute_file(Path::new(archive))
                .map_err(|_| "archive_unavailable")
                .and_then(|archive| live_show::inspect_leased(&archive, auto_projection));
            return match answer {
                Ok(bytes) => output(&bytes, ExitCode::SUCCESS),
                Err(_) => output(STATUS_UNAVAILABLE.as_bytes(), ExitCode::FAILURE),
            };
        }
        if mode == "--owner-status" {
            return status_reply(
                absolute_file(Path::new(archive))
                    .map_err(|_| "archive_unavailable")
                    .and_then(|archive| {
                        live_show::inspect_leased(&archive, |tx| status_projection(tx, true))
                    }),
            );
        }
    }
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
