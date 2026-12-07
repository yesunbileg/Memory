//! Native archive browsing for a closed backup or an explicitly protected WAL.

use crate::{
    fallback_width,
    live_show::{ProtectedArchive, inspect_cli_owner},
    local_flow, messages,
};
use memory_rust_catalog::{
    storage::{
        ChronologicalPage, chronological_first_page, detached_matching_page,
        detached_provider_page, inspect_detached_chronology,
    },
    terminal_chat::{
        ArchiveCommand, ChatNavigator, Effect, Key, MAX_ITEMS, MessageRequest, Provider,
        render_archive_help,
    },
};
use rusqlite::Transaction;
use rustix::termios::{
    OptionalActions, QueueSelector, SpecialCodeIndex, Termios, tcflush, tcgetattr, tcgetwinsize,
    tcsetattr,
};
use serde_json::Value;
use std::{
    env,
    ffi::OsString,
    fs,
    io::{self, BufRead, BufReader, IsTerminal, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Command,
};

pub fn interactive() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal()
}

pub fn run(path: &Path, limit: usize, width: Option<usize>) -> Result<(), &'static str> {
    let limit = limit.min(MAX_ITEMS);
    inspect_detached_chronology(path, limit, |tx, chats| {
        browse(Archive::Detached(tx, chats), limit, width, None)
    })
}

const ENROLLMENT_REJECTED: &str = "archive_not_eligible_for_native_enrollment";

fn enrolled_identity(path: &Path, expected: &str) -> Result<(), &'static str> {
    if !path.is_absolute() || path.canonicalize().ok().as_deref() != Some(path) {
        return Err(ENROLLMENT_REJECTED);
    }
    let uid = rustix::process::geteuid().as_raw();
    let parent = path.parent().ok_or(ENROLLMENT_REJECTED)?;
    let directory = fs::symlink_metadata(parent).map_err(|_| ENROLLMENT_REJECTED)?;
    let file = fs::symlink_metadata(path).map_err(|_| ENROLLMENT_REJECTED)?;
    // No write bit on either inode, no group/world access, and no alias.
    if !directory.is_dir()
        || directory.uid() != uid
        || directory.mode() & 0o277 != 0
        || !file.is_file()
        || file.uid() != uid
        || file.mode() & 0o277 != 0
        || file.nlink() != 1
    {
        return Err(ENROLLMENT_REJECTED);
    }
    // A separately held writable descriptor would break the offline contract.
    // Enrollment always requires a completed backup, never an active writer.
    let mut entries = fs::read_dir(parent).map_err(|_| ENROLLMENT_REJECTED)?;
    if !entries
        .next()
        .is_some_and(|entry| entry.is_ok_and(|v| v.path() == path))
        || entries.next().is_some()
    {
        return Err(ENROLLMENT_REJECTED);
    }
    let stamp = format!(
        "{}:{}:{}:{}:{}",
        file.dev(),
        file.ino(),
        file.size(),
        i128::from(file.mtime()) * 1_000_000_000 + i128::from(file.mtime_nsec()),
        i128::from(file.ctime()) * 1_000_000_000 + i128::from(file.ctime_nsec()),
    );
    if stamp != expected {
        return Err(ENROLLMENT_REJECTED);
    }
    Ok(())
}

fn provider_unbound(tx: &Transaction<'_>) -> Result<(), &'static str> {
    // Keep the automatic native path strictly local: an archive with an
    // existing account binding or auto sync request belongs in Textual.
    let provider_bound: bool = tx
        .query_row(
            r#"SELECT EXISTS(
                SELECT 1 FROM main.settings
                WHERE key IN ('notebook_id','storage_path','docs_web_session',
                              'notebook_identity','tui_auto_sync')
                  AND value NOT IN ('null','false','""','{}')
            )"#,
            [],
            |row| row.get(0),
        )
        .map_err(|_| ENROLLMENT_REJECTED)?;
    if provider_bound {
        return Err(ENROLLMENT_REJECTED);
    }
    Ok(())
}

fn enrolled_scope(tx: &Transaction<'_>, chats: &ChronologicalPage) -> Result<(), &'static str> {
    if chats.has_more {
        return Err(ENROLLMENT_REJECTED);
    }
    provider_unbound(tx)?;
    // Disallow silent native excerpts or a hidden page of conversations in
    // the automatically selected shell. The separate explicit snapshot
    // tool is still available for broader bounded previews.
    let excerpt_needed: bool = tx
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM main.messages
                WHERE typeof(text)!='text' OR length(text)>2048 OR instr(text,char(0))>0
                   OR typeof(sequence)!='integer' OR sequence<=0
                   OR typeof(id)!='text' OR length(id)!=64 OR id GLOB '*[^a-f0-9]*'
                   OR role NOT IN ('user','assistant')
                   OR kind NOT IN ('text','progress','thinking_summary')
             ) OR EXISTS(
                SELECT 1 FROM main.messages
                GROUP BY conversation_id HAVING COUNT(*)>500
             )",
            [],
            |row| row.get(0),
        )
        .map_err(|_| ENROLLMENT_REJECTED)?;
    if excerpt_needed {
        return Err(ENROLLMENT_REJECTED);
    }
    ChatNavigator::new(chats)?;
    Ok(())
}

pub fn probe_enrolled(path: &Path, stamp: &str) -> Result<(), &'static str> {
    enrolled_identity(path, stamp)?;
    inspect_detached_chronology(path, MAX_ITEMS, |tx, chats| enrolled_scope(tx, &chats))?;
    enrolled_identity(path, stamp)
}

pub fn run_enrolled(path: &Path, stamp: &str) -> Result<(), &'static str> {
    if !interactive() {
        return Err("enrolled_terminal_requires_tty");
    }
    enrolled_identity(path, stamp)?;
    inspect_detached_chronology(path, MAX_ITEMS, |tx, chats| {
        enrolled_scope(tx, &chats)?;
        enrolled_identity(path, stamp)?;
        let summary = SnapshotSummary::new(tx)?;
        browse(Archive::Detached(tx, chats), MAX_ITEMS, None, Some(summary))
    })
}

pub fn run_protected(
    path: PathBuf,
    limit: usize,
    width: Option<usize>,
) -> Result<(), &'static str> {
    let archive = ProtectedArchive::new(path)?;
    browse(
        Archive::Protected(&archive),
        limit.min(MAX_ITEMS),
        width,
        None,
    )
}

const OWNER_UNAVAILABLE: &str = "local_browse_requires_small_private_unbound_wal";
const OWNER_CHANGED: &str = "local_browse_archive_changed";

pub(super) struct LocalOwner {
    pub(super) path: PathBuf,
    pub(super) identity: (u64, u64),
    pub(super) instance: String,
    pub(super) shim: Option<PathBuf>,
}

fn file_identity(path: &Path) -> Result<(u64, u64), &'static str> {
    let file = path.symlink_metadata().map_err(|_| OWNER_CHANGED)?;
    file.is_file()
        .then_some((file.dev(), file.ino()))
        .ok_or(OWNER_CHANGED)
}

fn instance(tx: &Transaction<'_>) -> Result<String, &'static str> {
    let raw: String = tx
        .query_row(
            "SELECT value FROM main.settings WHERE key='archive_instance_id'",
            [],
            |row| row.get(0),
        )
        .map_err(|_| OWNER_UNAVAILABLE)?;
    let value: String = serde_json::from_str(&raw).map_err(|_| OWNER_UNAVAILABLE)?;
    if value.len() != 32
        || !value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(OWNER_UNAVAILABLE);
    }
    Ok(value)
}

impl LocalOwner {
    pub(super) fn read<T>(
        &self,
        project: impl FnOnce(&Transaction<'_>) -> Result<T, &'static str>,
    ) -> Result<T, &'static str> {
        if file_identity(&self.path)? != self.identity {
            return Err(OWNER_CHANGED);
        }
        let result = inspect_cli_owner(&self.path, true, |tx| {
            if file_identity(&self.path)? != self.identity || instance(tx)? != self.instance {
                return Err(OWNER_CHANGED);
            }
            provider_unbound(tx)?;
            project(tx)
        })
        .ok_or(OWNER_UNAVAILABLE)??;
        if file_identity(&self.path)? != self.identity {
            return Err(OWNER_CHANGED);
        }
        Ok(result)
    }

    pub(super) fn check(&self) -> Result<(), &'static str> {
        self.read(|_| Ok(()))
    }

    fn display_portable_help(&self) -> Result<bool, &'static str> {
        self.check()?;
        let Some(shim) = self
            .shim
            .as_deref()
            .filter(|path| crate::installed_mem::trusted_shim(path))
        else {
            return Ok(false);
        };
        let original = tcgetattr(io::stdin()).map_err(|_| "input_unavailable")?;
        tcflush(io::stdin(), QueueSelector::IFlush).map_err(|_| "input_unavailable")?;
        // No archive path, command text, config, or user data enters this
        // fixed compatibility view. The query-only transactions are gone.
        let finished = Command::new(shim)
            .arg("--offline-help-view")
            .env_clear()
            .env("TERM", env::var_os("TERM").unwrap_or_else(|| "dumb".into()))
            .env("LC_ALL", "C.UTF-8")
            .status()
            .is_ok_and(|status| status.success());
        tcsetattr(io::stdin(), OptionalActions::Now, &original).map_err(|_| "input_unavailable")?;
        tcflush(io::stdin(), QueueSelector::IFlush).map_err(|_| "input_unavailable")?;
        self.check()?;
        Ok(finished)
    }
}

pub fn run_owner(path: PathBuf, shim: Option<PathBuf>) -> Result<(), &'static str> {
    let (owner, summary) = admit_owner(path, shim)?;
    browse(Archive::Owner(&owner), MAX_ITEMS, None, Some(summary))
}

pub fn run_prompt_pilot(path: PathBuf, shim: Option<PathBuf>) -> Result<(), &'static str> {
    let (owner, _) = admit_owner(path, shim)?;
    crate::prompt_pilot::run(&owner)
}

fn admit_owner(
    path: PathBuf,
    shim: Option<PathBuf>,
) -> Result<(LocalOwner, SnapshotSummary), &'static str> {
    if !interactive() {
        return Err("local_browse_requires_tty");
    }
    let identity = file_identity(&path)?;
    let (archive_instance, summary) = inspect_cli_owner(&path, true, |tx| {
        if file_identity(&path)? != identity {
            return Err(OWNER_CHANGED);
        }
        enrolled_scope(tx, &chronological_first_page(tx, MAX_ITEMS)?)?;
        Ok((instance(tx)?, SnapshotSummary::new(tx)?))
    })
    .ok_or(OWNER_UNAVAILABLE)??;
    let owner = LocalOwner {
        path,
        identity,
        instance: archive_instance,
        shim,
    };
    owner.check()?;
    Ok((owner, summary))
}

enum Archive<'a, 'db> {
    Detached(&'a Transaction<'db>, ChronologicalPage),
    Protected(&'a ProtectedArchive),
    Owner(&'a LocalOwner),
}

enum List<'a> {
    All,
    Search(&'a memory_rust_catalog::terminal_chat::ArchiveSearch),
    Provider(memory_rust_catalog::terminal_chat::Provider),
}

impl Archive<'_, '_> {
    fn read<T>(
        &self,
        project: impl FnOnce(&Transaction<'_>) -> Result<T, &'static str>,
    ) -> Result<T, &'static str> {
        match self {
            Self::Detached(tx, _) => project(tx),
            Self::Owner(owner) => owner.read(project),
            Self::Protected(archive) => archive.inspect(|tx| {
                memory_rust_catalog::valid_archive(tx)?;
                project(tx)
            }),
        }
    }

    fn navigator(&self, limit: usize, list: List<'_>) -> Result<ChatNavigator, &'static str> {
        self.read(|tx| {
            let nav_for = |page: &ChronologicalPage| {
                let mut nav = ChatNavigator::new(page)?;
                load_labels(tx, page, &mut nav);
                Ok(nav)
            };
            match list {
                List::All => match self {
                    Self::Detached(_, page) => nav_for(page),
                    Self::Protected(_) => nav_for(&chronological_first_page(tx, limit)?),
                    Self::Owner(_) => {
                        let page = chronological_first_page(tx, limit)?;
                        enrolled_scope(tx, &page)?;
                        nav_for(&page)
                    }
                },
                List::Search(query) => {
                    let page =
                        detached_matching_page(tx, limit, &|id, title, platform, project| {
                            query.matches(id, title, platform, project)
                        })?;
                    Ok(nav_for(&page)?.search_results())
                }
                List::Provider(provider) => {
                    let page = detached_provider_page(tx, limit, provider.platform())?;
                    Ok(nav_for(&page)?.provider(provider))
                }
            }
        })
    }
}

// Reuse the admitted archive's query-only navigator in the raw prompt.
pub(super) fn prompt_archive(
    owner: &LocalOwner,
    command: ArchiveCommand,
) -> Result<ChatNavigator, &'static str> {
    let archive = Archive::Owner(owner);
    match command {
        ArchiveCommand::Chats => archive.navigator(MAX_ITEMS, List::All),
        ArchiveCommand::Search(query) => archive.navigator(MAX_ITEMS, List::Search(&query)),
        ArchiveCommand::Provider(provider) => {
            archive.navigator(MAX_ITEMS, List::Provider(provider))
        }
        _ => Err("invalid_archive_command"),
    }
}

/// The ordinary Textual scope begins with the three web providers and adds
/// locally observed providers in label order. Unknown platform spellings are
/// not silently merged or omitted: keep the existing unfiltered archive and
/// refuse the bounded native scope picker.
pub(super) fn prompt_provider_counts(
    owner: &LocalOwner,
) -> Result<Option<Vec<(Provider, u64)>>, &'static str> {
    owner.read(|tx| {
        enrolled_scope(tx, &chronological_first_page(tx, MAX_ITEMS)?)?;
        let (total, counts): (u64, [u64; 5]) = tx
            .query_row(
                "SELECT COUNT(*),
                    COUNT(CASE WHEN platform='chatgpt' THEN 1 END),
                    COUNT(CASE WHEN platform='claude' THEN 1 END),
                    COUNT(CASE WHEN platform='gemini' THEN 1 END),
                    COUNT(CASE WHEN platform='codex' THEN 1 END),
                    COUNT(CASE WHEN platform='opencode' THEN 1 END)
                 FROM main.conversations",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        [
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                        ],
                    ))
                },
            )
            .map_err(|_| OWNER_UNAVAILABLE)?;
        if counts.iter().sum::<u64>() != total {
            return Ok(None);
        }
        let providers = [
            Provider::ChatGpt,
            Provider::Claude,
            Provider::Gemini,
            Provider::Codex,
            Provider::OpenCode,
        ];
        Ok(Some(
            providers
                .into_iter()
                .zip(counts)
                .enumerate()
                .filter_map(|(i, row)| (i < 3 || row.1 > 0).then_some(row))
                .collect(),
        ))
    })
}

/// Scope is a session preference, not a database setting. Both ordinary
/// browsing and title/project search must respect it before rendering.
pub(super) fn prompt_scoped_archive(
    owner: &LocalOwner,
    command: ArchiveCommand,
    scope: Option<&[Provider]>,
) -> Result<ChatNavigator, &'static str> {
    let Some(scope) = scope else {
        return prompt_archive(owner, command);
    };
    if matches!(&command, ArchiveCommand::Provider(_)) {
        return prompt_archive(owner, command);
    }
    owner.read(|tx| {
        enrolled_scope(tx, &chronological_first_page(tx, MAX_ITEMS)?)?;
        let query = match &command {
            ArchiveCommand::Chats => None,
            ArchiveCommand::Search(query) => Some(query),
            _ => return Err("invalid_archive_command"),
        };
        let page = detached_matching_page(tx, MAX_ITEMS, &|id, title, platform, project| {
            scope.iter().any(|p| p.platform() == platform)
                && query.is_none_or(|q| q.matches(id, title, platform, project))
        })?;
        let mut nav = ChatNavigator::new(&page)?;
        load_labels(tx, &page, &mut nav);
        Ok(if query.is_some() {
            nav.search_results()
        } else {
            nav
        })
    })
}

pub(super) fn prompt_archive_key(
    owner: &LocalOwner,
    navigator: &mut ChatNavigator,
    key: Key,
) -> Result<bool, &'static str> {
    owner.check()?;
    if key == Key::Quit || (key == Key::Back && !navigator.is_reading()) {
        return Ok(true);
    }
    if let Some(Effect::LoadMessages(request)) = navigator.key(key) {
        let revision = navigator.selected_revision();
        if owner
            .read(|tx| load_page(tx, request, revision))
            .and_then(|page| navigator.load_messages(&page))
            .is_err()
        {
            navigator.fail_messages();
        }
    }
    owner.check()?;
    Ok(false)
}

#[derive(Clone, Copy)]
pub(super) struct SnapshotSummary {
    chats: u64,
    populated: u64,
    messages: u64,
}

impl SnapshotSummary {
    pub(super) fn new(tx: &Transaction<'_>) -> Result<Self, &'static str> {
        tx.query_row(
            "SELECT (SELECT COUNT(*) FROM main.conversations),
                    (SELECT COUNT(*) FROM main.conversations c
                        WHERE EXISTS (SELECT 1 FROM main.messages m WHERE m.conversation_id=c.id)),
                    (SELECT COUNT(*) FROM main.messages)",
            [],
            |row| {
                Ok(Self {
                    chats: row.get(0)?,
                    populated: row.get(1)?,
                    messages: row.get(2)?,
                })
            },
        )
        .map_err(|_| ENROLLMENT_REJECTED)
    }

    pub(super) fn prompt_flow(self, width: usize) -> Vec<String> {
        local_flow::prompt_flow(self.chats, self.populated, width)
    }

    pub(super) fn dashboard(self, live_owner: bool) -> Vec<String> {
        vec![
            "Memory | local archive status".into(),
            if live_owner {
                "Mode: private committed-read view (no writes)"
            } else {
                "Mode: enrolled read-only snapshot"
            }
            .into(),
            format!("Chats: {}", self.chats),
            format!("Chats with messages: {}", self.populated),
            format!("Messages: {}", self.messages),
            "No provider checks or sync are performed in this session.".into(),
            "Enter: browse  /flow: workflow  /archive: chats".into(),
        ]
    }
}

#[derive(Clone, Copy)]
enum SnapshotView {
    Dashboard,
    Flow,
    Connection,
}

fn browse(
    archive: Archive<'_, '_>,
    limit: usize,
    width: Option<usize>,
    summary: Option<SnapshotSummary>,
) -> Result<(), &'static str> {
    let mut navigator = archive.navigator(limit, List::All)?;
    let mut help = false;
    let mut snapshot_view = None;
    let mut view_offset = 0usize;
    let mut view_end = 0usize;
    let mut notice = None;
    let owner = match archive {
        Archive::Owner(owner) => Some(owner),
        _ => None,
    };
    // A compatibility screen must never receive Rust's buffered input, or
    // accidentally return queued unknown commands to the main loop.
    let mut input: Box<dyn BufRead> = if owner.is_some() {
        Box::new(BufReader::with_capacity(
            1,
            fs::File::open("/proc/self/fd/0").map_err(|_| "input_unavailable")?,
        ))
    } else {
        Box::new(io::stdin().lock())
    };
    let mut out = io::stdout().lock();
    let repaint = env::var("TERM").is_ok_and(|term| !term.is_empty() && term != "dumb");
    loop {
        let tty = tcgetwinsize(&out).ok();
        let width = width
            .or(tty.map(|size| usize::from(size.ws_col)).filter(|w| *w > 0))
            .unwrap_or_else(fallback_width);
        let height = tty
            .map(|size| usize::from(size.ws_row).saturating_sub(1))
            .filter(|h| *h > 0)
            .unwrap_or(23);
        if repaint {
            // Only these fixed controls are emitted by this session.
            out.write_all(b"\x1b[H\x1b[2J")
                .map_err(|_| "output_unavailable")?;
        }
        let frame = if let Some((view, summary)) = snapshot_view.zip(summary) {
            let summary = if let Some(owner) = owner {
                owner.read(SnapshotSummary::new)?
            } else {
                summary
            };
            let rows = match view {
                SnapshotView::Dashboard => summary.dashboard(owner.is_some()),
                SnapshotView::Connection => [
                    "Memory | offline connection status",
                    "NotebookLM: no provider configured in this snapshot.",
                    "Receiver: not checked in this read-only session.",
                    "Connect, login, capture and sync are unavailable here.",
                    "Enter: browse  /dashboard: local counts",
                ]
                .into_iter()
                .map(str::to_owned)
                .collect(),
                SnapshotView::Flow => {
                    local_flow::snapshot_flow(summary.chats, summary.populated, width)
                }
            };
            let page = height.saturating_sub(1).max(1);
            view_end = rows.len().saturating_sub(page);
            view_offset = view_offset.min(view_end);
            let mut frame = rows
                .into_iter()
                .skip(view_offset)
                .take(page)
                .collect::<Vec<_>>()
                .join("\n");
            frame.push('\n');
            frame
        } else if help {
            let mut frame = render_archive_help(width, height.saturating_sub(1));
            if summary.is_some() {
                frame.push_str("/dashboard: local counts  /flow: offline workflow\n/connect or /status: offline connection status\n");
            }
            if owner.is_some() {
                frame.push_str("/help textual: trusted compatibility help (no provider actions)\n");
            }
            frame
        } else {
            navigator.render(width, height.saturating_sub(1))
        };
        out.write_all(frame.as_bytes())
            .map_err(|_| "output_unavailable")?;
        if let Some(message) = notice.take() {
            out.write_all(message).map_err(|_| "output_unavailable")?;
        }
        out.write_all(b"Type a key, then Enter.\n")
            .map_err(|_| "output_unavailable")?;
        out.flush().map_err(|_| "output_unavailable")?;
        // The private writable shell owns this one input handoff. Disable
        // bracketed paste before a compatibility screen can acquire its TTY.
        let command = if owner.is_some() {
            let _line_mode = OwnerInputMode::enter()?;
            let _paste =
                crate::archive_picker::BracketPaste::enable().map_err(|_| "input_unavailable")?;
            out.flush().map_err(|_| "output_unavailable")?;
            read_owner_input(&mut input, &mut out)
        } else {
            read_input(&mut input)
        };
        let Some(command) = command.map_err(|_| "input_unavailable")? else {
            return Ok(());
        };
        if let Some(owner) = owner {
            owner.check()?;
        }
        let key = match command {
            Input::PortableHelp if owner.is_some() => {
                if !owner.unwrap().display_portable_help()? {
                    notice = Some(&b"Textual help unavailable; /help stays native.\n"[..]);
                }
                continue;
            }
            Input::Key(Key::Quit) | Input::Command(ArchiveCommand::Exit) => return Ok(()),
            Input::Snapshot(view) if summary.is_some() => {
                snapshot_view = Some(view);
                view_offset = 0;
                help = false;
                continue;
            }
            Input::Key(key) if snapshot_view.is_some() => {
                match key {
                    Key::Back | Key::Open => snapshot_view = None,
                    Key::Up | Key::ScrollUp => view_offset = view_offset.saturating_sub(1),
                    Key::Down | Key::ScrollDown => {
                        view_offset = view_offset.saturating_add(1).min(view_end)
                    }
                    Key::PreviousPage => {
                        view_offset = view_offset.saturating_sub(height.saturating_sub(1))
                    }
                    Key::NextPage => {
                        view_offset = view_offset
                            .saturating_add(height.saturating_sub(1))
                            .min(view_end)
                    }
                    Key::Quit => unreachable!(),
                }
                continue;
            }
            Input::Key(Key::Back) if help => {
                help = false;
                continue;
            }
            Input::Key(_) if help => continue,
            Input::Key(key) => key,
            Input::PortableHelp | Input::Command(ArchiveCommand::Help) => {
                snapshot_view = None;
                help = true;
                continue;
            }
            Input::Command(ArchiveCommand::Chats) => {
                snapshot_view = None;
                navigator = archive.navigator(limit, List::All)?;
                help = false;
                continue;
            }
            Input::Command(ArchiveCommand::Search(query)) => {
                snapshot_view = None;
                navigator = archive.navigator(limit, List::Search(&query))?;
                help = false;
                continue;
            }
            Input::Command(ArchiveCommand::Provider(provider)) => {
                snapshot_view = None;
                navigator = archive.navigator(limit, List::Provider(provider))?;
                help = false;
                continue;
            }
            Input::Snapshot(_) | Input::Command(ArchiveCommand::Unknown) => {
                notice = if summary.is_some() {
                    Some(&b"Unavailable command in this read-only session. Try /help.\n"[..])
                } else {
                    Some(&b"Unavailable command. Try /help.\n"[..])
                };
                continue;
            }
        };
        match navigator.key(key) {
            Some(Effect::Quit) => return Ok(()),
            Some(Effect::LoadMessages(request)) => {
                let revision = match archive {
                    Archive::Protected(_) | Archive::Owner(_) => navigator.selected_revision(),
                    Archive::Detached(..) => None,
                };
                if archive
                    .read(|tx| load_page(tx, request, revision))
                    .and_then(|page| navigator.load_messages(&page))
                    .is_err()
                {
                    navigator.fail_messages();
                }
            }
            None => {}
        }
    }
}

fn load_labels(tx: &Transaction<'_>, chats: &ChronologicalPage, nav: &mut ChatNavigator) {
    // Select only local display fields for the already-bounded chronology page.
    // SQLite bounds the fields before materializing them in Rust; a missing or
    // malformed projection falls back to the existing ID view.
    let Ok(mut query) = tx.prepare(
        "SELECT
            CASE WHEN typeof(title)='text' THEN substr(title, 1, 256) ELSE '' END,
            CASE WHEN typeof(platform)='text' THEN substr(platform, 1, 48) ELSE '' END,
            CASE WHEN typeof(account)='text' THEN substr(account, 1, 96) ELSE '' END
         FROM main.conversations WHERE id=?1",
    ) else {
        return;
    };
    for chat in &chats.items {
        if let Ok((title, platform, account)) = query.query_row([&chat.id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        }) {
            nav.set_labels(&chat.id, &title, &platform, &account);
        }
    }
}

fn load_page(
    tx: &Transaction<'_>,
    request: MessageRequest,
    revision: Option<i64>,
) -> Result<Value, &'static str> {
    if let Some(revision) = revision {
        // Do not combine cached metadata/pages and a newer conversation.
        // Refresh from /archive or a provider route to select its new revision.
        let current: i64 = tx
            .query_row(
                "SELECT revision FROM main.conversations WHERE id=?1",
                [&request.chat_id],
                |row| row.get(0),
            )
            .map_err(|_| "chat_missing")?;
        if current != revision {
            return Err("chat_revision_changed");
        }
    }
    let args = [
        OsString::from(request.chat_id),
        OsString::from("--after-sequence"),
        OsString::from(request.after_sequence.to_string()),
        OsString::from("--limit"),
        OsString::from(MAX_ITEMS.to_string()),
        OsString::from("--include-body"),
    ];
    let query = messages::request(&args).ok_or("invalid_message_request")?;
    messages::page(tx, query)
}

enum Input {
    Key(Key),
    Command(ArchiveCommand),
    Snapshot(SnapshotView),
    PortableHelp,
}

/// Bound line-mode input without changing terminal flags.
fn read_input(input: &mut impl BufRead) -> io::Result<Option<Input>> {
    let mut command = [0; 4096];
    let mut used = 0;
    let mut oversized = false;
    loop {
        let chunk = input.fill_buf()?;
        if chunk.is_empty() {
            return Ok(None);
        }
        let newline = chunk.iter().position(|&byte| byte == b'\n');
        let data = &chunk[..newline.unwrap_or(chunk.len())];
        if !oversized {
            if used + data.len() <= command.len() {
                command[used..used + data.len()].copy_from_slice(data);
                used += data.len();
            } else {
                oversized = true;
            }
        }
        let consumed = data.len() + usize::from(newline.is_some());
        input.consume(consumed);
        if newline.is_none() {
            continue;
        }
        if !oversized {
            if let Some(value) = decode_input(&command[..used]) {
                return Ok(Some(value));
            }
        }
        used = 0;
        oversized = false;
    }
}

fn decode_input(bytes: &[u8]) -> Option<Input> {
    let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
    if bytes.is_empty() {
        return Some(Input::Key(Key::Open));
    }
    let view = std::str::from_utf8(bytes).ok().and_then(|text| {
        match text.trim().to_ascii_lowercase().as_str() {
            "/dashboard" => Some(Input::Snapshot(SnapshotView::Dashboard)),
            "/flow" => Some(Input::Snapshot(SnapshotView::Flow)),
            "/connect" | "/status" => Some(Input::Snapshot(SnapshotView::Connection)),
            "/help textual" => Some(Input::PortableHelp),
            _ => None,
        }
    });
    view.or_else(|| Key::decode(bytes).map(Input::Key))
        .or_else(|| ArchiveCommand::decode(bytes).map(Input::Command))
}

struct OwnerInputMode {
    original: Termios,
}

impl OwnerInputMode {
    fn enter() -> Result<Self, &'static str> {
        let original = tcgetattr(io::stdin()).map_err(|_| "input_unavailable")?;
        let mut raw = original.clone();
        raw.make_raw();
        raw.special_codes[SpecialCodeIndex::VMIN] = 1;
        raw.special_codes[SpecialCodeIndex::VTIME] = 0;
        tcsetattr(io::stdin(), OptionalActions::Now, &raw).map_err(|_| "input_unavailable")?;
        Ok(Self { original })
    }
}

impl Drop for OwnerInputMode {
    fn drop(&mut self) {
        let _ = tcsetattr(io::stdin(), OptionalActions::Now, &self.original);
    }
}

fn show_owner_draft(out: &mut impl Write, line: &[u8]) -> io::Result<()> {
    if let Ok(draft) = std::str::from_utf8(line) {
        let width = tcgetwinsize(io::stdout())
            .map(|size| usize::from(size.ws_col))
            .unwrap_or(80);
        let sanitized = draft
            .chars()
            .map(|c| {
                if c.is_control()
                    || matches!(c, '\u{061c}' | '\u{200e}'..='\u{200f}'
                | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
                {
                    '�'
                } else {
                    c
                }
            })
            .collect::<String>();
        let wrap = crate::local_flow::wrap(&sanitized, width.saturating_sub(3).max(1));
        write!(
            out,
            "\r\x1b[K> {}",
            wrap.last().map(String::as_str).unwrap_or("")
        )?;
        out.flush()?;
    }
    Ok(())
}

fn read_owner_input(input: &mut impl BufRead, out: &mut impl Write) -> io::Result<Option<Input>> {
    const BEGIN: &[u8; 6] = b"\x1b[200~";
    const END: &[u8; 6] = b"\x1b[201~";
    const LIMIT: usize = 4096;
    let mut line = Vec::new();
    let mut paste = Vec::new();
    let mut suffix = [0; BEGIN.len()];
    let mut in_paste = false;
    let mut invalid = false;
    loop {
        let chunk = input.fill_buf()?;
        let Some(&byte) = chunk.first() else {
            // EOF never applies an incomplete draft or paste.
            return Ok(None);
        };
        input.consume(1);
        suffix.rotate_left(1);
        suffix[suffix.len() - 1] = byte;
        if in_paste {
            if paste.len() < LIMIT + END.len() {
                paste.push(byte);
            } else {
                invalid = true;
            }
            if &suffix == END {
                in_paste = false;
                if !invalid {
                    paste.truncate(paste.len() - END.len());
                    if let Ok(text) = std::str::from_utf8(&paste) {
                        // Textual's Input inserts only the first splitlines()
                        // line. A pasted command still needs a real Enter.
                        let first = text
                            .split(|c| {
                                matches!(
                                    c,
                                    '\n' | '\r'
                                        | '\x0b'
                                        | '\x0c'
                                        | '\x1c'
                                        | '\x1d'
                                        | '\x1e'
                                        | '\u{85}'
                                        | '\u{2028}'
                                        | '\u{2029}'
                                )
                            })
                            .next()
                            .unwrap_or_default();
                        if first.chars().any(|c| c.is_control() && c != '\t')
                            || line.len() + first.len() > LIMIT
                        {
                            invalid = true;
                        } else {
                            line.extend_from_slice(first.as_bytes());
                        }
                    } else {
                        invalid = true;
                    }
                    show_owner_draft(out, &line)?;
                }
                paste.clear();
                suffix.fill(0);
            }
            continue;
        }
        if byte == 3 || byte == 4 && line.is_empty() {
            return Ok(None);
        }
        if byte == 4 {
            // The simplified native editor has no right-of-cursor text.
            continue;
        }
        if matches!(byte, 8 | 127) {
            if !invalid && line.pop().is_some() {
                while line.last().is_some_and(|b| b & 0xc0 == 0x80) {
                    line.pop();
                }
                if std::str::from_utf8(&line).is_err() {
                    line.pop();
                }
                show_owner_draft(out, &line)?;
            }
            suffix.fill(0);
            continue;
        }
        if byte == b'\r' || byte == b'\n' {
            if !invalid && line.len() <= LIMIT {
                if let Some(value) = decode_input(&line) {
                    return Ok(Some(value));
                }
            }
            line.clear();
            invalid = false;
            suffix.fill(0);
            show_owner_draft(out, &line)?;
        } else {
            if line.len() < LIMIT + BEGIN.len() {
                line.push(byte);
            } else {
                invalid = true;
            }
            if &suffix == BEGIN {
                in_paste = true;
                if !invalid {
                    line.truncate(line.len() - BEGIN.len());
                }
                suffix.fill(0);
            } else if !invalid && !line.contains(&27) {
                show_owner_draft(out, &line)?;
            }
        }
    }
}

#[cfg(test)]
mod owner_input_tests {
    use super::*;

    #[test]
    fn pasted_help_and_exit_are_inert_until_an_actual_newline() {
        let paste = b"\x1b[200~/help textual\n/quit\x1b[201~";
        assert!(
            read_owner_input(&mut &paste[..], &mut io::sink())
                .unwrap()
                .is_none()
        );
        let entered = [&paste[..], b"\n"].concat();
        assert!(matches!(
            read_owner_input(&mut entered.as_slice(), &mut io::sink()).unwrap(),
            Some(Input::PortableHelp)
        ));
        let mut queued = b"\x1b[200~/dashboard\n/quit\x1b[201~\n/flow\n".as_slice();
        assert!(matches!(
            read_owner_input(&mut queued, &mut io::sink()).unwrap(),
            Some(Input::Snapshot(SnapshotView::Dashboard))
        ));
        assert!(matches!(
            read_owner_input(&mut queued, &mut io::sink()).unwrap(),
            Some(Input::Snapshot(SnapshotView::Flow))
        ));
    }

    #[test]
    fn incomplete_oversized_and_control_pastes_cannot_apply() {
        assert!(
            read_owner_input(&mut &b"\x1b[200~/quit\n"[..], &mut io::sink())
                .unwrap()
                .is_none()
        );
        let large = [
            b"\x1b[200~/quit\n".as_slice(),
            &vec![b'x'; 5000],
            b"\x1b[201~\n/flow\n",
        ]
        .concat();
        assert!(matches!(
            read_owner_input(&mut large.as_slice(), &mut io::sink()).unwrap(),
            Some(Input::Snapshot(SnapshotView::Flow))
        ));
        let unsafe_draft = b"\x1b[200~/quit\x03\x1b[201~\n/flow\n";
        assert!(matches!(
            read_owner_input(&mut unsafe_draft.as_slice(), &mut io::sink()).unwrap(),
            Some(Input::Snapshot(SnapshotView::Flow))
        ));
    }
}
