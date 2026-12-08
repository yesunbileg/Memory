//! Staged Docs port: only local, read-only recovery diagnostics are exposed.
//! The installed Docs owner remains authoritative until publication / account parity is proven.
use memory_rust_catalog::docs::recovery::{docs_recovery, docs_source_ownership, docs_status};
use rusqlite::{Connection, OpenFlags};
use std::{ffi::OsString, path::Path, process::ExitCode, time::Duration};

fn read_archive(path: &Path) -> rusqlite::Result<Connection> {
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.busy_timeout(Duration::from_millis(250))?;
    db.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF")?;
    Ok(db)
}

fn run(args: &[OsString]) -> Result<String, &'static str> {
    let (command, path, extra) = match args {
        [command, path, rest @ ..] => (command.to_str().ok_or("invalid command")?, path, rest),
        _ => return Err("expected a read-only Docs diagnostic and archive path"),
    };
    if !matches!(
        (command, extra.len()),
        ("--docs-status", 0) | ("--docs-recovery", 0 | 1) | ("--source-ownership", 1)
    ) {
        return Err("expected --docs-status, --docs-recovery, or --source-ownership");
    }
    let extra = extra
        .first()
        .map(|v| v.to_str().ok_or("invalid argument"))
        .transpose()?;
    let db = read_archive(Path::new(path))
        .map_err(|_| "could not open an existing archive for reading")?;
    let tx = db
        .unchecked_transaction()
        .map_err(|_| "could not begin a read transaction")?;
    let output = match (command, extra) {
        ("--docs-status", None) => serde_json::to_string_pretty(
            &docs_status(&tx).map_err(|_| "could not read Docs status")?,
        ),
        ("--docs-recovery", segment) => serde_json::to_string_pretty(
            &docs_recovery(&tx, segment).map_err(|_| "could not read Docs recovery diagnostics")?,
        ),
        ("--source-ownership", Some(source)) => serde_json::to_string(
            &docs_source_ownership(&tx, source)
                .map_err(|_| "could not read Docs source ownership")?,
        ),
        _ => return Err("invalid Docs diagnostic"),
    };
    output.map_err(|_| "could not format Docs diagnostics")
}

fn main() -> ExitCode {
    match run(&std::env::args_os().skip(1).collect::<Vec<_>>()) {
        Ok(out) => {
            println!("{out}");
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("memory-rust-docs-sync: {message}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::run;

    #[test]
    fn staged_cli_refuses_mutation_and_does_not_create_missing_archive() {
        let p = std::env::temp_dir().join(format!("memory-docs-missing-{}", std::process::id()));
        assert!(!p.exists());
        for command in [
            "--enable-web-docs",
            "--retain-link-protection",
            "--probe-login",
            "--docs-status",
        ] {
            assert!(run(&[command.into(), p.clone().into_os_string()]).is_err());
            assert!(!p.exists());
        }
        assert!(
            run(&[
                "--retain-link-protection".into(),
                p.clone().into_os_string(),
                "synthetic-source".into()
            ])
            .is_err()
        );
        assert!(!p.exists());
    }
}
