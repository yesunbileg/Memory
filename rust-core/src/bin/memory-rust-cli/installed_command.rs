//! Native Linux entry point for the explicitly built wheel command.
//! Native installed dispatch; unadmitted requests fail closed.

use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    io::Read,
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::MetadataExt,
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
};

use super::{
    ABSENT, STATUS_UNAVAILABLE, UNKNOWN_CHAT, absolute_file, live_show, live_show_pretty, output,
    status_projection,
};

#[path = "automatic_idle.rs"]
mod automatic_idle;
#[path = "browser_connect.rs"]
mod browser_connect;
#[path = "docs_recovery.rs"]
mod docs_recovery;
#[path = "local_build.rs"]
mod local_build;
#[path = "local_lifecycle_hook.rs"]
mod local_lifecycle_hook;
#[path = "local_preview.rs"]
mod local_preview;
#[path = "local_republish.rs"]
mod local_republish;
#[path = "local_sync.rs"]
mod local_sync;
#[path = "migration_preview.rs"]
mod migration_preview;
#[path = "portable_restore.rs"]
mod portable_restore;
#[path = "prompt_sync_handoff.rs"]
mod prompt_sync_handoff;
#[path = "protected_backup.rs"]
mod protected_backup;

enum Request {
    AutoDisable,
    AutoEnable,
    AutoStatus,
    CodexCollect(PathBuf),
    OpenCodeCollect(PathBuf),
    AutomaticIdle,
    ManualSync,
    DocsRecovery(Option<String>),
    Backup(PathBuf),
    Restore(PathBuf),
    Init {
        notebook: Option<String>,
        storage: Option<String>,
    },
    Status,
    Show(String),
    Preview(String),
    Build(Option<PathBuf>),
    Republish(String),
}

fn init_request(args: &[OsString]) -> Option<Request> {
    let mut notebook = None;
    let mut storage = None;
    // argparse accepts both split and attached long-option values. Split
    // only at the first '=' so an explicitly selected path can contain '='.
    let mut flags = args.iter();
    while let Some(option) = flags.next() {
        let option = option.to_str()?;
        let (flag, value) = match option.split_once('=') {
            Some(pair) => pair,
            None => (option, flags.next()?.to_str()?),
        };
        match flag {
            "--notebook-id"
                if notebook.is_none()
                    && !value.is_empty()
                    && value.len() <= 128
                    && value.as_bytes()[0].is_ascii_alphanumeric()
                    && value
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')) =>
            {
                notebook = Some(value.to_owned());
            }
            "--storage"
                if storage.is_none()
                    && !value.is_empty()
                    && !value.starts_with('~')
                    && !value.starts_with('-') =>
            {
                let path = Path::new(value);
                // Resolve only this explicitly supplied path, never open it.
                // Lexical edge cases still go through normal argument parsing.
                storage = Some(
                    path.canonicalize()
                        .or_else(|_| absolute_file(path))
                        .ok()?
                        .to_str()?
                        .to_owned(),
                );
            }
            _ => return None,
        }
    }
    Some(Request::Init { notebook, storage })
}

// Keep repeated slashes relative so joining the tail cannot replace HOME.
fn explicit_current_home_tail(path: &Path) -> Option<&Path> {
    let bytes = path.as_os_str().as_encoded_bytes();
    let tail = if bytes == b"~" {
        &b""[..]
    } else {
        bytes.strip_prefix(b"~/")?
    };
    let start = tail
        .iter()
        .position(|&byte| byte != b'/')
        .unwrap_or(tail.len());
    Some(Path::new(OsStr::from_bytes(&tail[start..])))
}

// Admit the caller's explicit current home without consulting the passwd
// database or expanding named users. The ordinary owner and no-replace
// publication checks still run on the resulting archive paths.
fn archive_home_path(path: &Path) -> Option<PathBuf> {
    let bytes = path.as_os_str().as_encoded_bytes();
    if !bytes.starts_with(b"~") {
        return Some(path.to_path_buf());
    }
    let tail = explicit_current_home_tail(path)?;
    let home = PathBuf::from(env::var_os("HOME")?);
    if !home.is_absolute()
        || home
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return None;
    }
    if tail
        .components()
        .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return None;
    }
    Some(home.join(tail).components().collect())
}

fn collect_request(platform: &OsString, options: &[OsString]) -> Option<Request> {
    let source = match options {
        [source] => source,
        [source, account] if account == "--account=local" => source,
        [account, source] if account == "--account=local" => source,
        [source, flag, account] if flag == "--account" && account == "local" => source,
        [flag, account, source] if flag == "--account" && account == "local" => source,
        _ => return None,
    };
    if source.is_empty() || source.as_encoded_bytes().starts_with(b"-") {
        return None;
    }
    let source = archive_home_path(Path::new(source))?;
    match platform.to_str()? {
        "codex" => Some(Request::CodexCollect(source)),
        "opencode" => Some(Request::OpenCodeCollect(source)),
        _ => None,
    }
}

fn read_request(args: &[OsString]) -> Option<(PathBuf, Request)> {
    let default = env::var_os("AI_MEMORY_DB").unwrap_or_else(|| "data/conversations.sqlite".into());
    let (database, tail): (OsString, &[OsString]) = match args {
        [flag, path, rest @ ..] if flag == "--db" => (path.clone(), rest),
        [flag, rest @ ..] if flag.to_str().is_some_and(|s| s.starts_with("--db=")) => {
            (flag.to_str()?.strip_prefix("--db=")?.into(), rest)
        }
        _ => (default, args),
    };
    if database.is_empty() || database.as_encoded_bytes().starts_with(b"-") {
        return None;
    }
    let read = match tail {
        [init, options @ ..] if init == "init" => init_request(options)?,
        [sync, flag] if sync == "sync" && flag == "--automatic" => Request::AutomaticIdle,
        [sync] if sync == "sync" => Request::ManualSync,
        [auto] if auto == "auto" => Request::AutoStatus,
        [auto, status] if auto == "auto" && status == "status" => Request::AutoStatus,
        [auto, off] if auto == "auto" && off == "off" => Request::AutoDisable,
        [auto, on] if auto == "auto" && on == "on" => Request::AutoEnable,
        [backup, destination]
            if backup == "backup"
                && !destination.is_empty()
                && !destination.as_encoded_bytes().starts_with(b"-") =>
        {
            let chosen = archive_home_path(Path::new(destination))?;
            let path = absolute_file(&chosen).ok()?;
            if path != env::current_dir().ok()?.join(&chosen) || path.to_str().is_none() {
                return None;
            }
            Request::Backup(path)
        }
        [restore, source]
            if restore == "restore"
                && !source.is_empty()
                && !source.as_encoded_bytes().starts_with(b"-") =>
        {
            let chosen = archive_home_path(Path::new(source))?;
            let path = absolute_file(&chosen).ok()?;
            if path != env::current_dir().ok()?.join(&chosen) {
                return None;
            }
            Request::Restore(path)
        }
        [recovery] if recovery == "docs-recovery" => Request::DocsRecovery(None),
        [recovery, flag, value]
            if recovery == "docs-recovery"
                && flag == "--segment-id"
                && !value.as_encoded_bytes().starts_with(b"-") =>
        {
            Request::DocsRecovery(Some(value.to_str()?.to_owned()))
        }
        [recovery, flag]
            if recovery == "docs-recovery"
                && flag
                    .to_str()
                    .is_some_and(|s| s.starts_with("--segment-id=")) =>
        {
            Request::DocsRecovery(Some(
                flag.to_str()?.strip_prefix("--segment-id=")?.to_owned(),
            ))
        }
        [collect, platform, options @ ..] if collect == "collect" => {
            collect_request(platform, options)?
        }
        [status] if status == "status" => Request::Status,
        [build] if build == "build" => Request::Build(None),
        [build, flag, destination]
            if build == "build"
                && flag == "--output"
                && !destination.is_empty()
                && !destination.as_encoded_bytes().starts_with(b"-") =>
        {
            Request::Build(Some(PathBuf::from(destination)))
        }
        [build, option] if build == "build" => {
            let destination = option.as_bytes().strip_prefix(b"--output=")?;
            if destination.is_empty() {
                return None;
            }
            Request::Build(Some(PathBuf::from(OsStr::from_bytes(destination))))
        }
        [preview, id] if preview == "preview" && !id.as_encoded_bytes().starts_with(b"-") => {
            Request::Preview(id.to_str()?.to_owned())
        }
        [preview, end, id] if preview == "preview" && end == "--" => {
            Request::Preview(id.to_str()?.to_owned())
        }
        [republish, id] if republish == "republish" && !id.as_encoded_bytes().starts_with(b"-") => {
            Request::Republish(id.to_str()?.to_owned())
        }
        [republish, end, id] if republish == "republish" && end == "--" => {
            Request::Republish(id.to_str()?.to_owned())
        }
        [show, id]
            if show == "show" && !id.is_empty() && !id.as_encoded_bytes().starts_with(b"-") =>
        {
            Request::Show(id.to_str()?.to_owned())
        }
        _ => return None,
    };
    // Expand the archive path only for these owner-protected commands.
    let path = if matches!(
        read,
        Request::Backup(_)
            | Request::Restore(_)
            | Request::CodexCollect(_)
            | Request::OpenCodeCollect(_)
            | Request::Preview(_)
            | Request::Republish(_)
            | Request::Build(_)
            | Request::ManualSync
    ) {
        archive_home_path(Path::new(&database))?
    } else if database.as_encoded_bytes().starts_with(b"~") {
        return None;
    } else {
        PathBuf::from(database)
    };
    let path = path.as_path();
    let database = if matches!(read, Request::Init { .. }) {
        let full = if path.is_absolute() {
            path.to_owned()
        } else {
            env::current_dir().ok()?.join(path)
        };
        if full
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            return None;
        }
        full
    } else {
        let expanded = absolute_file(path).ok()?;
        if matches!(read, Request::Restore(_))
            && (expanded != env::current_dir().ok()?.join(path) || expanded.to_str().is_none())
        {
            return None;
        }
        expanded
    };
    Some((database, read))
}

fn read_archive<T>(
    database: &Path,
    protected: Option<&live_show::ProtectedArchive>,
    installed_scope: bool,
    projection: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T, &'static str>,
) -> Option<Result<T, &'static str>> {
    if let Some(protected) = protected {
        Some(protected.inspect(projection))
    } else if installed_scope {
        live_show::inspect_cli_owner(database, false, projection)
    } else {
        None
    }
}

// An option-free init on an already-private, current-schema archive is
// Store.status(), not a new initialization or binding update. The portable
// Store also chmods to 0600 and migrates older schemas; neither may be silently
// skipped. Leave all such archives with the existing owner.
fn existing_init_status(database: &Path) -> Option<ExitCode> {
    let before = fs::symlink_metadata(database).ok()?;
    let uid = rustix::process::geteuid().as_raw();
    if uid == 0 || !private_init_metadata(&before, uid) {
        return None;
    }
    let result = live_show::inspect_cli_owner(database, false, |tx| {
        let current = fs::symlink_metadata(database).map_err(|_| "archive_unavailable")?;
        if !private_init_metadata(&current, uid)
            || (current.dev(), current.ino()) != (before.dev(), before.ino())
        {
            return Err("archive_unavailable");
        }
        // Option-free init previously belonged to the portable Store for
        // every existing archive. A projection failure is not a successful
        // init. Decline only inside this read-only owner, so the inspector
        // still verifies archive identity and its read deadline before any
        // compatibility dispatch. Ownership failures above remain errors.
        Ok(status_projection(tx, true).ok().flatten())
    })?;
    match result {
        Ok(Some(report)) => Some(output(&report, ExitCode::SUCCESS)),
        // The checked reader has declined the projection without making a
        // setting change. Keep the normal compatibility route.
        Ok(None) => None,
        Err(_) => Some(output(STATUS_UNAVAILABLE.as_bytes(), ExitCode::FAILURE)),
    }
}

fn private_init_metadata(meta: &fs::Metadata, uid: u32) -> bool {
    meta.is_file() && meta.uid() == uid && meta.nlink() == 1 && meta.mode() & 0o7777 == 0o600
}

fn try_native(args: &[OsString], installed_scope: bool) -> Option<ExitCode> {
    let (database, verb) = read_request(args)?;
    if let Request::Init { notebook, storage } = verb {
        if installed_scope
            && notebook.is_none()
            && storage.is_none()
            && fs::symlink_metadata(&database).is_ok()
        {
            // An observed existing archive is not a fresh-create candidate.
            return existing_init_status(&database);
        }
        return match memory_rust_catalog::init_archive::create_empty(&database, notebook.as_deref(), storage.as_deref()) {
            Ok(Some(data)) => Some(output(&data, ExitCode::SUCCESS)),
            Ok(None) => None,
            Err(code) => Some(output(
                format!("{{\"error\":{{\"code\":\"{code}\",\"message\":\"The native archive initializer could not confirm success. Inspect the destination before retrying.\"}}}}\n").as_bytes(),
                ExitCode::FAILURE,
            )),
        };
    }
    if let Request::Restore(backup) = &verb {
        return portable_restore::run(backup, &database);
    }
    if let Request::Build(destination) = &verb {
        return if installed_scope {
            local_build::run(&database, destination.as_deref())
        } else {
            None
        };
    }
    if let Request::Republish(id) = &verb {
        return if installed_scope {
            local_republish::run(&database, id)
        } else {
            None
        };
    }
    if let Request::Preview(id) = &verb {
        if !installed_scope {
            return None;
        }
        // Preserve the ordinary owner's chmod/migration semantics by admitting
        // only an already-private current-schema archive. Never select a new
        // compatibility owner following an admitted read failure.
        let uid = rustix::process::geteuid().as_raw();
        let before = match fs::symlink_metadata(&database) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Some(output(ABSENT.as_bytes(), ExitCode::FAILURE));
            }
            Ok(meta) if uid != 0 && private_init_metadata(&meta, uid) => meta,
            _ => return None,
        };
        let identity = (before.dev(), before.ino());
        let same_owner = || {
            fs::symlink_metadata(&database).is_ok_and(|meta| {
                private_init_metadata(&meta, uid) && (meta.dev(), meta.ino()) == identity
            })
        };
        return match live_show::inspect_cli_owner_at(&database, identity, |tx| {
            if !same_owner() {
                return Err("preview_unavailable");
            }
            local_preview::project(tx, id)
        }) {
            Some(Ok(local_preview::Projection::Missing)) => Some(output(
                b"{\"error\": {\"code\": \"invalid_configuration\", \"message\": \"Conversation does not exist\"}}\n",
                ExitCode::FAILURE,
            )),
            Some(Ok(local_preview::Projection::Empty(report))) => {
                Some(output(&report, ExitCode::SUCCESS))
            }
            None | Some(Ok(local_preview::Projection::Compatibility)) if same_owner() => None,
            _ => Some(output(
                b"{\"error\":{\"code\":\"native_preview_unavailable\",\"message\":\"Preview unavailable; archive retained.\"}}\n",
                ExitCode::FAILURE,
            )),
        };
    }
    if installed_scope
        && matches!(verb, Request::DocsRecovery(_))
        && fs::symlink_metadata(&database).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    {
        return Some(output(ABSENT.as_bytes(), ExitCode::FAILURE));
    }
    if matches!(verb, Request::ManualSync) {
        return if installed_scope {
            local_sync::run(&database).or_else(|| {
                let this = env::current_exe().ok()?;
                local_sync::run_first(&database, &this, rustix::process::geteuid().as_raw())
            })
        } else {
            None
        };
    }
    if matches!(verb, Request::AutomaticIdle) {
        return if installed_scope {
            automatic_idle::run(&database)
        } else {
            None
        };
    }
    if let Request::CodexCollect(source) = &verb {
        if !installed_scope {
            return None;
        }
        return Some(match memory_rust_catalog::import_writer::codex_first_rollout::ordinary_cli_codex(
            &database, source,
        )? {
            Ok(report) => output(&report, ExitCode::SUCCESS),
            Err(_) => output(
                b"{\"error\": {\"code\": \"codex_commit_unconfirmed\", \"message\": \"Inspect the archive before retrying this import.\"}}\n",
                ExitCode::FAILURE,
            ),
        });
    }
    if let Request::OpenCodeCollect(source) = &verb {
        if !installed_scope {
            return None;
        }
        return Some(match memory_rust_catalog::import_writer::opencode_json_rollout::ordinary_cli_opencode(
            &database, source,
        )? {
            Ok(report) => output(&report, ExitCode::SUCCESS),
            Err("opencode_scope_refused") => output(
                b"{\"error\": {\"code\": \"opencode_scope_refused\", \"message\": \"The existing archive did not match this donor batch; nothing was imported.\"}}\n",
                ExitCode::FAILURE,
            ),
            Err(_) => output(
                b"{\"error\": {\"code\": \"opencode_commit_unconfirmed\", \"message\": \"Inspect the archive before retrying this import.\"}}\n",
                ExitCode::FAILURE,
            ),
        });
    }
    // Admitting the archive and selecting a projection are separate. If a
    // selected archive changes during the read, do not open it via Python.
    let archive = live_show::ProtectedArchive::new(database.clone()).ok();
    match verb {
        Request::Init { .. } | Request::Restore(_) | Request::AutomaticIdle | Request::CodexCollect(_) | Request::OpenCodeCollect(_) | Request::Preview(_) | Request::Republish(_) | Request::Build(_) | Request::ManualSync => None,
        Request::AutoDisable if installed_scope => Some(
            match live_show::disable_cli_auto(&database, super::auto_projection)? {
                Ok(report) => output(&report, ExitCode::SUCCESS),
                Err(_) => output(
                    b"{\"error\":{\"code\":\"auto_disable_unconfirmed\",\"message\":\"Check automatic publication status before retrying.\"}}\n",
                    ExitCode::FAILURE,
                ),
            },
        ),
        Request::AutoEnable if installed_scope => Some(
            match live_show::enable_cli_auto_idle(&database, super::auto_projection)? {
                Ok(report) => output(&report, ExitCode::SUCCESS),
                Err(_) => output(
                    b"{\"error\":{\"code\":\"auto_enable_unconfirmed\",\"message\":\"Check automatic publication status before retrying.\"}}\n",
                    ExitCode::FAILURE,
                ),
            },
        ),
        Request::AutoDisable | Request::AutoEnable => None,
        Request::Backup(destination) => {
            if archive.is_none() && !installed_scope {
                return None;
            }
            protected_backup::run(archive.as_ref(), &database, &destination)
        }
        Request::AutoStatus => Some(
            match read_archive(
                &database,
                archive.as_ref(),
                installed_scope,
                super::auto_projection,
            )? {
                Ok(result) => output(&result, ExitCode::SUCCESS),
                Err(_) => output(STATUS_UNAVAILABLE.as_bytes(), ExitCode::FAILURE),
            },
        ),
        Request::DocsRecovery(segment) => Some(match read_archive(
            &database, archive.as_ref(), installed_scope,
            |tx| docs_recovery::project(tx, segment.as_deref()),
        )? {
            Ok(result) => output(&result, ExitCode::SUCCESS),
            Err(_) => output(
                b"{\"error\":{\"code\":\"native_docs_recovery_unavailable\",\"message\":\"Recovery details unavailable; retain the archive and its journal.\"}}\n",
                ExitCode::FAILURE,
            ),
        }),
        Request::Status => match read_archive(&database, archive.as_ref(), installed_scope, |tx| {
            status_projection(tx, true)
        })? {
            Ok(Some(result)) => Some(output(&result, ExitCode::SUCCESS)),
            Ok(None) => None,
            Err(_) => Some(output(STATUS_UNAVAILABLE.as_bytes(), ExitCode::FAILURE)),
        },
        Request::Show(id) => {
            enum Show {
                Projected(Vec<u8>),
                Missing,
                Unsupported,
            }
            match read_archive(&database, archive.as_ref(), installed_scope, |tx| {
                match live_show_pretty(tx, &id) {
                    Err("chat_missing") => Ok(Show::Missing),
                    Err("show_too_large" | "invalid_show_id" | "unsupported_show_value")
                        if archive.is_none() =>
                    {
                        Ok(Show::Unsupported)
                    }
                    Ok(value) => Ok(Show::Projected(value)),
                    Err(error) => Err(error),
                }
            })? {
                Ok(Show::Projected(result)) => Some(output(&result, ExitCode::SUCCESS)),
                Ok(Show::Missing) => Some(output(UNKNOWN_CHAT.as_bytes(), ExitCode::FAILURE)),
                Ok(Show::Unsupported) => None,
                Err(_) => Some(output(super::UNAVAILABLE.as_bytes(), ExitCode::FAILURE)),
            }
        }
    }
}

/// Execute the paired MCP Rust binary before consuming any stdio. The
/// service endpoint is still authenticated independently by the MCP binary.
pub fn isolated_mcp(args: &[OsString]) -> ExitCode {
    if let Ok(this) = env::current_exe() {
        let uid = rustix::process::geteuid().as_raw();
        if this.file_name().is_some_and(|name| name == "ai-memory") {
            if let Some(helper) = mcp_helper(&this, uid) {
                let _error = Command::new(helper).args(args).exec();
            }
        }
    }
    eprintln!("ai-memory: installed isolated MCP command unavailable.");
    ExitCode::FAILURE
}

fn trusted_script(path: &Path, uid: u32) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| {
        m.is_file()
            && (m.uid() == 0 || m.uid() == uid)
            && m.mode() & 0o6022 == 0
            && m.mode() & 0o111 != 0
    })
}

fn mcp_database(args: &[OsString], default: Option<OsString>) -> Option<PathBuf> {
    match args {
        [verb] if verb == "mcp" => Some(
            default
                .unwrap_or_else(|| "data/conversations.sqlite".into())
                .into(),
        ),
        [flag, path, verb] if flag == "--db" && verb == "mcp" => Some(path.into()),
        [flag, verb] if verb == "mcp" => Some(
            OsString::from_vec(flag.as_encoded_bytes().strip_prefix(b"--db=")?.to_vec()).into(),
        ),
        _ => None,
    }
}

fn trusted_mcp_elf(path: &Path, uid: u32) -> bool {
    // The launcher never follows a helper found through PATH or a writable
    // install ancestor. The trusted package owner is root or this user.
    let Some(parent) = path.parent() else {
        return false;
    };
    if parent.ancestors().any(|ancestor| {
        !fs::symlink_metadata(ancestor).is_ok_and(|m| {
            m.is_dir()
                && (m.uid() == 0 || m.uid() == uid)
                && (m.mode() & 0o022 == 0 || m.mode() & 0o1000 != 0)
        })
    }) || !trusted_script(path, uid)
    {
        return false;
    }
    // A Python/shell shim is never a candidate for this explicit native
    // route. A packaged binary copied from the wheel is one normal file.
    fs::File::open(path).is_ok_and(|mut file| {
        let mut elf = [0; 4];
        file.metadata().is_ok_and(|m| m.nlink() == 1)
            && file.read_exact(&mut elf).is_ok()
            && elf == *b"\x7fELF"
    })
}

// Prefer the canonical sibling; older native wheels use the isolated alias.
fn mcp_helper(this: &Path, uid: u32) -> Option<PathBuf> {
    let helper = this.with_file_name("memory-rust-mcp");
    match fs::symlink_metadata(&helper) {
        Ok(_) => trusted_mcp_elf(&helper, uid).then_some(helper),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let alias = this.with_file_name("memory-rust-mcp-isolated");
            trusted_mcp_elf(&alias, uid).then_some(alias)
        }
        Err(_) => None,
    }
}

fn default_mcp_storage() -> Option<PathBuf> {
    let home = match env::var_os("NOTEBOOKLM_HOME").filter(|v| !v.is_empty()) {
        Some(path) => {
            let path = archive_home_path(Path::new(&path))?;
            path.canonicalize().or_else(|_| absolute_file(&path)).ok()?
        }
        None => archive_home_path(Path::new("~"))?.join(".notebooklm"),
    };
    let profile = env::var("NOTEBOOKLM_PROFILE")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| {
            let file = fs::File::open(home.join("config.json")).ok()?;
            let mut data = Vec::new();
            file.take(65537).read_to_end(&mut data).ok()?;
            if data.len() > 65536 {
                return None;
            }
            let config: serde_json::Value = serde_json::from_slice(&data).ok()?;
            config
                .get("default_profile")?
                .as_str()
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "default".to_owned());
    let mut parts = Path::new(&profile).components();
    if !matches!(parts.next(), Some(std::path::Component::Normal(_))) || parts.next().is_some() {
        return None;
    }
    let root = home.join("profiles");
    let root = root.canonicalize().unwrap_or(root);
    let selected = root.join(&profile);
    let selected = selected.canonicalize().unwrap_or(selected);
    if !selected.starts_with(&root) || selected == root {
        return None;
    }
    let storage = selected.join("storage_state.json");
    let legacy = home.join("storage_state.json");
    if profile == "default" && !storage.exists() && legacy.exists() {
        Some(legacy)
    } else {
        Some(storage)
    }
}

fn native_mcp(this: &Path, uid: u32, args: &[OsString]) -> Option<ExitCode> {
    let db = mcp_database(args, env::var_os("AI_MEMORY_DB"))?;
    let refused = || {
        eprintln!("ai-memory: installed native MCP command or archive unavailable.");
        ExitCode::from(78)
    };
    let Some(helper) = mcp_helper(this, uid) else {
        return Some(refused());
    };
    if db.as_os_str().is_empty() || db.as_os_str().as_encoded_bytes().starts_with(b"-") {
        return Some(refused());
    }
    let Some(archive) = archive_home_path(&db).and_then(|p| absolute_file(&p).ok()) else {
        return Some(refused());
    };
    let preference = env::var_os("AI_MEMORY_MCP_LOCAL_CANDIDATE");
    let strict = preference.as_deref() == Some(OsStr::new("1"));
    let probe = |mode: &str, rest: &[&Path]| {
        Command::new(&helper)
            .arg(mode)
            .arg(&archive)
            .args(rest)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    };
    if strict || (preference.is_none() && probe("--ordinary-local-check-v1", &[])) {
        let _error = Command::new(&helper)
            .arg("--ordinary-local-v1")
            .arg(&archive)
            .exec();
        return Some(refused());
    }
    // Historical third wire slot is inert; never supply an interpreter.
    if let Some(storage) = default_mcp_storage() {
        let inert = Path::new("/usr/bin/false");
        if trusted_mcp_elf(inert, uid)
            && probe("--stdio-configured-native-probe-v1", &[&storage, inert])
        {
            let _error = Command::new(&helper)
                .arg("--stdio-configured-native-v1")
                .arg(&archive)
                .arg(storage)
                .arg(inert)
                .exec();
        }
    }
    Some(refused())
}

const INSTALLED_HELP: &str = "usage: ai-memory [-h] [--db PATH] COMMAND [ARGS...]\n\
\nLossless AI archive → NotebookLM → MCP\n\
\nOptions:\n\
  -h, --help    Show this help message and exit\n\
  --db PATH     Archive path (default: AI_MEMORY_DB or data/conversations.sqlite)\n\
\nNative commands (some require installed native components or a configured archive):\n\
  init, collect, preview, backup, restore, build, republish, sync,\n\
  docs-recovery, auto, status, show, connect, mcp, hook, masking-migration-plan\n";

fn installed_help_requested(args: &[OsString]) -> bool {
    let tail = match args {
        [flag, path, rest @ ..]
            if flag == "--db" && !path.is_empty() && !path.as_bytes().starts_with(b"-") =>
        {
            rest
        }
        [flag, rest @ ..]
            if flag
                .as_bytes()
                .strip_prefix(b"--db=")
                .is_some_and(|path| !path.is_empty() && !path.starts_with(b"-")) =>
        {
            rest
        }
        _ => args,
    };
    matches!(tail, [flag] if flag == "--help" || flag == "-h")
}

pub fn main_if_installed(args: &[OsString]) -> Option<ExitCode> {
    let this = env::current_exe().ok()?;
    if this
        .file_name()
        .is_some_and(|name| name == "memory-rust-cli")
    {
        if let Some(code) = migration_preview::try_owner(args) {
            return Some(code);
        }
    }
    if this.file_name().is_none_or(|name| name != "ai-memory") {
        return None;
    }
    if installed_help_requested(args) {
        return Some(output(INSTALLED_HELP.as_bytes(), ExitCode::SUCCESS));
    }
    let uid = rustix::process::geteuid().as_raw();
    if let Some(code) = native_mcp(&this, uid, args) {
        return Some(code);
    }
    if args == ["--native-prompt-sync-worker"] {
        return Some(prompt_sync_handoff::run(&this, uid));
    }
    let installed_scope = mcp_helper(&this, uid).is_some();
    let host = this.with_file_name("memory-rust-native-discovery");
    if trusted_mcp_elf(&host, uid) {
        if let Some(code) = browser_connect::try_run(args, &host, uid) {
            return Some(code);
        }
    }
    if installed_scope {
        if let Some(code) = local_lifecycle_hook::try_run(args, None) {
            return Some(code);
        }
        if let Some(code) = migration_preview::try_run(args) {
            return Some(code);
        }
    }
    if let Some(code) = try_native(args, installed_scope) {
        return Some(code);
    }
    if !installed_scope
        && matches!(
            args,
            [mode, _, verb, ..] if (mode == "--db" || mode == "--snapshot")
                && (verb == "show" || verb == "status")
        )
    {
        return None;
    }
    eprintln!("ai-memory: unsupported native command, arguments, or archive configuration.");
    Some(ExitCode::from(2))
}

#[cfg(test)]
mod init_tests {
    use super::*;

    #[test]
    fn explicit_current_home_tail_never_replaces_home() {
        assert_eq!(
            explicit_current_home_tail(Path::new("~")),
            Some(Path::new("")),
        );
        assert!(explicit_current_home_tail(Path::new("~someone/file")).is_none());
        let path = Path::new(OsStr::from_bytes(b"~///raw-\xff"));
        let tail = explicit_current_home_tail(path).unwrap();
        assert!(!tail.is_absolute());
        assert_eq!(tail.as_os_str().as_bytes(), b"raw-\xff");
    }

    fn parse(options: &[&str]) -> Option<Request> {
        let args: Vec<OsString> = options.iter().copied().map(OsString::from).collect();
        init_request(&args)
    }

    #[test]
    fn mcp_scope_only_matches_the_stock_invocations() {
        let command = |words: &[&str]| words.iter().map(OsString::from).collect::<Vec<_>>();
        let default = Some("chosen-default.sqlite".into());
        assert_eq!(
            mcp_database(&command(&["mcp"]), default),
            Some("chosen-default.sqlite".into()),
        );
        for pair in [
            ["--db", "non-default.sqlite", "mcp"].as_slice(),
            ["--db=non-default.sqlite", "mcp"].as_slice(),
        ] {
            assert_eq!(
                mcp_database(&command(pair), None),
                Some("non-default.sqlite".into()),
            );
        }
        assert!(mcp_database(&command(&["mcp", "--help"]), None).is_none());
        assert!(mcp_database(&command(&["--db", "x", "status"]), None).is_none());
        let encoded = OsString::from_vec(b"--db=fixture-\xff".to_vec());
        let path = mcp_database(&[encoded, "mcp".into()], None).unwrap();
        assert_eq!(path.as_os_str().as_encoded_bytes(), b"fixture-\xff");
    }

    #[test]
    fn existing_init_requires_exact_private_regular_file() {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
        let directory =
            env::temp_dir().join(format!("memory-init-metadata-{}", std::process::id()));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(directory.clone());
        let file = directory.join("archive.sqlite");
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&file)
            .unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        let uid = rustix::process::geteuid().as_raw();
        assert!(private_init_metadata(
            &fs::symlink_metadata(&file).unwrap(),
            uid
        ));
        for mode in [0o400, 0o640, 0o700, 0o1600] {
            fs::set_permissions(&file, fs::Permissions::from_mode(mode)).unwrap();
            assert!(!private_init_metadata(
                &fs::symlink_metadata(&file).unwrap(),
                uid
            ));
        }
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(!private_init_metadata(
            &fs::symlink_metadata(&file).unwrap(),
            uid.wrapping_add(1)
        ));
        let alias = directory.join("hardlink");
        fs::hard_link(&file, &alias).unwrap();
        assert!(!private_init_metadata(
            &fs::symlink_metadata(&file).unwrap(),
            uid
        ));
        fs::remove_file(alias).unwrap();
        let link = directory.join("symlink");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(!private_init_metadata(
            &fs::symlink_metadata(&link).unwrap(),
            uid
        ));
        assert!(!private_init_metadata(
            &fs::symlink_metadata(&directory).unwrap(),
            uid
        ));
    }

    #[test]
    fn init_accepts_attached_and_mixed_notebook_options() {
        for options in [
            ["--notebook-id", "synthetic-notebook"].as_slice(),
            ["--notebook-id=synthetic-notebook"].as_slice(),
        ] {
            assert!(matches!(
                parse(options),
                Some(Request::Init { notebook: Some(id), storage: None })
                    if id == "synthetic-notebook"
            ));
        }
        let root = env::current_dir().unwrap();
        let storage = root.join("synthetic=storage");
        let attached = format!("--storage={}", storage.display());
        assert!(matches!(
            parse(&[&attached, "--notebook-id", "synthetic-notebook"]),
            Some(Request::Init { notebook: Some(id), storage: Some(path) })
                if id == "synthetic-notebook" && Path::new(&path) == storage
        ));
    }

    #[test]
    fn init_declines_invalid_or_duplicate_attached_options() {
        for options in [
            ["--notebook-id="].as_slice(),
            ["--storage="].as_slice(),
            ["--notebook-id=-bad"].as_slice(),
            ["--storage=~/private"].as_slice(),
            ["--notebook-id"].as_slice(),
            ["--unknown=value"].as_slice(),
            ["--notebook-id=one", "--notebook-id", "two"].as_slice(),
        ] {
            assert!(parse(options).is_none());
        }
    }
}

#[cfg(test)]
mod ordinary_browser_route_test {
    use super::*;

    #[test]
    fn candidate_accepts_only_supported_connect_and_explicit_repair_arguments() {
        fn matches_command(args: &[&str]) -> bool {
            browser_connect::parse(&args.iter().map(OsString::from).collect::<Vec<_>>()).is_some()
        }
        let id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        assert!(matches_command(&["connect", "--extension-id", id]));
        assert!(matches_command(&[
            "--db",
            "archive",
            "connect",
            "--browser",
            "chromium",
            "--extension-id",
            id
        ]));
        assert!(matches_command(&[
            "connect",
            "--extension-id",
            id,
            "--repair-native"
        ]));
        assert!(!matches_command(&[
            "connect",
            "--repair-native",
            "--extension-id",
            id,
            "--repair-native"
        ]));
        assert!(!matches_command(&["connect", "--repair-native"]));
        assert!(!matches_command(&[
            "connect",
            "--extension-id",
            id,
            "--extension-id",
            id
        ]));
        assert!(!matches_command(&[
            "connect",
            "--extension-id",
            id,
            "--port",
            "8080"
        ]));
        assert!(!matches_command(&[
            "connect",
            "--extension-id",
            id,
            "--browser",
            ""
        ]));
    }
}
