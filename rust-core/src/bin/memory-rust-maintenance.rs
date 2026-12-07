#![forbid(unsafe_code)]
#[cfg(target_os = "linux")]
#[path = "../catalog_views/live_show.rs"]
mod live_show;
#[cfg(target_os = "linux")]
type CatalogResult<T> = Result<T, &'static str>;

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    use memory_rust_catalog::{
        backup_archive::snapshot_prune_plan, storage::inspect_detached_snapshot,
    };
    use std::{io::Write, path::Path, process::ExitCode};
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args == ["--maintenance-protocol"] {
        return if std::io::stdout()
            .lock()
            .write_all(b"memory-rust-maintenance-backup-v1\n")
            .is_ok()
        {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }
    if let [mode, archive] = args.as_slice() {
        if mode == "--verify-backup" {
            let result =
                memory_rust_catalog::backup_archive::verify_closed_backup(Path::new(archive));
            return match result {
                Ok(report) => {
                    let mut out = std::io::stdout().lock();
                    if serde_json::to_writer(&mut out, &report).is_ok()
                        && out.write_all(b"\n").is_ok()
                    {
                        ExitCode::SUCCESS
                    } else {
                        ExitCode::FAILURE
                    }
                }
                Err(_) => ExitCode::FAILURE,
            };
        }
    }
    let [mode, archive, directory] = args.as_slice() else {
        return ExitCode::from(2);
    };
    let (archive, directory) = (Path::new(archive), Path::new(directory));
    let result = if mode == "--snapshot-prune-plan" {
        inspect_detached_snapshot(archive, |tx| snapshot_prune_plan(tx, directory))
    } else if mode == "--owner-prune-plan" {
        // Trusted synchronous caller retains its ordinary SQLite connection and lock.
        live_show::inspect_leased(archive, |tx| snapshot_prune_plan(tx, directory))
    } else {
        return ExitCode::from(2);
    };
    match result {
        Ok(candidates) => {
            let mut out = std::io::stdout().lock();
            if serde_json::to_writer(
                &mut out,
                &serde_json::json!({"candidates": candidates, "destructive": false}),
            )
            .is_ok()
                && out.write_all(b"\n").is_ok()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(_) => ExitCode::FAILURE,
    }
}
#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    std::process::ExitCode::FAILURE
}
