//! Keyboard and layout core over Memory's metadata and bounded message pages.
//! It never opens SQLite, imports, publishes, or emits terminal control bytes.

use crate::{SCHEMA_VERSION, storage::ChronologicalPage, terminal_preview::utc_label};
use serde_json::Value;
use std::collections::HashSet;
use unicode_width::UnicodeWidthChar;

#[path = "terminal_search_casefold.rs"]
mod terminal_search_casefold;

pub const MAX_ITEMS: usize = 50;
const MAX_BODY_CHARS: usize = 2_048;
#[doc(hidden)]
pub const BODY_CHUNK_CHARS: usize = MAX_BODY_CHARS;
const MAX_BACK_PAGES: usize = 50;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Up,
    Down,
    Open,
    Back,
    NextPage,
    PreviousPage,
    ScrollDown,
    ScrollUp,
    Quit,
}

impl Key {
    /// Decode one complete input key; partial/unknown escape sequences are not commands.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        Some(match bytes {
            b"\x1b[A" | b"k" => Self::Up,
            b"\x1b[B" | b"j" => Self::Down,
            b"\r" | b"\n" => Self::Open,
            b"\x1b" | b"h" => Self::Back,
            b"\x1b[6~" | b"]" => Self::NextPage,
            b"\x1b[5~" | b"[" => Self::PreviousPage,
            b"d" => Self::ScrollDown,
            b"u" => Self::ScrollUp,
            b"q" => Self::Quit,
            _ => return None,
        })
    }
}

/// Local-only commands shared with the Python mem client. No network or
/// mutation command is dispatched by the detached terminal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArchiveCommand {
    Chats,
    Search(ArchiveSearch),
    Provider(Provider),
    Help,
    Exit,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    ChatGpt,
    Claude,
    Gemini,
    Codex,
    OpenCode,
}

impl Provider {
    pub fn platform(self) -> &'static str {
        match self {
            Self::ChatGpt => "chatgpt",
            Self::Claude => "claude",
            Self::Gemini => "gemini",
            Self::Codex => "codex",
            Self::OpenCode => "opencode",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::ChatGpt => "ChatGPT",
            Self::Claude => "Claude",
            Self::Gemini => "Gemini",
            Self::Codex => "Codex",
            Self::OpenCode => "OpenCode",
        }
    }
}

impl ArchiveCommand {
    pub fn decode(value: &[u8]) -> Option<Self> {
        let raw = std::str::from_utf8(value)
            .ok()?
            .trim_matches(python_whitespace);
        let command = raw.strip_prefix('/')?.trim_start_matches('/');
        let (name, query) = command.split_once(' ').unwrap_or((command, ""));
        Some(match name.to_ascii_lowercase().as_str() {
            "chats" | "archive" => match ArchiveSearch::new(query) {
                Some(search) => Self::Search(search),
                None => Self::Chats,
            },
            "chatgpt" => Self::Provider(Provider::ChatGpt),
            "claude" => Self::Provider(Provider::Claude),
            "gemini" => Self::Provider(Provider::Gemini),
            "codex" => Self::Provider(Provider::Codex),
            "opencode" => Self::Provider(Provider::OpenCode),
            "help" => Self::Help,
            "exit" | "quit" => Self::Exit,
            _ => Self::Unknown,
        })
    }
}

/// Search local title / provider / project only; a detached snapshot does not
/// calculate Textual's live publication labels or relative-date categories.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveSearch(String);

impl ArchiveSearch {
    fn new(value: &str) -> Option<Self> {
        let folded = casefold(value.trim_matches(python_whitespace));
        (!folded.is_empty()).then_some(Self(folded))
    }

    pub fn matches(&self, id: &str, title: &str, platform: &str, project: &str) -> bool {
        let title = python_metadata(title);
        let title = if title.is_empty() { id } else { &title };
        let provider = python_metadata(platform);
        let project = python_metadata(project);
        casefold(&format!("{title} {provider} · {project}")).contains(&self.0)
    }
}

fn python_whitespace(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '\u{1c}'..='\u{1f}')
}

fn python_metadata(value: &str) -> String {
    let safe: String = value
        .chars()
        .filter_map(|ch| match ch {
            '\r' => Some('\n'),
            '\u{0}'..='\u{8}' | '\u{b}'..='\u{1f}' | '\u{7f}'..='\u{9f}' => None,
            _ => Some(ch),
        })
        .collect();
    safe.split(python_whitespace)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

#[doc(hidden)]
pub fn casefold(text: &str) -> String {
    use terminal_search_casefold::{EXPANSIONS, SIMPLE};
    let mut folded = String::with_capacity(text.len());
    for ch in text.chars() {
        let cp = u32::from(ch);
        let i = SIMPLE.partition_point(|&(_, last, _, _)| last < cp);
        let folded_simple = SIMPLE.get(i).and_then(|&(first, _, step, delta)| {
            if cp >= first && (cp - first) % step == 0 {
                cp.checked_add_signed(delta).and_then(char::from_u32)
            } else {
                None
            }
        });
        if let Some(mapped) = folded_simple {
            folded.push(mapped);
            continue;
        }
        match EXPANSIONS.binary_search_by_key(&ch, |pair| pair.0) {
            Ok(index) => folded.push_str(EXPANSIONS[index].1),
            Err(_) => folded.push(ch),
        }
    }
    folded
}

pub fn render_archive_help(width: usize, height: usize) -> String {
    screen(
        [
            "Memory | archive help",
            "/chats [query], /archive:",
            "  search title/provider/project",
            "/chatgpt, /claude, /gemini:",
            "  open a provider archive",
            "/codex, /opencode: provider",
            "/help: show these commands",
            "/exit, /quit: leave",
            "j/k: move  Enter: open",
            "Only local backup commands.",
        ]
        .map(str::to_owned)
        .to_vec(),
        width.clamp(32, 120),
        height.clamp(10, 80),
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageRequest {
    pub chat_id: String,
    pub after_sequence: i64,
}

#[doc(hidden)]
pub struct BodyChunk {
    pub chat_id: String,
    pub revision: i64,
    pub message_id: String,
    pub sequence: i64,
    pub start: usize,
    pub total: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Effect {
    LoadMessages(MessageRequest),
    Quit,
}

struct ChatRow {
    id: String,
    epoch_seconds: f64,
    message_count: i64,
    revision: i64,
    labels: Option<ChatLabels>,
}

struct ChatLabels {
    title: String,
    platform: String,
    account: String,
}

impl ChatRow {
    fn title(&self) -> &str {
        self.labels
            .as_ref()
            .map(|labels| labels.title.as_str())
            .filter(|title| !title.is_empty())
            .unwrap_or(&self.id)
    }

    fn identity(&self) -> Option<String> {
        let labels = self.labels.as_ref()?;
        let mut parts = [labels.platform.as_str(), labels.account.as_str()]
            .into_iter()
            .filter(|part| !part.is_empty());
        let first = parts.next()?;
        Some(match parts.next() {
            Some(account) => format!("{first} · {account}"),
            None => first.to_owned(),
        })
    }
}

struct Message {
    id: String,
    sequence: i64,
    role: &'static str,
    text: String,
    clipped: bool,
    span: Option<(usize, usize)>,
}

#[derive(Default)]
struct LoadedPage {
    after: i64,
    messages: Vec<Message>,
    next: Option<i64>,
}

#[derive(Clone, Copy)]
enum PageMove {
    Open,
    Next,
    Previous,
}

struct Reader {
    page: LoadedPage,
    stack: Vec<i64>,
    message: usize,
    body_scroll: usize,
    pending: Option<(i64, PageMove)>,
    failed: bool,
}

pub struct ChatNavigator {
    chats: Vec<ChatRow>,
    has_more_chats: bool,
    selected: usize,
    reader: Option<Reader>,
    provider: Option<Provider>,
    search_results: bool,
}

impl ChatNavigator {
    pub fn new(page: &ChronologicalPage) -> Result<Self, &'static str> {
        if page.items.len() > MAX_ITEMS {
            return Err("chat_page_too_large");
        }
        let mut ids = HashSet::with_capacity(page.items.len());
        let mut chats = Vec::with_capacity(page.items.len());
        for row in &page.items {
            if !valid_chat_id(&row.id) || row.message_count < 0 || !ids.insert(row.id.as_str()) {
                return Err("invalid_chat_page");
            }
            chats.push(ChatRow {
                id: row.id.clone(),
                epoch_seconds: row.epoch_seconds,
                message_count: row.message_count,
                revision: row.revision,
                labels: None,
            });
        }
        Ok(Self {
            chats,
            has_more_chats: page.has_more,
            selected: 0,
            reader: None,
            provider: None,
            search_results: false,
        })
    }

    pub fn provider(mut self, provider: Provider) -> Self {
        self.provider = Some(provider);
        self
    }

    pub fn search_results(mut self) -> Self {
        self.search_results = true;
        self
    }

    /// Only annotate an item already present in the verified chronology page.
    /// This is local display text, not an archive or transport serializer.
    pub fn set_labels(&mut self, id: &str, title: &str, platform: &str, account: &str) {
        let Some(chat) = self.chats.iter_mut().find(|chat| chat.id == id) else {
            return;
        };
        let platform = match platform {
            "chatgpt" => "ChatGPT",
            "claude" => "Claude",
            "codex" => "Codex",
            "gemini" => "Gemini",
            "opencode" => "OpenCode",
            _ => platform,
        };
        chat.labels = Some(ChatLabels {
            title: single_line(title, 256),
            platform: single_line(platform, 48),
            account: single_line(account, 96),
        });
    }

    pub fn is_reading(&self) -> bool {
        self.reader.is_some()
    }

    /// A highlighted row is not an active chat until its transcript was
    /// loaded successfully under the selected revision.
    #[doc(hidden)]
    pub fn opened_chat(&self) -> Option<(&str, i64)> {
        let reader = self.reader.as_ref()?;
        if reader.failed || reader.pending.is_some() {
            return None;
        }
        let row = self.chats.get(self.selected)?;
        Some((&row.id, row.revision))
    }

    pub fn selected_revision(&self) -> Option<i64> {
        self.chats.get(self.selected).map(|row| row.revision)
    }

    pub fn key(&mut self, key: Key) -> Option<Effect> {
        if key == Key::Quit {
            return Some(Effect::Quit);
        }
        if key == Key::Back {
            self.reader = None;
            return None;
        }
        let chat = self.chats.get(self.selected)?;
        if let Some(reader) = self.reader.as_mut() {
            if reader.pending.is_some() {
                return None;
            }
            let request = match key {
                Key::NextPage if reader.stack.len() < MAX_BACK_PAGES => {
                    reader.page.next.map(|after| (after, PageMove::Next))
                }
                Key::PreviousPage => reader
                    .stack
                    .last()
                    .copied()
                    .map(|after| (after, PageMove::Previous)),
                Key::Open if reader.failed && reader.page.messages.is_empty() => {
                    Some((0, PageMove::Open))
                }
                Key::Up | Key::Down => {
                    reader.message = shift(reader.message, reader.page.messages.len(), key);
                    reader.body_scroll = 0;
                    None
                }
                Key::ScrollUp => {
                    reader.body_scroll = reader.body_scroll.saturating_sub(6);
                    None
                }
                Key::ScrollDown => {
                    reader.body_scroll = (reader.body_scroll + 6).min(MAX_BODY_CHARS);
                    None
                }
                _ => None,
            };
            let (after_sequence, _) = request?;
            reader.pending = request;
            reader.failed = false;
            return Some(Effect::LoadMessages(MessageRequest {
                chat_id: chat.id.clone(),
                after_sequence,
            }));
        }
        if key == Key::Open {
            self.reader = Some(Reader {
                page: LoadedPage::default(),
                stack: Vec::new(),
                message: 0,
                body_scroll: 0,
                pending: Some((0, PageMove::Open)),
                failed: false,
            });
            return Some(Effect::LoadMessages(MessageRequest {
                chat_id: chat.id.clone(),
                after_sequence: 0,
            }));
        }
        self.selected = shift(self.selected, self.chats.len(), key);
        None
    }

    #[doc(hidden)]
    pub fn adjacent_chunk(&self, forward: bool) -> Option<BodyChunk> {
        let chat = self.chats.get(self.selected)?;
        let reader = self.reader.as_ref()?;
        if reader.failed || reader.pending.is_some() {
            return None;
        }
        let message = reader.page.messages.get(reader.message)?;
        let (current, total) = message.span?;
        let start = if forward {
            let next = current.checked_add(BODY_CHUNK_CHARS)?;
            (next < total).then_some(next)?
        } else {
            current.checked_sub(BODY_CHUNK_CHARS)?
        };
        Some(BodyChunk {
            chat_id: chat.id.clone(),
            revision: chat.revision,
            message_id: message.id.clone(),
            sequence: message.sequence,
            start,
            total,
        })
    }

    #[doc(hidden)]
    pub fn load_chunk(&mut self, chunk: &BodyChunk, body: &str) -> Result<(), &'static str> {
        let bad = "invalid_message_chunk";
        let chat = self.chats.get(self.selected).ok_or(bad)?;
        let reader = self.reader.as_mut().ok_or(bad)?;
        let message = reader.page.messages.get_mut(reader.message).ok_or(bad)?;
        if chat.id != chunk.chat_id
            || chat.revision != chunk.revision
            || message.id != chunk.message_id
            || message.sequence != chunk.sequence
            || message.span.map(|(_, total)| total) != Some(chunk.total)
            || chunk.start >= chunk.total
            || body.chars().count() != (chunk.total - chunk.start).min(BODY_CHUNK_CHARS)
        {
            return Err(bad);
        }
        message.text = sanitized(body).0;
        message.span = Some((chunk.start, chunk.total));
        reader.body_scroll = 0;
        Ok(())
    }

    #[doc(hidden)]
    pub fn refuse_chunk(&mut self) {
        if let Some(reader) = &mut self.reader {
            reader.page.messages.clear();
            reader.page.next = None;
            reader.failed = true;
        }
    }

    /// Consume the v1 envelope for the pending request. Never display unexpected data.
    pub fn load_messages(&mut self, response: &Value) -> Result<(), &'static str> {
        self.load_message_page(response, false)
    }

    #[doc(hidden)]
    pub fn load_message_prefixes(&mut self, response: &Value) -> Result<(), &'static str> {
        self.load_message_page(response, true)
    }

    fn load_message_page(&mut self, response: &Value, prefixes: bool) -> Result<(), &'static str> {
        let reader = self.reader.as_mut().ok_or("no_pending_request")?;
        let (after, action) = reader.pending.ok_or("no_pending_request")?;
        let page = read_page(response, &self.chats[self.selected].id, after, prefixes)?;
        match action {
            PageMove::Open => reader.stack.clear(),
            PageMove::Next => reader.stack.push(reader.page.after),
            PageMove::Previous => {
                reader.stack.pop();
            }
        }
        reader.page = page;
        reader.pending = None;
        reader.failed = false;
        reader.message = 0;
        reader.body_scroll = 0;
        Ok(())
    }

    pub fn fail_messages(&mut self) {
        if let Some(reader) = self.reader.as_mut() {
            if reader.pending.take().is_some() {
                reader.failed = true;
            }
        }
    }

    /// Return one bounded plain-text screen; terminals can handle repaint themselves.
    pub fn render(&self, width: usize, height: usize) -> String {
        let width = width.clamp(32, 120);
        let height = height.clamp(10, 80);
        if let Some(reader) = &self.reader {
            return render_reader(reader, &self.chats[self.selected], width, height);
        }
        let header = if self.search_results {
            "Memory | archive search".to_owned()
        } else {
            self.provider.map_or_else(
                || "Memory | archived chats".to_owned(),
                |provider| format!("Memory | {} archived chats", provider.label()),
            )
        };
        let shortcuts = if width < 33 {
            "j/k: move  Enter: open  q: quit"
        } else {
            "j/k: select  Enter: open  q: quit"
        };
        let mut lines = vec![clip(&header, width), shortcuts.to_owned()];
        if self.chats.is_empty() {
            lines.push(if self.search_results {
                "No matching conversations.".into()
            } else {
                "No archived conversations.".into()
            });
        } else {
            let more = if self.has_more_chats {
                " (first page)"
            } else {
                ""
            };
            lines.push(format!(
                "Selection {}/{}{more}",
                self.selected + 1,
                self.chats.len()
            ));
            let labeled = self.chats.iter().any(|chat| chat.labels.is_some());
            if width >= 72 && !labeled {
                lines.push("  Conversation        UTC                          Messages".into());
            }
            // A wrapped metadata row must not consume another chat's slot.
            // Reserve two rows consistently when any narrow count cannot fit.
            let split_metadata = !labeled
                && width < 72
                && self.chats.iter().any(|chat| {
                    format!("> {}   {} messages", chat.id, chat.message_count).len() > width
                });
            let rows_per_chat = if labeled || split_metadata { 2 } else { 1 };
            let slots = (height - lines.len()) / rows_per_chat;
            let start = self
                .selected
                .saturating_sub(slots / 2)
                .min(self.chats.len().saturating_sub(slots));
            for (index, chat) in self.chats.iter().enumerate().skip(start).take(slots) {
                let marker = if index == self.selected { ">" } else { " " };
                let id = &chat.id;
                if labeled {
                    lines.push(format!("{marker} {}", clip(chat.title(), width - 2)));
                    let count = format!("{} messages", chat.message_count);
                    let identity = chat.identity().unwrap_or_default();
                    let mut detail = if width >= 72 {
                        format!("UTC {} · {count}", utc_label(chat.epoch_seconds))
                    } else {
                        count
                    };
                    if !identity.is_empty() {
                        // Keep a very long account from crowding out file metadata.
                        let identity = clip(&identity, (width - 2).min(48));
                        detail = format!("{identity} · {detail}");
                    }
                    lines.push(format!("  {}", clip(&detail, width - 2)));
                } else if width >= 72 {
                    lines.push(format!(
                        "{marker} {id:<19} {:<28} {:>8}",
                        utc_label(chat.epoch_seconds),
                        chat.message_count
                    ));
                } else if split_metadata {
                    lines.push(format!("{marker} {id}"));
                    lines.push(format!("  {} messages", chat.message_count));
                } else {
                    lines.push(format!("{marker} {id}   {} messages", chat.message_count));
                }
            }
        }
        screen(lines, width, height)
    }
}

fn shift(current: usize, length: usize, key: Key) -> usize {
    match key {
        Key::Up => current.saturating_sub(1),
        Key::Down => (current + 1).min(length.saturating_sub(1)),
        _ => current,
    }
}

fn valid_chat_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 19
        && matches!(
            &bytes[..3],
            b"CG-" | b"CL-" | b"CX-" | b"CV-" | b"GM-" | b"OC-"
        )
        && bytes[3..]
            .iter()
            .all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(b))
}

fn valid_message_id(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn read_page(
    response: &Value,
    expected_chat: &str,
    after: i64,
    prefixes: bool,
) -> Result<LoadedPage, &'static str> {
    let bad = "invalid_message_page";
    if response["page_version"].as_u64() != Some(1)
        || response["schema_version"].as_i64() != Some(SCHEMA_VERSION)
        || response["conversation_id"].as_str() != Some(expected_chat)
        || response["includes_body"].as_bool() != Some(true)
    {
        return Err(bad);
    }
    let rows = response["items"].as_array().ok_or(bad)?;
    if rows.len() > MAX_ITEMS {
        return Err(bad);
    }
    let mut previous = after;
    let mut messages = Vec::with_capacity(rows.len());
    for row in rows {
        let sequence = row["sequence"]
            .as_i64()
            .filter(|&seq| seq > previous)
            .ok_or(bad)?;
        let role = match row["role"].as_str() {
            Some("user") => "You",
            Some("assistant") => "Assistant",
            _ => return Err(bad),
        };
        let id = row["id"]
            .as_str()
            .filter(|id| valid_message_id(id))
            .ok_or(bad)?;
        if !matches!(
            row["kind"].as_str(),
            Some("text" | "progress" | "thinking_summary")
        ) {
            return Err(bad);
        }
        let body = row["text"].as_str().ok_or(bad)?;
        let (text, clipped) = sanitized(body);
        let span = if prefixes {
            let total = row["body_chars"]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or(bad)?;
            if clipped || body.chars().count() != total.min(BODY_CHUNK_CHARS) {
                return Err(bad);
            }
            Some((0, total))
        } else {
            None
        };
        messages.push(Message {
            id: id.to_owned(),
            sequence,
            role,
            text,
            clipped,
            span,
        });
        previous = sequence;
    }
    let next = match response.get("next_after_sequence").ok_or(bad)? {
        Value::Null => None,
        value => Some(
            value
                .as_i64()
                .filter(|&cursor| cursor == previous && cursor > after)
                .ok_or(bad)?,
        ),
    };
    Ok(LoadedPage {
        after,
        messages,
        next,
    })
}

fn sanitized(input: &str) -> (String, bool) {
    let mut chars = input.chars();
    let text = chars
        .by_ref()
        .take(MAX_BODY_CHARS)
        .map(|ch| match ch {
            '\n' => '\n',
            '\t' => ' ',
            '\r' => ' ',
            // Block ANSI/C1 and bidi formatting without changing the archive.
            '\u{061c}'
            | '\u{200e}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}' => '�',
            ch if ch.is_control() => '�',
            _ => ch,
        })
        .collect();
    (text, chars.next().is_some())
}

fn single_line(value: &str, max_chars: usize) -> String {
    let bounded: String = value.chars().take(max_chars).collect();
    sanitized(&bounded)
        .0
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn clip(value: &str, width: usize) -> String {
    let cells = |ch: char| ch.width().unwrap_or(0);
    if value.chars().map(cells).sum::<usize>() <= width {
        return value.to_owned();
    }
    let mut remaining = width.saturating_sub(1);
    let mut clipped: String = value
        .chars()
        .take_while(|&ch| {
            let Some(left) = remaining.checked_sub(cells(ch)) else {
                return false;
            };
            remaining = left;
            true
        })
        .collect();
    clipped.push('…');
    clipped
}

fn render_reader(reader: &Reader, chat: &ChatRow, width: usize, height: usize) -> String {
    let shortcuts = if width < 40 {
        "j/k: msg  [/]: page  h: back  q"
    } else {
        "j/k: message  [/]: page  h: chats  q: quit"
    };
    let mut lines = vec![
        "Memory | archived messages".to_owned(),
        shortcuts.to_owned(),
        "u/d: scroll within message".to_owned(),
    ];
    if chat.labels.is_some() {
        lines.push(clip(chat.title(), width));
        if let Some(identity) = chat.identity() {
            lines.push(clip(&identity, width));
        }
    }
    if reader.pending.is_some() {
        lines.push("Loading archived messages...".into());
    } else if reader.failed {
        lines.push("Could not read the requested messages.".into());
    }
    if let Some(message) = reader.page.messages.get(reader.message) {
        lines.push(format!("{} · message {}", message.role, message.sequence));
        if let Some((offset, total)) = message.span.filter(|(_, total)| *total > BODY_CHUNK_CHARS) {
            lines.push(format!(
                "Chars {}-{total_end}/{total}  < >: chunk",
                offset + 1,
                total_end = (offset + BODY_CHUNK_CHARS).min(total),
            ));
        }
        let body = wrap(&message.text, width);
        // Reserve the actual display rows, including wrapped headers and
        // the footer. Otherwise the last body row can displace the hint.
        let footer = if message.clipped {
            "Message excerpt (text limit reached)."
        } else {
            "Scroll for more of this message."
        };
        let header_rows = lines
            .iter()
            .map(|line| wrap(line, width).len())
            .sum::<usize>();
        let slots = height.saturating_sub(header_rows + wrap(footer, width).len());
        let start = reader.body_scroll.min(body.len().saturating_sub(slots));
        let end = body.len().min(start + slots);
        lines.extend_from_slice(&body[start..end]);
        if message.clipped || start != 0 || end < body.len() {
            lines.push(footer.into());
        }
    } else if reader.pending.is_none() && !reader.failed {
        lines.push("No messages in this page.".into());
    }
    screen(lines, width, height)
}

fn wrap(value: &str, width: usize) -> Vec<String> {
    let mut lines = vec![String::new()];
    let mut col = 0;
    for ch in value.chars() {
        let cell = ch.width().unwrap_or_default();
        if ch == '\n' || col + cell > width {
            lines.push(String::new());
            col = 0;
        }
        if ch != '\n' && (cell != 0 || col > 0) {
            if let Some(line) = lines.last_mut() {
                line.push(ch);
                col += cell;
            }
        }
    }
    lines
}

fn screen(lines: Vec<String>, width: usize, height: usize) -> String {
    let mut output = lines
        .into_iter()
        .flat_map(|line| wrap(&line, width))
        .take(height)
        .collect::<Vec<_>>()
        .join("\n");
    output.push('\n');
    output
}
