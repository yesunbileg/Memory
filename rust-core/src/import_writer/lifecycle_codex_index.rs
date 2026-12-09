//! Exact lifecycle metadata from one indexed, closed Codex state database.
//! The legacy path owns active WAL and unsupported schemas. No source session
//! directory is enumerated; SQLite must use a single-ID B-tree lookup.

use std::{
    fmt::Write as _,
    fs::{self, File},
    io::{ErrorKind, Read},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use rusqlite::{Connection, OpenFlags, types::ValueRef};
use rustix::{
    fs::{Mode, OFlags, open},
    process::geteuid,
};
use serde_json::Value;

use super::{
    DetachedImportError, Result,
    codex_first_rollout::{closed_companion, identity, private_ancestors, private_file},
    storage,
};

const NO: DetachedImportError = DetachedImportError::RequiresReconciliation;
const MAX_INDEX: u64 = 64 * 1024 * 1024;
const MAX_METADATA: usize = 4096;

type Stamp = (u64, u64, u64, i64, i64, i64, i64);

#[derive(PartialEq, Eq)]
pub(super) struct IndexWitness {
    root: Stamp,
    path: Option<PathBuf>,
    database: Option<Stamp>,
    title: Option<String>,
    model: Option<String>,
}

pub(super) fn codex_home(source: &Path) -> Option<&Path> {
    source.ancestors().find_map(|part| {
        matches!(
            part.file_name().and_then(|n| n.to_str()),
            Some("sessions" | "archived_sessions")
        )
        .then(|| part.parent())
        .flatten()
    })
}

fn verified_root(root: &Path) -> Result<Stamp> {
    private_ancestors(root)?;
    let metadata = fs::symlink_metadata(root).map_err(|_| NO)?;
    if !metadata.is_dir()
        || metadata.mode() & 0o7777 != 0o700
        || metadata.uid() != geteuid().as_raw()
    {
        return Err(NO);
    }
    Ok(identity(&metadata))
}

fn highest(root: &Path) -> Result<Option<PathBuf>> {
    for version in (1..=128).rev() {
        let path = root.join(format!("state_{version}.sqlite"));
        match fs::symlink_metadata(&path) {
            Ok(metadata) if private_file(&metadata) => return Ok(Some(path)),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            // Python skips symlinks/nonfiles; do not reinterpret inaccessible
            // or unexpected candidates as proof of an absent canonical index.
            _ => return Err(NO),
        }
    }
    Ok(None)
}

fn check_database(path: &Path) -> Result<Stamp> {
    for suffix in ["-wal", "-shm", "-journal"] {
        match fs::symlink_metadata(closed_companion(path, suffix)) {
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            _ => return Err(NO),
        }
    }
    let named = fs::symlink_metadata(path).map_err(|_| NO)?;
    if !private_file(&named) || named.size() > MAX_INDEX {
        return Err(NO);
    }
    let mut file = File::from(
        open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| NO)?,
    );
    let mut header = [0; 20];
    file.read_exact(&mut header).map_err(|_| NO)?;
    if &header[..16] != b"SQLite format 3\0"
        || header[18..20] != [1, 1]
        || identity(&file.metadata().map_err(|_| NO)?) != identity(&named)
    {
        return Err(NO);
    }
    Ok(identity(&named))
}

fn uri(path: &Path) -> String {
    let mut uri = String::from("file:");
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            uri.push(char::from(byte));
        } else {
            let _ = write!(uri, "%{byte:02X}");
        }
    }
    uri.push_str("?mode=ro&immutable=1");
    uri
}

pub(super) fn witness(home: &Path, session: &str) -> Result<IndexWitness> {
    let root = verified_root(home)?;
    let path = highest(home)?;
    let Some(path) = path else {
        if verified_root(home)? != root {
            return Err(NO);
        }
        return Ok(IndexWitness {
            root,
            path: None,
            database: None,
            title: None,
            model: None,
        });
    };
    let database = check_database(&path)?;
    let db = Connection::open_with_flags(
        uri(&path),
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(storage)?;
    let deadline = Instant::now() + Duration::from_millis(250);
    db.progress_handler(100, Some(move || Instant::now() >= deadline));
    db.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY;")
        .map_err(storage)?;
    let ordinary: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_list('threads') WHERE schema='main' AND name='threads' AND type='table')
         AND (SELECT count(*) FROM pragma_table_xinfo('threads')
              WHERE hidden=0 AND name IN ('id','title','model'))=3",
        [], |row| row.get(0),
    ).map_err(storage)?;
    if !ordinary {
        return Err(NO);
    }
    let sql = "SELECT id,title,model FROM main.threads AS selected WHERE id=?1";
    let mut explain = db
        .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .map_err(storage)?;
    let mut plan = explain.query([session]).map_err(storage)?;
    let detail: String = plan
        .next()
        .map_err(storage)?
        .ok_or(NO)?
        .get(3)
        .map_err(storage)?;
    if !detail.starts_with("SEARCH selected USING ")
        || !detail.ends_with(" (id=?)")
        || plan.next().map_err(storage)?.is_some()
    {
        return Err(NO);
    }
    let mut stmt = db.prepare(sql).map_err(storage)?;
    let mut rows = stmt.query([session]).map_err(storage)?;
    let read = |column| -> Result<Option<String>> {
        match column {
            ValueRef::Null => Ok(None),
            ValueRef::Text(value) if value.len() <= MAX_METADATA => {
                let value = std::str::from_utf8(value).map_err(|_| NO)?;
                // Indexed text overrides are source metadata, not an input
                // to the unported Python XML context-title fallback.
                if value.contains('\0') {
                    return Err(NO);
                }
                Ok((!value.is_empty()).then(|| value.to_owned()))
            }
            _ => Err(NO),
        }
    };
    let (title, model) = if let Some(row) = rows.next().map_err(storage)? {
        if row.get_ref(0).map_err(storage)? != ValueRef::Text(session.as_bytes()) {
            return Err(NO);
        }
        let title = read(row.get_ref(1).map_err(storage)?)?;
        let model = read(row.get_ref(2).map_err(storage)?)?;
        if rows.next().map_err(storage)?.is_some()
            || title
                .as_deref()
                .is_some_and(|value| value.contains("<codex_internal_context"))
        {
            return Err(NO);
        }
        (title, model)
    } else {
        (None, None)
    };
    if check_database(&path)? != database
        || highest(home)?.as_ref() != Some(&path)
        || verified_root(home)? != root
    {
        return Err(NO);
    }
    Ok(IndexWitness {
        root,
        path: Some(path),
        database: Some(database),
        title,
        model,
    })
}

impl IndexWitness {
    // A nonempty raw indexed value is identical to the existing normalized
    // witness. Empty/null/missing rows remain on the portable receipt path.
    pub(super) fn matches_refresh(&self, title: &str, model: &str) -> bool {
        self.path.is_some()
            && !title.is_empty()
            && !model.is_empty()
            && self.title.as_deref() == Some(title)
            && self.model.as_deref() == Some(model)
    }

    pub(super) fn enrich(&self, record: &mut Value) -> Result<()> {
        if let Some(title) = self.title.as_ref() {
            record["title"] = Value::String(title.clone());
        }
        if let Some(model) = self.model.as_ref() {
            record["models"].as_array().ok_or(NO)?;
            // The decoder appends the rollout's final current model when
            // absent from messages. Legacy uses the indexed model in its
            // place, so derive message models again with exact first order.
            let observed: Vec<Value> = record["messages"]
                .as_array()
                .ok_or(NO)?
                .iter()
                .filter_map(|message| message.get("model").cloned())
                .collect();
            let mut projected = Vec::new();
            for item in observed.into_iter().chain([Value::String(model.clone())]) {
                if !projected.contains(&item) {
                    projected.push(item);
                }
            }
            record["models"] = Value::Array(projected);
        }
        Ok(())
    }
}
