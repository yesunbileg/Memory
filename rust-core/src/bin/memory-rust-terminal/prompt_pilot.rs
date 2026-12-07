//! Explicit private writable-prompt pilot. Python only owns the finite store effect.

use crate::{
    archive_picker::{BracketPaste, Key, paste_first_line, read_key},
    chat_session::{
        LocalOwner, SnapshotSummary, prompt_archive_key, prompt_provider_counts,
        prompt_scoped_archive,
    },
    inline_reader::{Terminal, size},
    installed_mem::trusted_shim,
    local_flow::wrap,
};
use memory_rust_catalog::terminal_chat::{
    ArchiveCommand, ChatNavigator, Key as ArchiveKey, Provider,
};
use serde::Deserialize;
use std::{
    io::{self, Read, Write},
    process::{Command, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};
use unicode_width::UnicodeWidthChar;

const MAX_DRAFT: usize = 512;
const IO: &str = "native_prompt_pilot_io";
const HANDOFF_UNCERTAIN: &str = "Auto sync change unconfirmed. Check /auto; not retried.";
const AUTO_USAGE: &str = "/auto, /auto on, /auto off";
const AUTO_ON_HELD: &str = "Auto sync on unavailable in this pilot.";

#[derive(Debug, PartialEq, Eq)]
enum AutoMode {
    Status,
    On,
    Off,
    Invalid,
}

// Match Textual's cmd_auto argument validation without promoting sync.
fn auto_mode(args: &str) -> AutoMode {
    let args = args.trim();
    if args.is_empty() {
        AutoMode::Status
    } else if args.eq_ignore_ascii_case("on") {
        AutoMode::On
    } else if args.eq_ignore_ascii_case("off") {
        AutoMode::Off
    } else {
        AutoMode::Invalid
    }
}

fn readable(c: char) -> char {
    if c.is_control()
        || matches!(c, '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    {
        '�'
    } else {
        c
    }
}

#[derive(Default)]
struct Editor {
    draft: Vec<char>,
    cursor: usize,
    history: Vec<String>,
    history_index: Option<usize>,
    saved_draft: Vec<char>,
    invalid: bool,
}

impl Editor {
    fn insert(&mut self, value: impl IntoIterator<Item = char>) {
        for c in value {
            if self.draft.len() >= MAX_DRAFT {
                self.invalid = true;
                break;
            }
            if !c.is_control() || c == '\t' {
                self.draft.insert(self.cursor, c);
                self.cursor += 1;
            }
        }
    }

    // Return true only when a clean, empty prompt can safely exit.
    fn cancel(&mut self) -> bool {
        if self.draft.is_empty() && !self.invalid {
            return true;
        }
        self.draft.clear();
        self.cursor = 0;
        self.invalid = false;
        self.history_index = None;
        self.saved_draft.clear();
        false
    }

    fn eof(&mut self) -> bool {
        if self.draft.is_empty() && !self.invalid {
            return true;
        }
        if self.cursor < self.draft.len() {
            self.draft.remove(self.cursor);
        }
        false
    }

    fn delete_word(&mut self) {
        let mut start = self.cursor;
        while start > 0 && self.draft[start - 1].is_whitespace() {
            start -= 1;
        }
        while start > 0 && !self.draft[start - 1].is_whitespace() {
            start -= 1;
        }
        self.draft.drain(start..self.cursor);
        self.cursor = start;
    }

    fn submit(&mut self) -> String {
        let draft: String = self.draft.drain(..).collect();
        self.cursor = 0;
        self.history_index = None;
        self.saved_draft.clear();
        if std::mem::take(&mut self.invalid) {
            return String::new();
        }
        let value = draft.trim().to_owned();
        if !value.is_empty() {
            if self.history.len() == 64 {
                self.history.remove(0);
            }
            self.history.push(value.clone());
        }
        value
    }

    fn history(&mut self, older: bool) {
        if self.history.is_empty() {
            return;
        }
        if older {
            if self.history_index.is_none() {
                self.saved_draft = self.draft.clone();
            }
            let n = self
                .history_index
                .unwrap_or(self.history.len())
                .saturating_sub(1);
            self.history_index = Some(n);
            self.draft = self.history[n].chars().collect();
        } else if let Some(n) = self.history_index {
            if let Some(entry) = self.history.get(n + 1) {
                self.history_index = Some(n + 1);
                self.draft = entry.chars().collect();
            } else {
                self.history_index = None;
                self.draft = std::mem::take(&mut self.saved_draft);
            }
        }
        self.cursor = self.draft.len();
    }

    fn paint(&self, out: &mut impl Write, width: usize, row: usize) -> io::Result<()> {
        let room = width.saturating_sub(3).max(1);
        let mut start = self.cursor;
        let mut cols = 0;
        for c in self.draft[..self.cursor].iter().rev() {
            let cells = readable(*c).width().unwrap_or(0);
            if cols + cells >= room {
                break;
            }
            cols += cells;
            start -= 1;
        }
        let mut shown = String::new();
        let mut visible_width = 0;
        for &c in &self.draft[start..] {
            let c = readable(c);
            let cells = c.width().unwrap_or(0);
            if visible_width + cells >= room {
                break;
            }
            visible_width += cells;
            shown.push(c);
        }
        write!(
            out,
            "\x1b[{row};1H> {shown}\x1b[{row};{}H\x1b[?25h",
            cols + 3
        )
    }
}

// This draft never changes persistent settings. The admitted owner excludes
// auto-on, and the existing one-way auto_off worker cannot restore an absent
// preference. Keep the existing explicit /auto off command separate.
struct AutoDraft {
    editor: Editor,
    review: Option<bool>,
    error: bool,
}

impl AutoDraft {
    fn new() -> Self {
        let mut editor = Editor::default();
        editor.insert("off".chars());
        Self {
            editor,
            review: None,
            error: false,
        }
    }

    fn edit_key(&mut self, key: Key) {
        let editor = &mut self.editor;
        match key {
            Key::Text(ch) => editor.insert([ch]),
            Key::Left => editor.cursor = editor.cursor.saturating_sub(1),
            Key::Right => editor.cursor = (editor.cursor + 1).min(editor.draft.len()),
            Key::Start => editor.cursor = 0,
            Key::End => editor.cursor = editor.draft.len(),
            Key::Delete if editor.cursor < editor.draft.len() => {
                editor.draft.remove(editor.cursor);
            }
            Key::Backspace if editor.cursor > 0 => {
                editor.cursor -= 1;
                editor.draft.remove(editor.cursor);
            }
            Key::DeleteWord => editor.delete_word(),
            Key::ClearLeft => {
                editor.draft.clear();
                editor.cursor = 0;
                editor.invalid = false;
            }
            Key::Apply => {
                let value: String = editor.draft.iter().collect();
                self.review = if editor.invalid {
                    None
                } else {
                    match auto_mode(&value) {
                        AutoMode::On => Some(true),
                        AutoMode::Off => Some(false),
                        _ => None,
                    }
                };
                self.error = self.review.is_none();
            }
            _ => {}
        }
    }

    fn paint(&self, out: &mut impl Write, width: usize, height: usize) -> io::Result<()> {
        write!(out, "\x1b[H\x1b[2J\x1b[?25lMemory | auto settings\r\n")?;
        write!(out, "Current: off (local)\r\n")?;
        if let Some(enabled) = self.review {
            let (value, notice) = if enabled {
                ("on", "On is held by owner admission.")
            } else {
                ("off", "Off already effective; no write.")
            };
            write!(out, "Draft: {value}\r\n")?;
            for line in wrap(notice, width) {
                write!(out, "{line}\r\n")?;
            }
            write!(
                out,
                "\x1b[{};1HBackspace: edit\x1b[{height};1HEnter: confirm Esc",
                height - 1
            )?;
        } else {
            if self.error {
                write!(out, "Use on or off.\r\n")?;
            } else {
                write!(out, "Edit on or off.\r\n")?;
            }
            write!(out, "\x1b[{};1HEnter: review Esc", height - 1)?;
            self.editor.paint(out, width, height)?;
        }
        out.flush()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ack {
    version: u8,
    request: u64,
    applied: bool,
}

fn turn_auto_off(owner: &LocalOwner, request: u64) -> Result<(), &'static str> {
    owner.check()?;
    let shim = owner
        .shim
        .as_deref()
        .filter(|path| trusted_shim(path))
        .ok_or(HANDOFF_UNCERTAIN)?;
    let path = owner.path.to_str().ok_or(HANDOFF_UNCERTAIN)?;
    let payload = serde_json::to_vec(&serde_json::json!({
        "version": 1, "action": "auto_off", "request": request, "path": path,
        "dev": owner.identity.0, "ino": owner.identity.1, "instance": owner.instance,
    }))
    .map_err(|_| HANDOFF_UNCERTAIN)?;
    if payload.len() > 4096 {
        return Err(HANDOFF_UNCERTAIN);
    }
    let mut child = Command::new(shim)
        .arg("--native-prompt-effect")
        .env_clear()
        .env("LC_ALL", "C.UTF-8")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| HANDOFF_UNCERTAIN)?;
    let applied = (|| {
        child
            .stdin
            .take()
            .ok_or(HANDOFF_UNCERTAIN)?
            .write_all(&payload)
            .map_err(|_| HANDOFF_UNCERTAIN)?;
        let deadline = Instant::now() + Duration::from_secs(4);
        let status = loop {
            if let Some(status) = child.try_wait().map_err(|_| HANDOFF_UNCERTAIN)? {
                break status;
            }
            if Instant::now() >= deadline {
                return Err(HANDOFF_UNCERTAIN);
            }
            sleep(Duration::from_millis(15));
        };
        if !status.success() {
            return Err(HANDOFF_UNCERTAIN);
        }
        let mut response = Vec::new();
        child
            .stdout
            .take()
            .ok_or(HANDOFF_UNCERTAIN)?
            .take(256)
            .read_to_end(&mut response)
            .map_err(|_| HANDOFF_UNCERTAIN)?;
        let ack: Ack = serde_json::from_slice(&response).map_err(|_| HANDOFF_UNCERTAIN)?;
        if ack.version != 1 || ack.request != request || !ack.applied {
            return Err(HANDOFF_UNCERTAIN);
        }
        owner.check()
    })();
    if applied.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    applied
}

// The admitted local owner already rejects configured provider bindings.
// Read only the two local configuration facts; never read credential values,
// inspect browser profiles or imply that receiver reachability was checked.
fn connection_rows(owner: &LocalOwner) -> Result<Vec<String>, &'static str> {
    owner.read(|tx| {
        let (notebook, auto): (bool, bool) = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.settings WHERE key='notebook_id' AND value NOT IN ('null','false','\"\"','{}')),
                    EXISTS(SELECT 1 FROM main.settings WHERE key='tui_auto_sync' AND value='true')",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).map_err(|_| IO)?;
        if notebook || auto {
            return Err(IO);
        }
        Ok([
            "Memory | Холболт (read-only)",
            "NotebookLM тохируулаагүй · /setup",
            "Auto sync унтраалттай",
            "Receiver: not checked in this local session.",
            "Setup, login, provider checks and sync are unavailable here.",
        ].into_iter().map(str::to_owned).collect())
    })
}

// The native prompt owns a non-persistent provider scope. The draft is
// isolated until Enter; Escape and rejected empty selections keep the old scope.
struct ProviderScope {
    rows: Vec<(Provider, u64)>,
    marks: Vec<bool>,
    active: usize,
    top: usize,
}

impl ProviderScope {
    fn new(rows: Vec<(Provider, u64)>, scope: Option<&[Provider]>) -> Self {
        let marks = rows
            .iter()
            .map(|(provider, _)| scope.is_none_or(|s| s.contains(provider)))
            .collect();
        Self {
            rows,
            marks,
            active: 0,
            top: 0,
        }
    }

    fn change(&mut self, key: Key) {
        let last = self.rows.len() - 1;
        match key {
            Key::Up => {
                self.active = if self.active == 0 {
                    last
                } else {
                    self.active - 1
                }
            }
            Key::Down => self.active = (self.active + 1) % self.rows.len(),
            Key::PageUp => self.active = self.active.saturating_sub(8),
            Key::PageDown => self.active = (self.active + 8).min(last),
            Key::Tab => {
                self.marks[self.active] = !self.marks[self.active];
                self.active = (self.active + 1).min(last);
            }
            _ => {}
        }
    }

    fn picked(&self) -> Vec<Provider> {
        self.rows
            .iter()
            .zip(&self.marks)
            .filter_map(|((provider, _), marked)| marked.then_some(*provider))
            .collect()
    }

    fn paint(&mut self, out: &mut impl Write, height: usize) -> io::Result<()> {
        let page = height.saturating_sub(4).max(1);
        self.top = self.top.min(self.rows.len().saturating_sub(page));
        if self.active < self.top {
            self.top = self.active;
        } else if self.active >= self.top + page {
            self.top = self.active + 1 - page;
        }
        write!(out, "\x1b[H\x1b[2J\x1b[?25lProvider шүүлтүүр\r\n")?;
        for (i, (provider, count)) in self.rows.iter().enumerate().skip(self.top).take(page) {
            let cursor = if i == self.active { ">" } else { " " };
            let mark = if self.marks[i] { "[x]" } else { "[ ]" };
            write!(
                out,
                "{cursor} {mark} {} · {count} чат\r\n",
                provider.label()
            )?;
        }
        write!(
            out,
            "\x1b[{};1HTab: mark  Enter: apply\x1b[{height};1H↑/↓ move · Esc: cancel",
            height - 1
        )?;
        out.flush()
    }
}

pub(super) fn run(owner: &LocalOwner) -> Result<(), &'static str> {
    let _terminal = Terminal::enter()?;
    let _paste = BracketPaste::enable().map_err(|_| IO)?;
    let mut input = io::stdin().lock();
    let mut out = io::stdout().lock();
    let mut editor = Editor::default();
    let mut banner =
        String::from("Rust owns this limited prompt. No configured provider or automatic sync.");
    let mut dashboard: Vec<String> = Vec::new();
    let mut archive: Option<ChatNavigator> = None;
    let mut connection: Option<usize> = None;
    let mut auto_draft: Option<AutoDraft> = None;
    let mut provider_picker: Option<ProviderScope> = None;
    let mut provider_scope: Option<Vec<Provider>> = None;
    // Offset and selected safe action: false=connection, true=archive.
    let mut flow: Option<(usize, bool)> = None;
    let mut counter = 0;
    let mut previous_size = None;
    loop {
        let dimensions @ (width, height) = size()?;
        if dimensions.0 < 24 {
            return Err(IO);
        }
        if previous_size != Some(dimensions) {
            if let Some(picker) = provider_picker.as_mut() {
                owner.check()?;
                picker.paint(&mut out, height).map_err(|_| IO)?;
                previous_size = Some(dimensions);
            } else if let Some(draft) = auto_draft.as_ref() {
                owner.check()?;
                draft.paint(&mut out, width, height).map_err(|_| IO)?;
                previous_size = Some(dimensions);
            } else if let Some((offset, archive_selected)) = flow.as_mut() {
                let rows = owner.read(SnapshotSummary::new)?.prompt_flow(width);
                let lines: Vec<_> = rows.iter().flat_map(|row| wrap(row, width)).collect();
                let page = height.saturating_sub(4).max(1);
                *offset = (*offset).min(lines.len().saturating_sub(page));
                out.write_all(b"\x1b[H\x1b[2J\x1b[?25l").map_err(|_| IO)?;
                let title = if width >= 27 {
                    "Memory | local archive flow"
                } else {
                    "Memory | local flow"
                };
                write!(out, "{title}\r\n").map_err(|_| IO)?;
                for line in lines.iter().skip(*offset).take(page) {
                    write!(out, "{line}\r\n").map_err(|_| IO)?;
                }
                let actions = if *archive_selected {
                    "Tab: Connect [Archive]"
                } else {
                    "Tab: [Connect] Archive"
                };
                write!(
                    out,
                    "\x1b[{};1H{actions}\x1b[{height};1HEnter · ↑↓ · Esc/q",
                    height - 1
                )
                .map_err(|_| IO)?;
                out.flush().map_err(|_| IO)?;
                previous_size = Some(dimensions);
            } else if let Some(offset) = connection.as_mut() {
                let rows = connection_rows(owner)?;
                let lines: Vec<_> = rows.iter().flat_map(|row| wrap(row, width)).collect();
                let page = height.saturating_sub(2).max(1);
                *offset = (*offset).min(lines.len().saturating_sub(page));
                out.write_all(b"\x1b[H\x1b[2J\x1b[?25l").map_err(|_| IO)?;
                for line in lines.iter().skip(*offset).take(page) {
                    write!(out, "{line}\r\n").map_err(|_| IO)?;
                }
                let hint = if width >= 40 {
                    "Up/Down: scroll  Esc/q: return"
                } else {
                    "Esc/q: return"
                };
                write!(out, "\x1b[{height};1H{hint}").map_err(|_| IO)?;
                out.flush().map_err(|_| IO)?;
                previous_size = Some(dimensions);
            } else if let Some(nav) = archive.as_ref() {
                owner.check()?;
                out.write_all(b"\x1b[H\x1b[2J\x1b[?25l").map_err(|_| IO)?;
                if width >= 32 && height >= 11 {
                    let frame = nav.render(width, height - 1);
                    out.write_all(frame.replace('\n', "\r\n").as_bytes())
                        .map_err(|_| IO)?;
                    write!(out, "\x1b[{height};1HEsc: back  q: return to prompt")
                        .map_err(|_| IO)?;
                } else {
                    out.write_all(b"Resize or Esc to return.").map_err(|_| IO)?;
                }
                out.flush().map_err(|_| IO)?;
                previous_size = Some(dimensions);
            } else {
                write!(
                    out,
                    "\x1b[H\x1b[2J\x1b[1mMemory | native prompt pilot\x1b[0m\r\n"
                )
                .map_err(|_| IO)?;
                for line in dashboard
                    .iter()
                    .chain(std::iter::once(&banner))
                    .flat_map(|text| wrap(text, width))
                    .take(height.saturating_sub(4))
                {
                    write!(out, "{line}\r\n").map_err(|_| IO)?;
                }
                let hint = if width >= 55 {
                    "/flow · /archive · /provider · /connect · /auto · /exit"
                } else if width >= 47 {
                    "/archive · /provider · /connect · /auto · /exit"
                } else if width >= 36 {
                    "/flow · /archive · /provider · /exit"
                } else {
                    "/provider · /archive"
                };
                write!(out, "\x1b[{};1H{hint}", height - 1).map_err(|_| IO)?;
                editor.paint(&mut out, width, height).map_err(|_| IO)?;
                out.flush().map_err(|_| IO)?;
                previous_size = Some(dimensions);
            }
        }
        let event = read_key(&mut input).map_err(|_| IO)?;
        if event == Key::Skip {
            continue;
        }
        previous_size = None;
        if let Some(picker) = provider_picker.as_mut() {
            owner.check()?;
            match event {
                Key::Cancel | Key::Eof => {
                    provider_picker = None;
                    banner = "Provider selection cancelled.".into();
                }
                Key::Paste => {
                    let _ = paste_first_line(&mut input).map_err(|_| IO)?;
                }
                Key::Apply => {
                    let picked = picker.picked();
                    if picked.is_empty() {
                        banner = "Дор хаяж нэг provider сонгоно уу".into();
                    } else if prompt_provider_counts(owner)?.as_ref() != Some(&picker.rows) {
                        banner = "Archive changed; provider selection not applied.".into();
                    } else {
                        banner = format!("{} provider сонголоо", picked.len());
                        provider_scope = if picked.len() == picker.rows.len() {
                            None
                        } else {
                            Some(picked)
                        };
                    }
                    provider_picker = None;
                }
                _ => picker.change(event),
            }
            continue;
        }
        if let Some(draft) = auto_draft.as_mut() {
            owner.check()?;
            match event {
                Key::Cancel | Key::Eof => {
                    auto_draft = None;
                    banner = "Auto settings cancelled; no setting written.".into();
                }
                Key::Paste => {
                    let _ = paste_first_line(&mut input).map_err(|_| IO)?;
                }
                Key::Apply if draft.review.is_some() => {
                    banner = if draft.review == Some(true) {
                        AUTO_ON_HELD.into()
                    } else {
                        "Auto sync already off; no setting written. /auto off persists explicitly."
                            .into()
                    };
                    auto_draft = None;
                }
                Key::Backspace if draft.review.is_some() => draft.review = None,
                _ if draft.review.is_none() => draft.edit_key(event),
                _ => {}
            }
            continue;
        }
        if let Some((offset, archive_selected)) = flow.as_mut() {
            owner.check()?;
            match event {
                Key::Cancel | Key::Eof | Key::Text('q') | Key::Left => flow = None,
                Key::Up | Key::Text('k') => *offset = offset.saturating_sub(1),
                Key::Down | Key::Text('j') => *offset = offset.saturating_add(1),
                Key::PageUp => *offset = offset.saturating_sub(height.saturating_sub(4)),
                Key::PageDown => *offset = offset.saturating_add(height.saturating_sub(4)),
                Key::Tab | Key::BackTab => *archive_selected = !*archive_selected,
                Key::Apply => {
                    if *archive_selected {
                        archive = Some(prompt_scoped_archive(
                            owner,
                            ArchiveCommand::Chats,
                            provider_scope.as_deref(),
                        )?);
                    } else {
                        connection = Some(0);
                    }
                    flow = None;
                }
                Key::Paste => {
                    let _ = paste_first_line(&mut input).map_err(|_| IO)?;
                }
                _ => {}
            }
            continue;
        }
        if let Some(offset) = connection.as_mut() {
            owner.check()?;
            match event {
                Key::Cancel | Key::Eof | Key::Text('q') | Key::Left => connection = None,
                Key::Up | Key::Text('k') => *offset = offset.saturating_sub(1),
                Key::Down | Key::Text('j') => *offset = offset.saturating_add(1),
                Key::PageUp => *offset = offset.saturating_sub(height.saturating_sub(2)),
                Key::PageDown => *offset = offset.saturating_add(height.saturating_sub(2)),
                Key::Paste => {
                    let _ = paste_first_line(&mut input).map_err(|_| IO)?;
                }
                _ => {}
            }
            continue;
        }
        if let Some(nav) = archive.as_mut() {
            if event == Key::Paste {
                let _ = paste_first_line(&mut input).map_err(|_| IO)?;
                continue;
            }
            if let Some(key) = archive_key(event) {
                if prompt_archive_key(owner, nav, key)? {
                    archive = None;
                }
            }
            continue;
        }
        match event {
            Key::Text(ch) => editor.insert([ch]),
            Key::Left => editor.cursor = editor.cursor.saturating_sub(1),
            Key::Right => editor.cursor = (editor.cursor + 1).min(editor.draft.len()),
            Key::Start => editor.cursor = 0,
            Key::End => editor.cursor = editor.draft.len(),
            Key::Delete if editor.cursor < editor.draft.len() => {
                editor.draft.remove(editor.cursor);
            }
            Key::Eof => {
                if editor.eof() {
                    return Ok(());
                }
            }
            Key::DeleteWord => editor.delete_word(),
            Key::Backspace if editor.cursor > 0 => {
                editor.cursor -= 1;
                editor.draft.remove(editor.cursor);
            }
            Key::ClearLeft => {
                editor.draft.drain(..editor.cursor);
                editor.cursor = 0;
            }
            Key::Up => editor.history(true),
            Key::Down => editor.history(false),
            Key::Cancel => {
                if editor.cancel() {
                    return Ok(());
                }
            }
            Key::Paste => match paste_first_line(&mut input).map_err(|_| IO)? {
                Some(line) => editor.insert(line.chars()),
                None => editor.invalid = true,
            },
            Key::Apply => {
                if editor.invalid {
                    editor.submit();
                    banner = "Draft too large or invalid; command was not run.".into();
                    continue;
                }
                let cmd = editor.submit();
                if cmd.is_empty() {
                    continue;
                }
                owner.check()?;
                if let Some(
                    command @ (ArchiveCommand::Chats
                    | ArchiveCommand::Search(_)
                    | ArchiveCommand::Provider(_)),
                ) = ArchiveCommand::decode(cmd.as_bytes())
                {
                    // Explicit provider routes re-add that provider just as Textual
                    // open_provider does; ordinary archive/search remains scoped.
                    if let (ArchiveCommand::Provider(provider), Some(scope)) =
                        (&command, provider_scope.as_mut())
                    {
                        if !scope.contains(provider) {
                            scope.push(*provider);
                        }
                    }
                    archive = Some(prompt_scoped_archive(
                        owner,
                        command,
                        provider_scope.as_deref(),
                    )?);
                    continue;
                }
                let (name, args) = split_prompt(&cmd);
                match (name, args) {
                    (name, "")
                        if name.eq_ignore_ascii_case("/provider")
                            || name.eq_ignore_ascii_case("/providers") =>
                    {
                        dashboard.clear();
                        match prompt_provider_counts(owner)? {
                            Some(rows) => {
                                provider_picker =
                                    Some(ProviderScope::new(rows, provider_scope.as_deref()));
                            }
                            None => {
                                banner =
                                    "Provider scope unavailable for unknown archive platforms."
                                        .into();
                            }
                        }
                    }
                    (name, _)
                        if name.eq_ignore_ascii_case("/provider")
                            || name.eq_ignore_ascii_case("/providers") =>
                    {
                        banner = "Use /provider for local archive scope.".into();
                    }
                    (name, "") if name.eq_ignore_ascii_case("/flow") => {
                        flow = Some((0, false));
                    }
                    (name, _) if name.eq_ignore_ascii_case("/flow") => {
                        banner = "Use /flow for read-only archive workflow.".into();
                    }
                    (name, "")
                        if name.eq_ignore_ascii_case("/connect")
                            || name.eq_ignore_ascii_case("/status") =>
                    {
                        connection = Some(0);
                    }
                    (name, _)
                        if name.eq_ignore_ascii_case("/connect")
                            || name.eq_ignore_ascii_case("/status") =>
                    {
                        banner = "Use /connect or /status for read-only settings.".into();
                    }
                    ("/exit" | "/quit", "") => return Ok(()),
                    ("/dashboard", _) => {
                        dashboard = owner.read(SnapshotSummary::new)?.dashboard(true);
                        dashboard[0] = "Архивын төлөв".into();
                        dashboard[1] =
                            "Mode: private writable pilot; limited explicit effects".into();
                        dashboard.truncate(5);
                        banner.clear();
                    }
                    ("/auto", arg) if arg.eq_ignore_ascii_case("edit") => {
                        auto_draft = Some(AutoDraft::new());
                        dashboard.clear();
                        banner.clear();
                    }
                    ("/auto", arg) => match auto_mode(arg) {
                        AutoMode::Status => {
                            let enabled = owner.read(|tx| {
                                Ok(tx.query_row("SELECT EXISTS(SELECT 1 FROM main.settings WHERE key='tui_auto_sync' AND value='true')", [], |row| row.get::<_, bool>(0)).map_err(|_| IO)?)
                            })?;
                            banner = format!(
                                "Auto sync {} · /auto off · /auto edit",
                                if enabled {
                                    "асаалттай"
                                } else {
                                    "унтраалттай"
                                }
                            );
                        }
                        AutoMode::Off => {
                            counter += 1;
                            banner = turn_auto_off(owner, counter)
                                .map(|_| "Auto sync тохиргоо унтраалттай · NotebookLM-ээ /setup-аар холбоно уу".to_owned())
                                .unwrap_or_else(|error| error.to_owned());
                        }
                        AutoMode::On => banner = AUTO_ON_HELD.into(),
                        AutoMode::Invalid => banner = AUTO_USAGE.into(),
                    },
                    _ if name.starts_with('/') => {
                        banner = format!(
                            "Тодорхойгүй команд: {}",
                            name.chars().map(readable).collect::<String>()
                        );
                    }
                    _ => banner = "Provider questions are unavailable in this prototype.".into(),
                }
            }
            _ => {}
        }
    }
}

fn archive_key(key: Key) -> Option<ArchiveKey> {
    Some(match key {
        Key::Up | Key::Text('k') => ArchiveKey::Up,
        Key::Down | Key::Text('j') => ArchiveKey::Down,
        Key::Apply => ArchiveKey::Open,
        Key::Cancel | Key::Left | Key::Text('h') => ArchiveKey::Back,
        Key::PageUp | Key::Text('[') => ArchiveKey::PreviousPage,
        Key::PageDown | Key::Text(']') => ArchiveKey::NextPage,
        Key::WheelUp | Key::Text('u') => ArchiveKey::ScrollUp,
        Key::WheelDown | Key::Text('d') => ArchiveKey::ScrollDown,
        Key::Eof | Key::Text('q') => ArchiveKey::Quit,
        _ => return None,
    })
}

fn split_prompt(text: &str) -> (&str, &str) {
    text.split_once(' ')
        .map_or((text, ""), |(name, args)| (name, args.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_scope_draft_keeps_selection_until_apply() {
        let rows = vec![(Provider::ChatGpt, 2), (Provider::Claude, 1)];
        let mut picker = ProviderScope::new(rows.clone(), None);
        assert_eq!(picker.picked(), vec![Provider::ChatGpt, Provider::Claude]);
        picker.change(Key::Tab);
        assert_eq!(picker.picked(), vec![Provider::Claude]);
        picker.change(Key::Tab);
        assert!(picker.picked().is_empty());
        let mut picker = ProviderScope::new(rows, Some(&[Provider::Claude]));
        assert_eq!(picker.picked(), vec![Provider::Claude]);
        picker.change(Key::Up);
        assert_eq!(picker.active, 1);
    }

    #[test]
    fn auto_arguments_match_textual_validation_without_enabling_sync() {
        assert_eq!(auto_mode(""), AutoMode::Status);
        assert_eq!(auto_mode("  "), AutoMode::Status);
        assert_eq!(auto_mode(" ON "), AutoMode::On);
        assert_eq!(auto_mode("oFf"), AutoMode::Off);
        for invalid in ["yes", "off now", "on off", "off; /sync", "0", "оff"] {
            assert_eq!(auto_mode(invalid), AutoMode::Invalid);
        }
    }

    #[test]
    fn auto_draft_validates_before_review_and_never_submits_prompt_history() {
        let mut draft = AutoDraft::new();
        draft.edit_key(Key::Apply);
        assert_eq!(draft.review, Some(false));
        draft.review = None;
        draft.edit_key(Key::ClearLeft);
        draft.edit_key(Key::Text('x'));
        draft.edit_key(Key::Apply);
        assert!(draft.error);
        assert_eq!(draft.review, None);
        assert_eq!(draft.editor.draft, vec!['x']);
        draft.edit_key(Key::ClearLeft);
        draft.edit_key(Key::Text('O'));
        draft.edit_key(Key::Text('N'));
        draft.edit_key(Key::Apply);
        assert_eq!(draft.review, Some(true));
        assert!(draft.editor.history.is_empty());
    }

    #[test]
    fn cancelled_history_draft_cannot_be_resurrected() {
        let mut editor = Editor::default();
        editor.insert("/auto off".chars());
        assert_eq!(editor.submit(), "/auto off");
        editor.insert("/auto off".chars());
        editor.history(true);
        assert!(!editor.cancel());
        editor.history(false);
        assert_eq!(editor.submit(), "");
        assert!(editor.cancel());
    }

    #[test]
    fn invalid_empty_draft_requires_explicit_cancel_before_exit() {
        let mut editor = Editor {
            invalid: true,
            ..Editor::default()
        };
        assert!(!editor.eof());
        assert!(!editor.cancel());
        assert!(!editor.invalid);
        assert!(editor.eof());
    }

    #[test]
    fn word_delete_and_eof_preserve_remaining_unicode_text() {
        let mut editor = Editor::default();
        editor.insert("Монгол  үг  tail".chars());
        editor.cursor = "Монгол  үг  ".chars().count();
        editor.delete_word();
        assert_eq!(editor.draft.iter().collect::<String>(), "Монгол  tail");
        assert!(!editor.eof());
        assert_eq!(editor.submit(), "Монгол  ail");
        assert!(editor.eof());
    }

    #[test]
    fn cursor_history_and_exact_command_arguments_remain_owned() {
        let mut editor = Editor::default();
        editor.insert("/dashboarЖ".chars());
        editor.cursor -= 1;
        editor.draft.remove(editor.cursor);
        editor.insert(['d']);
        assert_eq!(editor.submit(), "/dashboard");
        editor.insert("Монгол".chars());
        editor.history(true);
        assert_eq!(editor.draft.iter().collect::<String>(), "/dashboard");
        editor.history(false);
        assert_eq!(editor.draft.iter().collect::<String>(), "Монгол");
        assert_eq!(
            split_prompt("/unknown  exact arg  "),
            ("/unknown", "exact arg")
        );
        assert_eq!(split_prompt("/auto\t reflow"), ("/auto\t", "reflow"));
    }
}
