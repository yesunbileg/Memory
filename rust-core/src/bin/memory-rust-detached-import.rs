#![forbid(unsafe_code)]

//! Internal child for the Python-orchestrated detached copy import.
//! Takes exactly one already-private, unlinked stage; never an original or a
//! user destination. Do not launch independently on live archive paths.

use memory_rust_catalog::{
    import::ImportError,
    import_writer::{DetachedImportError, apply_detached_import},
};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::{
    env,
    fs::{self, File, Metadata},
    io::{self, Read, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};

const STAGE_PREFIX: &str = ".memory-detached-import-";
const STAGE_FILENAME: &str = "archive.sqlite";
const MAX_PACKET: usize = 16 * 1024 * 1024;
const PROTOCOL_VERSION: u64 = 1;

type Result<T> = std::result::Result<T, &'static str>;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Identity {
    dev: u64,
    ino: u64,
    uid: u32,
    mode: u32,
}

impl Identity {
    fn from(meta: &Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            uid: meta.uid(),
            mode: meta.mode(),
        }
    }
}

struct Stage {
    path: PathBuf,
    parent: PathBuf,
    directory: File,
    snapshot: File,
    directory_identity: Identity,
    snapshot_identity: Identity,
}

fn no_sidecars(path: &Path) -> Result<()> {
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(suffix);
        match fs::symlink_metadata(&sidecar) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Ok(_) => return Err("unsafe_stage"),
            Err(_) => return Err("stage_unavailable"),
        }
    }
    Ok(())
}

fn is_private_directory(meta: &Metadata) -> bool {
    meta.is_dir() && meta.mode() & 0o7777 == 0o700
}

fn is_private_file(meta: &Metadata) -> bool {
    meta.is_file() && meta.mode() & 0o7777 == 0o600 && meta.nlink() == 1
}

impl Stage {
    fn open(path: PathBuf) -> Result<Self> {
        if !path.is_absolute() || path.file_name().and_then(|f| f.to_str()) != Some(STAGE_FILENAME)
        {
            return Err("unsafe_stage");
        }
        let parent = path.parent().ok_or("unsafe_stage")?.to_owned();
        let private_name = parent
            .file_name()
            .and_then(|f| f.to_str())
            .and_then(|f| f.strip_prefix(STAGE_PREFIX))
            .is_some_and(|suffix| !suffix.is_empty());
        if !private_name {
            return Err("unsafe_stage");
        }
        let canonical = parent.canonicalize().map_err(|_| "stage_unavailable")?;
        if canonical != parent {
            return Err("unsafe_stage");
        }
        let dir_meta = fs::symlink_metadata(&parent).map_err(|_| "stage_unavailable")?;
        let file_meta = fs::symlink_metadata(&path).map_err(|_| "stage_unavailable")?;
        if !is_private_directory(&dir_meta)
            || !is_private_file(&file_meta)
            || dir_meta.uid() != file_meta.uid()
            || dir_meta.dev() != file_meta.dev()
        {
            return Err("unsafe_stage");
        }
        no_sidecars(&path)?;
        let directory = File::open(&parent).map_err(|_| "stage_unavailable")?;
        let snapshot = File::open(&path).map_err(|_| "stage_unavailable")?;
        let mut stage = Self {
            path,
            parent,
            directory,
            snapshot,
            directory_identity: Identity::from(&dir_meta),
            snapshot_identity: Identity::from(&file_meta),
        };
        stage.recheck()?;

        let mut header = [0; 100];
        stage.snapshot.read_exact(&mut header).map_err(|error| {
            if error.kind() == io::ErrorKind::UnexpectedEof {
                "unsupported_archive"
            } else {
                "stage_unavailable"
            }
        })?;
        if &header[..16] != b"SQLite format 3\0" {
            return Err("unsupported_archive");
        }
        if header[18..=19] != [1, 1] {
            return Err("unsafe_stage");
        }
        Ok(stage)
    }

    fn recheck(&self) -> Result<()> {
        let live_dir = fs::symlink_metadata(&self.parent).map_err(|_| "stage_changed")?;
        let live_file = fs::symlink_metadata(&self.path).map_err(|_| "stage_changed")?;
        let held_dir = self.directory.metadata().map_err(|_| "stage_changed")?;
        let held_file = self.snapshot.metadata().map_err(|_| "stage_changed")?;
        if self.parent.canonicalize().map_err(|_| "stage_changed")? != self.parent
            || !is_private_directory(&live_dir)
            || !is_private_directory(&held_dir)
            || !is_private_file(&live_file)
            || !is_private_file(&held_file)
            || Identity::from(&live_dir) != self.directory_identity
            || Identity::from(&held_dir) != self.directory_identity
            || Identity::from(&live_file) != self.snapshot_identity
            || Identity::from(&held_file) != self.snapshot_identity
        {
            return Err("stage_changed");
        }
        no_sidecars(&self.path).map_err(|_| "stage_changed")
    }
}

fn read_packet() -> Result<Vec<Value>> {
    let mut bytes = Vec::new();
    io::stdin()
        .lock()
        .take(MAX_PACKET as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "invalid_input")?;
    if bytes.len() > MAX_PACKET {
        return Err("packet_too_large");
    }
    let mut parsed: Value = serde_json::from_slice(&bytes).map_err(|_| "invalid_input")?;
    let object = parsed.as_object_mut().ok_or("invalid_input")?;
    if object.len() != 2
        || object.get("protocol_version").and_then(Value::as_u64) != Some(PROTOCOL_VERSION)
    {
        return Err("invalid_input");
    }
    match object.remove("conversations") {
        Some(Value::Array(conversations)) if conversations.len() <= 100 => Ok(conversations),
        Some(Value::Array(_)) => Err("packet_too_large"),
        _ => Err("invalid_input"),
    }
}

fn import_error(error: DetachedImportError) -> &'static str {
    match error {
        DetachedImportError::InvalidInput(ImportError::PacketTooLarge) => "packet_too_large",
        DetachedImportError::InvalidInput(ImportError::RequiresPythonReconciliation) => {
            "unsupported_input"
        }
        DetachedImportError::InvalidInput(_) => "invalid_input",
        DetachedImportError::OwnerRequired => "unsafe_stage",
        DetachedImportError::UnsupportedArchive => "unsupported_archive",
        DetachedImportError::UnsupportedState => "unsupported_state",
        DetachedImportError::RequiresReconciliation => "requires_reconciliation",
        DetachedImportError::Busy => "archive_busy",
        DetachedImportError::Storage => "storage_failed",
        DetachedImportError::CommitUnconfirmed => "commit_unconfirmed",
    }
}

fn run() -> Result<Value> {
    let mut args = env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new("--staged-copy")) {
        return Err("invalid_arguments");
    }
    let path = args
        .next()
        .filter(|s| !s.is_empty())
        .ok_or("invalid_arguments")?;
    if args.next().is_some() {
        return Err("invalid_arguments");
    }
    let conversations = read_packet()?;
    let stage = Stage::open(PathBuf::from(path))?;
    let mut db = Connection::open_with_flags(
        &stage.path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| "stage_unavailable")?;
    stage.recheck()?;
    db.busy_timeout(Duration::from_millis(250))
        .map_err(|_| "storage_failed")?;
    db.execute_batch(
        "PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL; PRAGMA temp_store=MEMORY;",
    )
    .map_err(|_| "storage_failed")?;
    let summary = apply_detached_import(&mut db, &conversations).map_err(import_error)?;
    db.close().map_err(|_| "commit_unconfirmed")?;
    stage.recheck()?;
    let mut receipt = json!({
        "protocol_version": PROTOCOL_VERSION,
        "inserted": summary.inserted,
        "exact_replays": summary.exact_replays,
    });
    if summary.appended > 0 {
        receipt["appended"] = json!(summary.appended);
    }
    Ok(receipt)
}

fn main() -> ExitCode {
    let error = match run() {
        Ok(value) => {
            let mut stdout = io::stdout().lock();
            if writeln!(stdout, "{value}")
                .and_then(|_| stdout.flush())
                .is_ok()
            {
                return ExitCode::SUCCESS;
            }
            "commit_unconfirmed"
        }
        Err(error) => error,
    };
    let _ = writeln!(io::stderr().lock(), "{error}");
    ExitCode::FAILURE
}
