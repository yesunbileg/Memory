//! Configured Connections view inside the ordinary native Mem prompt.
//! Opening/closing this view never starts a provider operation.

use crate::{
    archive_picker::Key, chat_session::LocalOwner, local_flow::read_rows, provider_picker::Mouse,
};
use memory_rust_catalog::archive_status::optional_setting;
use rusqlite::Transaction;
use serde_json::Value;
use std::{io::Write, path::Path};
use unicode_width::UnicodeWidthStr;

const IO: &str = "native_connection_view_unavailable";
const ACTIONS: [(&str, &str); 4] = [
    ("/login", "Google нэвтрэх"),
    ("/docs-connect", "Docs идэвхжүүлэх"),
    ("/check", "Шалгах"),
    ("/flow", "Урсгал"),
];

fn safe_text(value: &str) -> String {
    let mut text = String::new();
    for ch in value.chars() {
        if ch.is_control()
            || matches!(ch, '\u{061c}' | '\u{200e}'..='\u{200f}'
                | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        {
            text.extend(ch.escape_unicode());
        } else {
            text.push(ch);
        }
    }
    text
}

fn cached_rows(tx: &Transaction<'_>, path: &Path) -> Result<Vec<String>, &'static str> {
    // The caller's LocalOwner has already fenced the archive identity and
    // admitted the manual binding (no enabled Docs or automatic publication).
    let binding = optional_setting(tx, "notebook_id")
        .ok_or(IO)?
        .and_then(|value| {
            value
                .as_str()
                .filter(|id| !id.trim().is_empty())
                .map(str::to_owned)
        })
        .ok_or(IO)?;
    let identity = optional_setting(tx, "notebook_identity").ok_or(IO)?;
    let identity = identity
        .as_ref()
        .filter(|value| value.get("id").and_then(Value::as_str) == Some(binding.as_str()));
    let field = |key| {
        identity
            .and_then(|value| value.get(key))
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(safe_text)
    };
    let mut rows = vec![
        "NotebookLM".into(),
        "NotebookLM тохируулсан · /check".into(),
    ];
    if let Some(title) = field("title") {
        rows.push(title);
    }
    rows.push(format!(
        "Google аккаунт · {}",
        field("account").unwrap_or_else(|| "Шалгалтаар тодорхойгүй".into())
    ));
    if let Some(checked_at) = field("checked_at") {
        // This is the stored observation, not a fresh check or a local-time
        // conversion. Do not infer current permission from cached can_write.
        rows.push(format!("Өмнөх шалгалтын хадгалсан хугацаа · {checked_at}"));
    }
    rows.extend([
        "Одоогийн холболт, эрх баталгаажаагүй · /check".into(),
        String::new(),
        "Google Docs".into(),
        "NotebookLM, Docs нэг Google нэвтрэлттэй. /login командаар шинэчилнэ.".into(),
        "Docs нэвтрэлт шалгагдаагүй · /login".into(),
        "Docs-оор нийтлэхийг тусад нь идэвхжүүлнэ.".into(),
        String::new(),
        "Вебээс локал архивт".into(),
        "Receiver: not checked".into(),
        "Brave → AI Memory → Sync now".into(),
        safe_text(&path.to_string_lossy()),
    ]);
    Ok(rows)
}

pub(super) enum Outcome {
    Open,
    Cancel,
    Action(&'static str),
}

pub(super) struct View {
    top: usize,
    focus: usize,
    painted: Option<(usize, usize)>,
    _mouse: Mouse,
}

impl View {
    pub(super) fn new() -> Result<Self, &'static str> {
        Ok(Self {
            top: 0,
            focus: 0,
            painted: None,
            _mouse: Mouse::enable().map_err(|_| IO)?,
        })
    }

    fn title(width: usize) -> &'static str {
        if width >= 30 {
            "Холболт · NotebookLM  [Esc]"
        } else {
            "Холболт  [Esc]"
        }
    }

    fn label(index: usize, width: usize) -> &'static str {
        if index == 1 && width < 62 {
            "Docs sync"
        } else {
            ACTIONS[index].1
        }
    }

    fn page(height: usize) -> usize {
        height.saturating_sub(ACTIONS.len() + 2).max(1)
    }

    pub(super) fn paint(
        &mut self,
        owner: &LocalOwner,
        out: &mut impl Write,
        dimensions: (usize, usize),
    ) -> Result<(), &'static str> {
        let (width, height) = dimensions;
        // Read only the selected owner, in one checked transaction. Never
        // inspect login storage, extension profiles or receiver sockets.
        let rows = owner.read(|tx| cached_rows(tx, &owner.path))?;
        let lines = read_rows(&rows, width);
        let page = Self::page(height);
        self.top = self.top.min(lines.len().saturating_sub(page));
        write!(
            out,
            "\x1b[H\x1b[2J\x1b[?25l\x1b[1m{}\x1b[0m\r\n",
            Self::title(width)
        )
        .map_err(|_| IO)?;
        for line in lines.iter().skip(self.top).take(page) {
            write!(out, "{line}\r\n").map_err(|_| IO)?;
        }
        for index in 0..ACTIONS.len() {
            let row = height - ACTIONS.len() + index;
            let label = Self::label(index, width);
            let style = if self.focus == index {
                "\x1b[7m"
            } else {
                "\x1b[0m"
            };
            write!(out, "\x1b[{row};1H{style}[{label}]\x1b[0m").map_err(|_| IO)?;
        }
        let hint = if width >= 40 {
            "Tab/Enter · ↑↓ PgUp/PgDn · Esc"
        } else {
            "Tab/Enter · Esc"
        };
        write!(out, "\x1b[{height};1H{hint}").map_err(|_| IO)?;
        out.flush().map_err(|_| IO)?;
        self.painted = Some(dimensions);
        Ok(())
    }

    pub(super) fn key(&mut self, event: Key, dimensions: (usize, usize)) -> Outcome {
        let (width, height) = dimensions;
        let page = Self::page(height);
        let stable = self.painted == Some(dimensions);
        match event {
            Key::Cancel | Key::Eof | Key::Text('q') => return Outcome::Cancel,
            Key::Tab => self.focus = (self.focus + 1) % ACTIONS.len(),
            Key::BackTab => self.focus = (self.focus + ACTIONS.len() - 1) % ACTIONS.len(),
            Key::Up | Key::Text('k') => self.top = self.top.saturating_sub(1),
            Key::Down | Key::Text('j') => self.top = self.top.saturating_add(1),
            Key::WheelUp => self.top = self.top.saturating_sub(3),
            Key::WheelDown => self.top = self.top.saturating_add(3),
            Key::PageUp => self.top = self.top.saturating_sub(page),
            Key::PageDown => self.top = self.top.saturating_add(page),
            Key::Start => self.top = 0,
            Key::End => self.top = usize::MAX,
            Key::Apply if stable => return Outcome::Action(ACTIONS[self.focus].0),
            Key::Click(x, y) if stable => {
                let title_width = Self::title(width).width();
                if y == 1 && (title_width - 4..=title_width).contains(&x) {
                    return Outcome::Cancel;
                }
                if let Some(index) = y.checked_sub(height - ACTIONS.len()) {
                    if index < ACTIONS.len()
                        && (1..=Self::label(index, width).width() + 2).contains(&x)
                    {
                        return Outcome::Action(ACTIONS[index].0);
                    }
                }
            }
            _ => {}
        }
        Outcome::Open
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::{Connection, params};

    #[test]
    fn cached_identity_only_for_current_binding_and_no_fresh_permission_claim() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE settings(key TEXT PRIMARY KEY, value TEXT NOT NULL);")
            .unwrap();
        db.execute(
            "INSERT INTO settings VALUES('notebook_id',?1)",
            ["\"test_binding\""],
        )
        .unwrap();
        let identity = serde_json::json!({"id":"test_binding","title":"A\u{1b}B\u{202e}C",
            "account":"test@example.invalid","checked_at":"2026-01-01T00:00:00+00:00","can_write":true});
        db.execute(
            "INSERT INTO settings VALUES('notebook_identity',?1)",
            [identity.to_string()],
        )
        .unwrap();
        let path = Path::new("/tmp/archive  pin.sqlite");
        let tx = db.transaction().unwrap();
        let rows = cached_rows(&tx, path).unwrap().join("\n");
        assert!(rows.contains("test@example.invalid"));
        assert!(rows.contains("A\\u{1b}B\\u{202e}C"));
        assert!(rows.contains("2026-01-01T00:00:00+00:00"));
        assert!(rows.contains("Одоогийн холболт, эрх баталгаажаагүй"));
        assert!(rows.contains("archive  pin.sqlite"));
        assert!(!rows.contains('\u{1b}'));
        assert!(!rows.contains('\u{202e}'));
        tx.execute("UPDATE settings SET value=?1 WHERE key='notebook_identity'", params![serde_json::json!({"id":"other","account":"wrong@example.invalid","title":"wrong title"}).to_string()]).unwrap();
        let rows = cached_rows(&tx, path).unwrap().join("\n");
        assert!(!rows.contains("wrong"));
        assert!(rows.contains("Шалгалтаар тодорхойгүй"));
    }
}
