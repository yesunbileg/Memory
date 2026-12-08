//! Interactive provider-scope dialog shared with the ordinary Mem UI.

use crate::inline_reader::{Terminal, packet_bytes, size};
use rustix::fs::{Mode, OFlags, open};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{self, Read, Write},
    os::unix::fs::FileTypeExt,
};
use unicode_width::UnicodeWidthChar;

const MAX_PACKET: u64 = 16 * 1024;
const MAX_OPTIONS: usize = 64;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    options: Vec<(String, u32, bool)>,
}

#[derive(Serialize)]
struct Response {
    version: u8,
    marked: Option<Vec<usize>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Key {
    Cancel,
    Apply,
    Toggle,
    Up,
    Down,
    PageUp,
    PageDown,
    Click(usize, usize),
    Hover(usize, usize),
    Skip,
}

fn key(input: &mut impl Read) -> io::Result<Key> {
    let mut byte = [0];
    if input.read(&mut byte)? == 0 {
        return Ok(Key::Skip);
    }
    Ok(match byte[0] {
        b'\t' => Key::Toggle,
        b'\r' | b'\n' => Key::Apply,
        b'j' => Key::Down,
        b'k' => Key::Up,
        3 => Key::Cancel,
        27 => {
            if input.read(&mut byte)? == 0 {
                return Ok(Key::Cancel);
            }
            if !matches!(byte[0], b'[' | b'O') {
                return Ok(Key::Skip);
            }
            let mut sequence = [0; 32];
            sequence[0] = byte[0];
            for used in 1..sequence.len() {
                if input.read(&mut byte)? == 0 {
                    return Ok(Key::Skip);
                }
                sequence[used] = byte[0];
                if (0x40..=0x7e).contains(&byte[0]) {
                    return Ok(csi(&sequence[..=used]));
                }
            }
            Key::Skip
        }
        _ => Key::Skip,
    })
}

fn csi(seq: &[u8]) -> Key {
    match seq {
        b"[A" | b"OA" => Key::Up,
        b"[B" | b"OB" => Key::Down,
        b"[5~" => Key::PageUp,
        b"[6~" => Key::PageDown,
        _ => {
            // Unmodified left press or no-button motion; never toggle on release.
            let click = seq.strip_prefix(b"[<0;").map(|s| (s, false));
            let hover = seq.strip_prefix(b"[<35;").map(|s| (s, true));
            click
                .or(hover)
                .and_then(|(s, hover)| {
                    let text = std::str::from_utf8(s.strip_suffix(b"M")?).ok()?;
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Geometry {
    left: usize,
    top: usize,
    width: usize,
    rows: usize,
}

impl Geometry {
    fn fit((width, height): (usize, usize), count: usize) -> Self {
        let panel_width = width.min(60);
        let rows = count.min(height - 5);
        Self {
            left: 1 + (width - panel_width) / 2,
            top: 1 + (height - rows - 4) / 2,
            width: panel_width,
            rows,
        }
    }

    fn hit(self, x: usize, y: usize) -> Option<Key> {
        if !(self.left..self.left + self.width).contains(&x) {
            return None;
        }
        if y == self.top + 1 && x >= self.left + self.width - 5 {
            return Some(Key::Cancel);
        }
        if y == self.top + self.rows + 2 {
            return if x < self.left + 10 {
                Some(Key::Toggle)
            } else if x < self.left + 23 {
                Some(Key::Apply)
            } else {
                None
            };
        }
        (self.top + 2..self.top + 2 + self.rows)
            .contains(&y)
            .then_some(Key::Click(x, y))
    }
}

struct State {
    active: usize,
    marks: Vec<bool>,
    start: usize,
}

impl State {
    fn new(marks: Vec<bool>) -> Self {
        Self {
            active: 0,
            marks,
            start: 0,
        }
    }

    fn scroll(&mut self, rows: usize) {
        if !self.marks.is_empty() {
            self.start = self.start.min(self.marks.len().saturating_sub(rows));
            if self.active < self.start {
                self.start = self.active;
            } else if self.active >= self.start + rows {
                self.start = self.active + 1 - rows;
            }
        }
    }

    /// Some(None) cancels; Some(Some(...)) applies including an empty set.
    fn change(&mut self, pressed: Key, geo: Geometry) -> Option<Option<Vec<usize>>> {
        let pressed = match pressed {
            Key::Click(x, y) => geo.hit(x, y).unwrap_or(Key::Skip),
            Key::Hover(x, y) => match geo.hit(x, y) {
                Some(Key::Click(_, _)) => Key::Hover(x, y),
                _ => Key::Skip,
            },
            key => key,
        };
        let n = self.marks.len();
        if pressed == Key::Cancel {
            return Some(None);
        }
        if pressed == Key::Apply {
            return Some(Some(
                self.marks
                    .iter()
                    .enumerate()
                    .filter_map(|(i, &marked)| marked.then_some(i))
                    .collect(),
            ));
        }
        if n > 0 {
            match pressed {
                Key::Down => self.active = (self.active + 1) % n,
                Key::Up => self.active = (self.active + n - 1) % n,
                Key::PageDown => self.active = (self.active + 8).min(n - 1),
                Key::PageUp => self.active = self.active.saturating_sub(8),
                Key::Toggle => {
                    self.marks[self.active] = !self.marks[self.active];
                    self.active = (self.active + 1).min(n - 1);
                }
                Key::Hover(_, y) => self.active = self.start + y - geo.top - 2,
                Key::Click(_, y) => {
                    self.active = self.start + y - geo.top - 2;
                    self.marks[self.active] = !self.marks[self.active];
                }
                _ => {}
            }
        }
        None
    }
}

fn trim(text: &str, width: usize) -> (String, usize) {
    let mut out = String::new();
    let mut cells = 0;
    for ch in text.chars().filter(|c| !c.is_control()) {
        let len = ch.width().unwrap_or(0);
        if cells + len > width {
            break;
        }
        if len != 0 || cells > 0 {
            out.push(ch);
        }
        cells += len;
    }
    (out, cells)
}

fn lined(
    out: &mut impl Write,
    geo: Geometry,
    y: usize,
    left: &str,
    right: &str,
    active: bool,
) -> io::Result<()> {
    let width = geo.width - 4;
    let (right, right_cells) = trim(right, width / 2);
    let (left, cells) = trim(left, width.saturating_sub(right_cells + 1));
    let pad = width - cells - right_cells;
    write!(out, "\x1b[{y};{}H| ", geo.left)?;
    if active {
        out.write_all(b"\x1b[7m")?;
    }
    write!(out, "{left}{}{right}", " ".repeat(pad))?;
    if active {
        out.write_all(b"\x1b[0m")?;
    }
    out.write_all(b" |")?;
    Ok(())
}

fn frame(input: &Request, state: &State, geo: Geometry) -> io::Result<()> {
    let mut out = io::stdout().lock();
    out.write_all(b"\x1b[H\x1b[2J")?;
    let border = "-".repeat(geo.width - 2);
    write!(out, "\x1b[{};{}H+{border}+", geo.top, geo.left)?;
    lined(
        &mut out,
        geo,
        geo.top + 1,
        "Provider шүүлтүүр",
        "Esc",
        false,
    )?;
    for i in 0..geo.rows {
        let index = state.start + i;
        let (title, count, _) = &input.options[index];
        let mark = if state.marks[index] { "[x]" } else { "[ ]" };
        lined(
            &mut out,
            geo,
            geo.top + 2 + i,
            &format!("{mark} {title}"),
            &format!("{count} чат"),
            index == state.active,
        )?;
    }
    lined(
        &mut out,
        geo,
        geo.top + 2 + geo.rows,
        "Tab       Enter",
        "",
        false,
    )?;
    write!(
        out,
        "\x1b[{};{}H+{border}+",
        geo.top + 3 + geo.rows,
        geo.left
    )?;
    out.flush()
}

pub(super) struct Mouse;

impl Mouse {
    pub(super) fn enable() -> io::Result<Self> {
        let result = Self;
        io::stdout().write_all(b"\x1b[?1003h\x1b[?1006h")?;
        Ok(result)
    }
}

impl Drop for Mouse {
    fn drop(&mut self) {
        let mut out = io::stdout().lock();
        let _ = out.write_all(b"\x1b[?1006l\x1b[?1003l");
        let _ = out.flush();
    }
}

pub(super) fn pipe(fd: &str) -> Result<File, &'static str> {
    let fd = fd
        .parse::<i32>()
        .ok()
        .filter(|&fd| fd >= 3)
        .ok_or("invalid_provider_picker_pipe")?;
    let file = File::from(
        open(
            format!("/proc/self/fd/{fd}"),
            OFlags::PATH | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| "invalid_provider_picker_pipe")?,
    );
    // Inspect only with O_PATH first: never open arbitrary input files for writing.
    if !file.metadata().is_ok_and(|m| m.file_type().is_fifo()) {
        return Err("invalid_provider_picker_pipe");
    }
    use std::os::fd::AsRawFd as _;
    let fd = file.as_raw_fd();
    Ok(File::from(
        open(
            format!("/proc/self/fd/{fd}"),
            OFlags::WRONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .map_err(|_| "invalid_provider_picker_pipe")?,
    ))
}

pub fn run(request_fd: &str, choice_fd: &str) -> Result<(), &'static str> {
    let bytes = packet_bytes(request_fd, MAX_PACKET).map_err(|_| "invalid_provider_picker")?;
    let input: Request = serde_json::from_slice(&bytes).map_err(|_| "invalid_provider_picker")?;
    if input.version != 1
        || input.options.len() > MAX_OPTIONS
        || input.options.iter().any(|(name, _, _)| name.len() > 128)
    {
        return Err("invalid_provider_picker");
    }
    let mut result = pipe(choice_fd)?;
    let mut geo = Geometry::fit(size()?, input.options.len());
    let _tty = Terminal::enter()?;
    let _mouse = Mouse::enable().map_err(|_| "provider_picker_output_unavailable")?;
    let mut state = State::new(input.options.iter().map(|(_, _, marked)| *marked).collect());
    let mut stdin = io::stdin().lock();
    let mut dirty = true;
    loop {
        state.scroll(geo.rows);
        if dirty {
            frame(&input, &state, geo).map_err(|_| "provider_picker_output_unavailable")?;
        }
        let pressed = key(&mut stdin).map_err(|_| "provider_picker_input_unavailable")?;
        if let Some(marked) = state.change(pressed, geo) {
            let data = serde_json::to_vec(&Response { version: 1, marked })
                .map_err(|_| "provider_picker_output_unavailable")?;
            result
                .write_all(&data)
                .map_err(|_| "provider_picker_output_unavailable")?;
            return Ok(());
        }
        let resized = Geometry::fit(size()?, input.options.len());
        dirty = pressed != Key::Skip || resized != geo;
        geo = resized;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_arrow_and_tab_advances_but_click_does_not() {
        let geo = Geometry::fit((53, 32), 3);
        let mut state = State::new(vec![true, true, false]);
        state.change(Key::Up, geo);
        assert_eq!(state.active, 2);
        state.change(Key::Down, geo);
        state.change(Key::Toggle, geo);
        assert_eq!(state.active, 1);
        state.change(Key::Click(geo.left + 5, geo.top + 4), geo);
        assert_eq!(state.active, 2);
        assert_eq!(state.change(Key::Apply, geo), Some(Some(vec![1, 2])));
        assert_eq!(state.change(Key::Cancel, geo), Some(None));
    }

    #[test]
    fn mouse_and_terminal_text_have_restricted_syntax() {
        assert_eq!(csi(b"[<0;14;21M"), Key::Click(14, 21));
        assert_eq!(csi(b"[<0;14;21m"), Key::Skip);
        assert_eq!(csi(b"[<32;14;21M"), Key::Skip);
        assert_eq!(csi(b"[<35;14;21M"), Key::Hover(14, 21));
        assert_eq!(trim("З\x1bа", 3), ("За".into(), 2));
    }
}
