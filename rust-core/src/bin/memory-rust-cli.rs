#![forbid(unsafe_code)]

//! Standalone opt-in proof, not installed in place of the Python executable.

#[cfg(target_os = "linux")]
#[path = "../catalog_views/live_show.rs"]
mod live_show;
#[cfg(target_os = "linux")]
#[path = "../catalog_views/pretty_show.rs"]
mod pretty_show;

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

fn output(bytes: &[u8], exit: ExitCode) -> ExitCode {
    if io::stdout().lock().write_all(bytes).is_ok() {
        exit
    } else {
        ExitCode::FAILURE
    }
}

fn invalid_arguments() -> ExitCode {
    eprintln!("usage: memory-rust-cli --db PATH show ID");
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

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if args == ["--help"] {
        return output(
            b"usage: memory-rust-cli --db PATH show ID\n",
            ExitCode::SUCCESS,
        );
    }
    let [db, path, show, id] = args.as_slice() else {
        return invalid_arguments();
    };
    if db != "--db"
        || show != "show"
        || path.is_empty()
        || id.is_empty()
        || path.as_encoded_bytes().first() == Some(&b'-')
        || id.as_encoded_bytes().first() == Some(&b'-')
    {
        return invalid_arguments();
    }
    let Some(id) = id.to_str() else {
        return invalid_arguments();
    };
    let path =
        match absolute_file(Path::new(path)).and_then(|p| fs::symlink_metadata(&p).map(|_| p)) {
            Ok(path) => path,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return output(ABSENT.as_bytes(), ExitCode::FAILURE);
            }
            Err(_) => return output(UNAVAILABLE.as_bytes(), ExitCode::FAILURE),
        };
    #[cfg(target_os = "linux")]
    match live_show::inspect(&path, id, true, pretty_show::project) {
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
