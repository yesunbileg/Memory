//! Read-only selection for the ordinary OpenCode JSON directory importer.
//! This does not admit any archive writer or decode any conversation content.
use super::codex_first_rollout::sealed_archive_packet;
use super::{DetachedImportError, Result};
use rustix::fs::{Mode, OFlags, open};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::ErrorKind,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
};

const NO: DetachedImportError = DetachedImportError::RequiresReconciliation;
const MAX_ENTRIES: usize = 8192;
const MAX_PATH: usize = 8192;
const MAX_REPLY: usize = 2 * 1024 * 1024;
type Stamp = (u64, u64, u32, i64, i64, i64, i64);

fn stamp(m: &fs::Metadata) -> Stamp {
    (
        m.dev(),
        m.ino(),
        m.mode(),
        m.mtime(),
        m.mtime_nsec(),
        m.ctime(),
        m.ctime_nsec(),
    )
}

// A missing optional directory is normal. Non-directories, symlink traversal,
// invalid encodings and inaccessible paths are left to the portable selector.
fn named(path: &Path) -> Result<Option<Stamp>> {
    if path.to_str().filter(|s| s.len() <= MAX_PATH).is_none() {
        return Err(NO);
    }
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Ok(m) if m.is_dir() && path.canonicalize().map_err(|_| NO)? == path => Ok(Some(stamp(&m))),
        _ => Err(NO),
    }
}

fn no_database(root: &Path) -> Result<()> {
    match fs::symlink_metadata(root.join("opencode.db")) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        _ => Err(NO),
    }
}

#[derive(Default)]
struct Scan {
    watched: Vec<(PathBuf, Option<Stamp>)>,
    entries: usize,
}

impl Scan {
    fn watch(&mut self, path: &Path) -> Result<Option<Stamp>> {
        if self.watched.len() >= MAX_ENTRIES {
            return Err(NO);
        }
        let value = named(path)?;
        self.watched.push((path.to_owned(), value));
        Ok(value)
    }

    fn list(&mut self, path: &Path) -> Result<Vec<(String, fs::FileType)>> {
        let Some(expected) = self.watch(path)? else {
            return Ok(Vec::new());
        };
        // Anchor the read to the opened directory, never a matching session
        // entry. Verify its name and inode again after collecting the names.
        let fd = File::from(
            open(
                path,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|_| NO)?,
        );
        if stamp(&fd.metadata().map_err(|_| NO)?) != expected {
            return Err(NO);
        }
        let mut result = Vec::new();
        let fd_path = format!("/proc/self/fd/{}", fd.as_raw_fd());
        for entry in fs::read_dir(fd_path).map_err(|_| NO)? {
            self.entries += 1;
            if self.entries > MAX_ENTRIES {
                return Err(NO);
            }
            let entry = entry.map_err(|_| NO)?;
            let name = entry.file_name().into_string().map_err(|_| NO)?;
            let kind = entry.file_type().map_err(|_| NO)?;
            result.push((name, kind));
        }
        if stamp(&fd.metadata().map_err(|_| NO)?) != expected || named(path)? != Some(expected) {
            return Err(NO);
        }
        // UTF-8 byte ordering agrees with Python's Unicode codepoint order.
        result.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(result)
    }

    fn stable(&self) -> Result<()> {
        for (path, expected) in &self.watched {
            if named(path)? != *expected {
                return Err(NO);
            }
        }
        Ok(())
    }
}

fn session_name(name: &str) -> bool {
    // Same case-sensitive basename glob as Path.match("ses_*.json").
    // In particular, do not apply the narrower native decoder ID grammar.
    name.starts_with("ses_") && name.ends_with(".json")
}

fn select(root: &Path) -> Result<Vec<String>> {
    if !root.is_absolute() || root.canonicalize().map_err(|_| NO)? != root {
        return Err(NO);
    }
    let mut scan = Scan::default();
    if scan.watch(root)?.is_none() {
        return Err(NO);
    }
    no_database(root)?;
    scan.watch(&root.join("storage"))?;
    let mut seen = HashSet::new();
    let mut selected = Vec::new();
    // The original selector's insertion order is modern first, then legacy;
    // within each layout both project names and session names are sorted.
    // A duplicate basename is owned by its first encountered project, even
    // if that source will later fail to decode. Never promote a lower priority.
    for (legacy, projects) in [
        (false, root.join("storage/session")),
        (true, root.join("project")),
    ] {
        for (project, kind) in scan.list(&projects)? {
            // The portable selector skips project symlinks and non-directories.
            if !kind.is_dir() {
                continue;
            }
            let project = projects.join(project);
            let info = if legacy {
                if scan.watch(&project)?.is_none() {
                    return Err(NO);
                }
                scan.watch(&project.join("storage"))?;
                scan.watch(&project.join("storage/session"))?;
                project.join("storage/session/info")
            } else {
                project
            };
            for (name, kind) in scan.list(&info)? {
                if !session_name(&name) {
                    continue;
                }
                // Python enumerates matching non-regular entries too. Rather
                // than suppress their errors or promote duplicates, defer
                // the entire selection if any matching entry is not regular.
                if !kind.is_file() {
                    return Err(NO);
                }
                if seen.insert(name.clone()) {
                    let path = info.join(name);
                    let relative = path.strip_prefix(root).map_err(|_| NO)?;
                    let value = relative
                        .to_str()
                        .filter(|s| s.len() <= MAX_PATH)
                        .ok_or(NO)?;
                    selected.push(value.to_owned());
                }
            }
        }
    }
    scan.stable()?;
    no_database(root)?;
    Ok(selected)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    root: PathBuf,
}

pub fn run_private_directory_select(fd: &str) -> std::result::Result<Value, &'static str> {
    let inner = || -> Result<Value> {
        let wire = sealed_archive_packet(fd, "memory-opencode-directory-select")?;
        let request: Request = serde_json::from_slice(&wire).map_err(|_| NO)?;
        if request.version != 1 {
            return Err(NO);
        }
        let paths = select(&request.root)?;
        let result = json!({"version": 1, "paths": paths});
        if serde_json::to_vec(&result).map_err(|_| NO)?.len() + 1 > MAX_REPLY {
            return Err(NO);
        }
        Ok(result)
    };
    inner().map_err(|_| "opencode_directory_select_legacy")
}
