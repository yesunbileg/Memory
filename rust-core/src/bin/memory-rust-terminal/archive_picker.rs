//! Interactive local archive search in the ordinary Mem session.

use crate::{
    inline_reader::{Terminal, packet_bytes, size},
    provider_picker::{Mouse, pipe},
};
use memory_rust_catalog::terminal_chat::casefold;
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const MAX_INPUT: u64 = 2 * 1024 * 1024;
const MAX_ROWS: usize = 4096;
const MAX_QUERY: usize = 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    title: String,
    description: String,
    category: String,
    footer: String,
    glyph: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    query: String,
    rows: Vec<Row>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CitationRequest {
    version: u8,
    citations: Vec<CitationRow>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CitationRow {
    label: String,
    message_number: Option<u64>,
    stale: bool,
}

impl CitationRequest {
    fn into_picker(self) -> Result<Request, &'static str> {
        if self.version != 2 || !(1..=512).contains(&self.citations.len()) {
            return Err("invalid_archive_picker");
        }
        // The owner supplies its ordered/deduplicated current answer list and
        // retains every citation identity. Preserve that order and return only
        // its original index. No chat, source ID or passage enters the picker.
        let rows = self
            .citations
            .into_iter()
            .map(|citation| Row {
                title: citation.label,
                description: String::new(),
                category: String::new(),
                footer: match citation.message_number {
                    Some(number) => format!("#{number:04}"),
                    None if citation.stale => "хуучин ишлэл".into(),
                    None => "ишилсэн хэсэг".into(),
                },
                glyph: String::new(),
            })
            .collect();
        Ok(Request {
            version: 1,
            query: String::new(),
            rows,
        })
    }
}

#[derive(Serialize)]
struct Response {
    version: u8,
    selected: Option<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Key {
    Cancel,
    Apply,
    Tab,
    BackTab,
    Stop,
    CompatPalette,
    CompatSources,
    Up,
    Down,
    Left,
    Right,
    Start,
    End,
    PageUp,
    PageDown,
    Delete,
    Eof,
    Backspace,
    DeleteWord,
    ClearLeft,
    Paste,
    WheelUp,
    WheelDown,
    Text(char),
    Click(usize, usize),
    Hover(usize, usize),
    Skip,
}

fn parse_escape(bytes: &[u8]) -> Key {
    match bytes {
        b"[A" | b"OA" => Key::Up,
        b"[B" | b"OB" => Key::Down,
        b"[C" | b"OC" => Key::Right,
        b"[D" | b"OD" => Key::Left,
        b"[H" | b"OH" | b"[1~" | b"[7~" => Key::Start,
        b"[F" | b"OF" | b"[4~" | b"[8~" => Key::End,
        b"[5~" => Key::PageUp,
        b"[6~" => Key::PageDown,
        b"[3~" => Key::Delete,
        b"[200~" => Key::Paste,
        b"[Z" => Key::BackTab,
        _ if bytes.starts_with(b"[<64;") && bytes.ends_with(b"M") => Key::WheelUp,
        _ if bytes.starts_with(b"[<65;") && bytes.ends_with(b"M") => Key::WheelDown,
        _ => {
            let press = bytes.strip_prefix(b"[<0;").map(|s| (s, false));
            let hover = bytes.strip_prefix(b"[<35;").map(|s| (s, true));
            press
                .or(hover)
                .and_then(|(bytes, hover)| {
                    let text = std::str::from_utf8(bytes.strip_suffix(b"M")?).ok()?;
                    let (x, y) = text.split_once(';')?;
                    let x = x.parse().ok()?;
                    let y = y.parse().ok()?;
                    Some(if hover {
                        Key::Hover(x, y)
                    } else {
                        Key::Click(x, y)
                    })
                })
                .unwrap_or(Key::Skip)
        }
    }
}

pub(super) fn read_key(input: &mut impl Read) -> io::Result<Key> {
    let mut byte = [0];
    if input.read(&mut byte)? == 0 {
        return Ok(Key::Skip);
    }
    Ok(match byte[0] {
        b'\r' | b'\n' => Key::Apply,
        b'\t' => Key::Tab,
        3 => Key::Cancel,
        4 => Key::Eof,
        24 => Key::Stop,
        16 => Key::CompatPalette,
        15 => Key::CompatSources,
        8 | 127 => Key::Backspace,
        21 => Key::ClearLeft,
        23 => Key::DeleteWord,
        27 => {
            if input.read(&mut byte)? == 0 {
                return Ok(Key::Cancel);
            }
            if !matches!(byte[0], b'[' | b'O') {
                return Ok(Key::Skip);
            }
            let mut seq = [0; 32];
            seq[0] = byte[0];
            for i in 1..seq.len() {
                if input.read(&mut byte)? == 0 {
                    return Ok(Key::Skip);
                }
                seq[i] = byte[0];
                if (0x40..=0x7e).contains(&byte[0]) {
                    return Ok(parse_escape(&seq[..=i]));
                }
            }
            Key::Skip
        }
        32..=126 => Key::Text(char::from(byte[0])),
        0xc2..=0xf4 => {
            let first = byte[0];
            let n = match first {
                0xc2..=0xdf => 2,
                0xe0..=0xef => 3,
                _ => 4,
            };
            let mut atom = [first; 4];
            for slot in atom.iter_mut().take(n).skip(1) {
                if input.read(&mut byte)? == 0 {
                    return Ok(Key::Skip);
                }
                *slot = byte[0];
            }
            std::str::from_utf8(&atom[..n])
                .ok()
                .and_then(|s| s.chars().next())
                .filter(|c| !c.is_control())
                .map_or(Key::Skip, Key::Text)
        }
        _ => Key::Skip,
    })
}

pub(super) struct BracketPaste;

impl BracketPaste {
    pub(super) fn enable() -> io::Result<Self> {
        let guard = Self;
        io::stdout().write_all(b"\x1b[?2004h")?;
        Ok(guard)
    }
}

impl Drop for BracketPaste {
    fn drop(&mut self) {
        let mut out = io::stdout().lock();
        let _ = out.write_all(b"\x1b[?2004l");
        let _ = out.flush();
    }
}

/// Treat a paste as text, not as a sequence of select/cancel key presses.
pub(super) fn paste(input: &mut impl Read) -> io::Result<String> {
    Ok(paste_fragment(input, false, MAX_QUERY)?.unwrap_or_default())
}

pub(super) fn paste_first_line(input: &mut impl Read) -> io::Result<Option<String>> {
    paste_fragment(input, true, MAX_QUERY)
}

pub(super) fn paste_normal_line(input: &mut impl Read) -> io::Result<Option<String>> {
    paste_fragment(input, true, 16_000)
}

fn paste_fragment(
    input: &mut impl Read,
    first_only: bool,
    limit: usize,
) -> io::Result<Option<String>> {
    const END: &[u8] = b"\x1b[201~";
    let mut bytes = Vec::new();
    let mut matched = 0;
    let mut idle = 0;
    let mut octet = [0];
    for _ in 0..(1024 * 1024) {
        if input.read(&mut octet)? == 0 {
            idle += 1;
            if idle >= 5 {
                break;
            }
            continue;
        }
        idle = 0;
        let ch = octet[0];
        if bytes.len() <= limit + END.len() {
            bytes.push(ch);
        }
        if ch == END[matched] {
            matched += 1;
            if matched == END.len() {
                if bytes.len() > limit + END.len() {
                    return Ok(None);
                }
                bytes.truncate(bytes.len() - END.len());
                if first_only {
                    let Ok(decoded) = std::str::from_utf8(&bytes) else {
                        return Ok(None);
                    };
                    let first = decoded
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
                    return Ok((!first.chars().any(|c| c.is_control() && c != '\t'))
                        .then(|| first.to_owned()));
                }
                return Ok(Some(
                    String::from_utf8_lossy(&bytes)
                        .chars()
                        .map(|ch| {
                            if matches!(ch, '\n' | '\r' | '\t') {
                                ' '
                            } else {
                                ch
                            }
                        })
                        .filter(|ch| !ch.is_control())
                        .collect(),
                ));
            }
        } else {
            matched = usize::from(ch == END[0]);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "unfinished_paste",
    ))
}

struct Search {
    query: String,
    cursor: usize,
    matches: Vec<usize>,
    visible: Vec<Option<usize>>,
    active: usize,
    start: usize,
}

impl Search {
    fn new(input: &Request, keys: &[String]) -> Self {
        let mut state = Self {
            query: input.query.clone(),
            cursor: input.query.len(),
            matches: Vec::new(),
            visible: Vec::new(),
            active: 0,
            start: 0,
        };
        state.rebuild(&input.rows, keys);
        state
    }

    fn rebuild(&mut self, rows: &[Row], keys: &[String]) {
        let query = casefold(
            self.query
                .trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)),
        );
        self.active = 0;
        self.start = 0;
        self.matches.clear();
        self.visible.clear();
        let mut group = "";
        for (index, row) in rows.iter().enumerate() {
            if !query.is_empty() && !keys[index].contains(&query) {
                continue;
            }
            if query.is_empty() && !row.category.is_empty() && row.category != group {
                self.visible.push(None);
                group = &row.category;
            }
            self.matches.push(self.visible.len());
            self.visible.push(Some(index));
        }
    }

    fn previous_offset(&self) -> usize {
        self.query[..self.cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(index, _)| index)
    }

    fn next_offset(&self) -> usize {
        self.query[self.cursor..]
            .chars()
            .next()
            .map_or(self.cursor, |c| self.cursor + c.len_utf8())
    }

    fn edit(&mut self, key: Key) -> bool {
        match key {
            Key::Text(ch) if self.query.len() + ch.len_utf8() <= MAX_QUERY => {
                self.query.insert(self.cursor, ch);
                self.cursor += ch.len_utf8();
                true
            }
            Key::Backspace if self.cursor > 0 => {
                let next = self.previous_offset();
                self.query.replace_range(next..self.cursor, "");
                self.cursor = next;
                true
            }
            Key::Delete if self.cursor < self.query.len() => {
                self.query
                    .replace_range(self.cursor..self.next_offset(), "");
                true
            }
            Key::ClearLeft if self.cursor > 0 => {
                self.query.replace_range(..self.cursor, "");
                self.cursor = 0;
                true
            }
            Key::DeleteWord if self.cursor > 0 => {
                let left = &self.query[..self.cursor];
                let next = left
                    .trim_end()
                    .rfind(char::is_whitespace)
                    .map_or(0, |i| i + left[i..].chars().next().unwrap().len_utf8());
                self.query.replace_range(next..self.cursor, "");
                self.cursor = next;
                true
            }
            Key::Left => {
                self.cursor = self.previous_offset();
                false
            }
            Key::Right => {
                self.cursor = self.next_offset();
                false
            }
            Key::Start => {
                self.cursor = 0;
                false
            }
            Key::End => {
                self.cursor = self.query.len();
                false
            }
            _ => false,
        }
    }

    fn scroll(&mut self, count: usize) {
        if let Some(&row) = self.matches.get(self.active) {
            self.start = self.start.min(self.visible.len().saturating_sub(count));
            if row < self.start {
                self.start =
                    row.saturating_sub(usize::from(row > 0 && self.visible[row - 1].is_none()));
            } else if row >= self.start + count {
                self.start = row + 1 - count;
            }
        }
    }

    fn selected(&self) -> Option<usize> {
        self.matches
            .get(self.active)
            .and_then(|&ix| self.visible[ix])
    }

    fn move_result(&mut self, key: Key) {
        let n = self.matches.len();
        if n > 0 {
            self.active = match key {
                Key::Up => (self.active + n - 1) % n,
                Key::Down => (self.active + 1) % n,
                Key::PageUp => self.active.saturating_sub(8),
                Key::WheelUp => self.active.saturating_sub(3),
                Key::WheelDown => self.active.saturating_add(3).min(n - 1),
                Key::PageDown => self.active.saturating_add(8).min(n - 1),
                _ => self.active,
            };
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Geometry {
    x: usize,
    y: usize,
    width: usize,
    count: usize,
}

impl Geometry {
    fn fit((width, height): (usize, usize), count: usize, max_width: usize) -> Self {
        let panel = width.min(max_width);
        let count = count.min(height.saturating_sub(6)).max(1);
        Self {
            x: 1 + (width - panel) / 2,
            y: 1 + (height - count - 5) / 2,
            width: panel,
            count,
        }
    }
}

fn trim(value: &str, width: usize) -> (&str, usize) {
    let mut cells = 0;
    for (i, c) in value.char_indices() {
        let n = c.width().unwrap_or(0);
        if cells + n > width {
            return (&value[..i], cells);
        }
        cells += n;
    }
    (value, cells)
}

fn row(
    out: &mut impl Write,
    geo: Geometry,
    y: usize,
    left: &str,
    right: &str,
    emph: bool,
) -> io::Result<()> {
    let width = geo.width - 4;
    let (right, right_cells) = trim(right, width / 2);
    let (left, left_cells) = trim(left, width - right_cells - 1);
    write!(out, "\x1b[{y};{}H| ", geo.x)?;
    if emph {
        out.write_all(b"\x1b[7m")?;
    }
    write!(
        out,
        "{left}{}{right}",
        " ".repeat(width - left_cells - right_cells)
    )?;
    if emph {
        out.write_all(b"\x1b[0m")?;
    }
    out.write_all(b" |")
}

#[derive(Clone, Copy)]
pub enum Mode {
    Archive,
    Commands,
    Sources,
    SourcesTyped,
}

impl Mode {
    fn labels(self) -> (&'static str, &'static str, &'static str, usize) {
        match self {
            Self::Archive => ("Чатууд", "Чат хайх: ", "Enter: нээх", 100),
            Self::Commands => ("Командууд", "Команд хайх: ", "Enter: ажиллуулах", 64),
            Self::Sources | Self::SourcesTyped => (
                "Мессежийн ишлэлүүд",
                "Ишлэл хайх: ",
                "Enter: ишлэл нээх",
                60,
            ),
        }
    }
}

fn paint(
    mut out: &mut impl Write,
    input: &Request,
    search: &Search,
    geo: Geometry,
    mode: Mode,
) -> io::Result<()> {
    let edge = "-".repeat(geo.width - 2);
    write!(
        out,
        "\x1b[?25l\x1b[H\x1b[2J\x1b[{};{}H+{edge}+",
        geo.y, geo.x
    )?;
    let (title, prefix, apply, _) = mode.labels();
    row(&mut out, geo, geo.y + 1, title, "Esc", false)?;
    let available = geo.width.saturating_sub(prefix.width() + 6);
    let end_width = search.query[..search.cursor].width();
    let mut start = 0;
    if end_width > available {
        let mut cells = 0;
        start = search.cursor;
        for (offset, ch) in search.query[..search.cursor].char_indices().rev() {
            cells += ch.width().unwrap_or(0);
            if cells > available {
                break;
            }
            start = offset;
        }
    }
    let (query, _) = trim(&search.query[start..], available);
    row(
        &mut out,
        geo,
        geo.y + 2,
        &format!("{prefix}{query}"),
        "",
        false,
    )?;
    for screen in 0..geo.count {
        let position = search.start + screen;
        let y = geo.y + 3 + screen;
        let left;
        let (text, right, active) = match search.visible.get(position) {
            Some(Some(index)) => {
                let option = &input.rows[*index];
                left = format!("{} {}  {}", option.glyph, option.title, option.description);
                (
                    left.as_str(),
                    option.footer.as_str(),
                    search.selected() == Some(*index),
                )
            }
            Some(None) => {
                let index = search.visible[position + 1].unwrap();
                (input.rows[index].category.as_str(), "", false)
            }
            None if search.visible.is_empty() && screen == 0 => ("Үр дүн олдсонгүй", "", false),
            None => ("", "", false),
        };
        row(&mut out, geo, y, text, right, active)?;
    }
    row(&mut out, geo, geo.y + geo.count + 3, apply, "", false)?;
    let cursor_x = geo.x + 2 + prefix.width() + search.query[start..search.cursor].width();
    write!(
        out,
        "\x1b[{};{}H+{edge}+\x1b[{};{cursor_x}H\x1b[?25h",
        geo.y + geo.count + 4,
        geo.x,
        geo.y + 2,
    )?;
    out.flush()
}

fn safe(value: &str, limit: usize) -> bool {
    value.len() <= limit && !value.chars().any(char::is_control)
}

pub fn run(request_fd: &str, choice_fd: &str, mode: Mode) -> Result<(), &'static str> {
    let bytes = packet_bytes(request_fd, MAX_INPUT).map_err(|_| "invalid_archive_picker")?;
    let input: Request = match mode {
        Mode::SourcesTyped => serde_json::from_slice::<CitationRequest>(&bytes)
            .map_err(|_| "invalid_archive_picker")?
            .into_picker()?,
        _ => serde_json::from_slice(&bytes).map_err(|_| "invalid_archive_picker")?,
    };
    if input.version != 1
        || !safe(&input.query, MAX_QUERY)
        || input.rows.len() > MAX_ROWS
        || input.rows.iter().any(|row| {
            !safe(&row.title, 1024)
                || !safe(&row.description, 4096)
                || !safe(&row.category, 128)
                || !safe(&row.footer, 64)
                || !safe(&row.glyph, 32)
        })
    {
        return Err("invalid_archive_picker");
    }
    let mut output = pipe(choice_fd)?;
    let _screen = Terminal::enter()?;
    let _mouse = Mouse::enable().map_err(|_| "archive_picker_output_unavailable")?;
    let _paste = BracketPaste::enable().map_err(|_| "archive_picker_output_unavailable")?;
    let selected = select(
        &input,
        mode,
        &mut io::stdin().lock(),
        &mut io::stdout().lock(),
    )?;
    let reply = serde_json::to_vec(&Response {
        version: 1,
        selected,
    })
    .map_err(|_| "archive_picker_output_unavailable")?;
    output
        .write_all(&reply)
        .map_err(|_| "archive_picker_output_unavailable")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bracketed_paste_cannot_execute_newline_or_escape() {
        assert_eq!(
            paste(&mut &b"\nSTRASSE\r\t\x01\x1b[201~"[..]).unwrap(),
            " STRASSE  "
        );
        assert!(paste(&mut &b"unfinished"[..]).is_err());
    }

    #[test]
    fn text_edit_then_unicode_filter_preserves_scope_and_casefold() {
        let row = |title: &str, desc: &str| Row {
            title: title.into(),
            description: desc.into(),
            category: "today".into(),
            footer: "".into(),
            glyph: "".into(),
        };
        let input = Request {
            version: 1,
            query: "StraXße".into(),
            rows: vec![row("Other", ""), row("Straße", "Монгол")],
        };
        let keys = vec!["other".into(), "strasse монгол".into()];
        let mut state = Search::new(&input, &keys);
        assert_eq!(state.selected(), None);
        state.edit(Key::Left);
        state.edit(Key::Left);
        assert!(state.edit(Key::Backspace));
        state.rebuild(&input.rows, &keys);
        assert_eq!(state.selected(), Some(1));
        assert!(state.edit(Key::Text('界')));
        assert!(state.edit(Key::Backspace));
        state.rebuild(&input.rows, &keys);
        assert_eq!(state.selected(), Some(1));
    }
}

fn select(
    input: &Request,
    mode: Mode,
    stdin: &mut impl Read,
    out: &mut impl Write,
) -> Result<Option<usize>, &'static str> {
    let keys: Vec<_> = input
        .rows
        .iter()
        .map(|r| {
            casefold(&format!(
                "{} {} {} {}",
                r.title, r.description, r.category, r.footer
            ))
        })
        .collect();
    let mut search = Search::new(input, &keys);
    let (_, _, _, max_width) = mode.labels();
    let mut geo = Geometry::fit(size()?, search.visible.len(), max_width);
    let mut dirty = true;
    let selected = loop {
        search.scroll(geo.count);
        if dirty {
            paint(out, input, &search, geo, mode)
                .map_err(|_| "archive_picker_output_unavailable")?;
        }
        let key = read_key(stdin).map_err(|_| "archive_picker_input_unavailable")?;
        match key {
            Key::Cancel => break None,
            Key::Paste => {
                let text = paste(stdin).map_err(|_| "archive_picker_input_unavailable")?;
                if !text.is_empty() && search.query.len() + text.len() <= MAX_QUERY {
                    search.query.insert_str(search.cursor, &text);
                    search.cursor += text.len();
                    search.rebuild(&input.rows, &keys);
                }
            }
            Key::Apply => {
                if let Some(index) = search.selected() {
                    break Some(index);
                }
            }
            Key::Click(x, y) | Key::Hover(x, y) if (geo.x..geo.x + geo.width).contains(&x) => {
                if matches!(key, Key::Click(..)) && y == geo.y + 1 && x >= geo.x + geo.width - 5 {
                    break None;
                }
                if matches!(key, Key::Click(..)) && y == geo.y + geo.count + 3 {
                    if let Some(index) = search.selected() {
                        break Some(index);
                    }
                }
                if (geo.y + 3..geo.y + 3 + geo.count).contains(&y) {
                    let row = search.start + y - geo.y - 3;
                    if let Some(active) = search.matches.iter().position(|&pos| pos == row) {
                        search.active = active;
                        if matches!(key, Key::Click(..)) {
                            break search.selected();
                        }
                    }
                }
            }
            key => {
                if search.edit(key) {
                    search.rebuild(&input.rows, &keys);
                }
                search.move_result(key);
            }
        }
        let fixed = Geometry::fit(size()?, search.visible.len(), max_width);
        dirty = key != Key::Skip || fixed != geo;
        geo = fixed;
    };
    Ok(selected)
}

/// Run the ordinary command picker inside the prompt's existing terminal.
/// Output is an allowlisted command from the compiled catalog, never query text.
pub(super) fn prompt_palette(
    stdin: &mut impl Read,
    out: &mut impl Write,
) -> Result<Option<String>, &'static str> {
    let catalog: Vec<(String, String, String, String)> =
        serde_json::from_str(include_str!("prompt_palette_catalog.json"))
            .map_err(|_| "invalid_archive_picker")?;
    let input = Request {
        version: 1,
        query: String::new(),
        rows: catalog
            .into_iter()
            .map(|(name, title, description, category)| Row {
                title,
                description,
                category,
                footer: format!("/{name}"),
                glyph: String::new(),
            })
            .collect(),
    };
    let _mouse = Mouse::enable().map_err(|_| "archive_picker_output_unavailable")?;
    Ok(select(&input, Mode::Commands, stdin, out)?.map(|index| input.rows[index].footer.clone()))
}
