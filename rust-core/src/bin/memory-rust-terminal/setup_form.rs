//! Local /setup draft and archive selection. The launcher supplies the resolved
//! archive; the provider owner alone may create it, bind a notebook or log in.
use crate::{
    archive_picker::{Key, paste_first_line, read_key},
    chat_session::LocalOwner,
    inline_reader::size,
    local_flow::wrap,
};
use rusqlite::Transaction;
use serde::Serialize;
use serde_json::Value;
use std::{
    ffi::OsString,
    fs,
    io::{self, Read, Write},
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
};
use unicode_width::UnicodeWidthChar;

const REFUSED: &str = "setup_archive_or_settings_unsupported";
const CHANGED: &str = "setup_archive_changed";
const IO: &str = "setup_form_io";

// Do not read the receipt secret into the draft. The current archive validator
// owns its shape. All other admitted settings retain their exact SQL spelling,
// including the distinction between an absent row and an explicit null/false.
#[derive(PartialEq, Eq)]
struct Settings(Vec<(String, Option<String>)>);

fn settings(tx: &Transaction<'_>) -> Result<Settings, &'static str> {
    let mut stmt = tx
        .prepare(
            "SELECT key, CASE WHEN key='receipt_key' THEN NULL
                          WHEN typeof(value)='text' AND length(CAST(value AS BLOB))<=4096
                          THEN value END FROM main.settings ORDER BY key LIMIT 17",
        )
        .map_err(|_| REFUSED)?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })
        .map_err(|_| REFUSED)?;
    let mut admitted = Vec::new();
    for row in rows {
        let (key, raw) = row.map_err(|_| REFUSED)?;
        if key != "receipt_key" {
            let value: Value =
                serde_json::from_str(raw.as_deref().ok_or(REFUSED)?).map_err(|_| REFUSED)?;
            let allowed = match key.as_str() {
                "archive_instance_id" => value.as_str().is_some_and(|s| {
                    s.len() == 32
                        && s.bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                }),
                "tui_auto_sync" => value == Value::Bool(false),
                "notebook_id" | "storage_path" | "notebook_login_profile" | "google_auth_owned" => {
                    value.is_null() || value.as_str() == Some("")
                }
                "notebook_identity" | "docs_web_session" => value.is_null(),
                // An unresolved create is not a new setup. Even attach needs
                // the existing recovery owner. Unknown rows are never dropped.
                _ => false,
            };
            if !allowed {
                return Err(REFUSED);
            }
        }
        admitted.push((key, raw));
    }
    if !admitted.iter().any(|(key, _)| key == "receipt_key")
        || !admitted.iter().any(|(key, _)| key == "archive_instance_id")
    {
        return Err(REFUSED);
    }
    Ok(Settings(admitted))
}

#[derive(PartialEq, Eq)]
enum ArchiveState {
    Existing {
        identity: (u64, u64),
        instance: String,
        settings: Settings,
    },
    Missing {
        ancestor: PathBuf,
        identity: (u64, u64),
    },
}

/// This is deliberately not a database browser: baseline Backend selects one
/// archive before /setup (explicit --db, environment, then default). Never
/// substitute a different path or create parent directories on selection.
#[derive(PartialEq, Eq)]
pub(super) struct Selection {
    path: PathBuf,
    state: ArchiveState,
}

fn file_id(m: &fs::Metadata) -> (u64, u64) {
    (m.dev(), m.ino())
}

fn absent(path: &Path) -> Result<(), &'static str> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        _ => Err(REFUSED),
    }
}

fn missing_state(path: &Path) -> Result<ArchiveState, &'static str> {
    absent(path)?;
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut sidecar: OsString = path.as_os_str().to_owned();
        sidecar.push(suffix);
        absent(Path::new(&sidecar))?;
    }
    let mut ancestor = path.parent().ok_or(REFUSED)?;
    loop {
        match fs::symlink_metadata(ancestor) {
            Ok(meta) => {
                if !meta.is_dir() || ancestor.canonicalize().map_err(|_| REFUSED)? != ancestor {
                    return Err(REFUSED);
                }
                return Ok(ArchiveState::Missing {
                    ancestor: ancestor.to_owned(),
                    identity: file_id(&meta),
                });
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                ancestor = ancestor.parent().ok_or(REFUSED)?;
            }
            _ => return Err(REFUSED),
        }
    }
}

pub(super) fn select_archive(
    path: &Path,
    owner: Option<&LocalOwner>,
) -> Result<Selection, &'static str> {
    if !path.is_absolute()
        || path.file_name().is_none()
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir))
        || path
            .to_str()
            .is_none_or(|s| s.chars().any(|c| !safe_display(c)))
    {
        return Err(REFUSED);
    }
    let state = if let Some(owner) = owner {
        if path != owner.path.as_path() || path.canonicalize().map_err(|_| REFUSED)? != path {
            return Err(REFUSED);
        }
        ArchiveState::Existing {
            identity: owner.identity,
            instance: owner.instance.clone(),
            settings: owner.read(settings)?,
        }
    } else {
        // A missing archive may enter the form without a LocalOwner, but an
        // existing file never bypasses the existing validated owner path.
        missing_state(path)?
    };
    Ok(Selection {
        path: path.to_owned(),
        state,
    })
}

impl Selection {
    pub(super) fn is_missing(&self) -> bool {
        matches!(&self.state, ArchiveState::Missing { .. })
    }
    pub(super) fn settings_fingerprint(&self) -> Result<String, &'static str> {
        use sha2::{Digest, Sha256};
        let ArchiveState::Existing { settings, .. } = &self.state else {
            return Err(REFUSED);
        };
        let raw = serde_json::to_vec(&settings.0).map_err(|_| REFUSED)?;
        Ok(format!("{:x}", Sha256::digest(raw)))
    }
    /// Repeat at submission and immediately before the provider owner takes
    /// over. This is an observation, not the provider's cooperative lock.
    pub(super) fn verify(&self, owner: Option<&LocalOwner>) -> Result<(), &'static str> {
        if select_archive(&self.path, owner).map_err(|_| CHANGED)? != *self {
            return Err(CHANGED);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Create,
    Attach,
}
impl Mode {
    fn wire(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Attach => "attach",
        }
    }
    fn limit(self) -> usize {
        match self {
            Self::Create => 150,
            Self::Attach => 512,
        }
    }
}

// Identical field names to mem_backend.Backend.call("setup", fields).
// Deliberately no Debug, history, provider token, command line or logging.
#[derive(Serialize, PartialEq, Eq)]
pub(super) struct Fields {
    mode: &'static str,
    value: String,
    profile: String,
    account: String,
}

pub(super) struct Request {
    pub(super) archive: Selection,
    pub(super) fields: Fields,
}

// Python str.strip()/split() recognizes these extra C0 separators as well.
fn py_space(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\x1c'..='\x1f')
}
fn backend_line(value: &str) -> bool {
    !value
        .chars()
        .any(|c| matches!(c, '\0'..='\x08' | '\x0b'..='\x1f' | '\x7f'..='\u{9f}'))
        && value
            .split(py_space)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
            == value
}
fn safe_display(c: char) -> bool {
    !c.is_control()
        && !matches!(c, '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{2028}' | '\u{2029}')
}
fn printable(c: char) -> char {
    if safe_display(c) { c } else { '�' }
}

struct Field {
    chars: Vec<char>,
    cursor: usize,
    limit: usize,
    rejected: bool,
}
impl Field {
    fn new(value: &str, limit: usize) -> Self {
        let chars: Vec<char> = value.chars().collect();
        Self {
            cursor: chars.len(),
            chars,
            limit,
            rejected: false,
        }
    }
    fn insert(&mut self, text: &str) -> bool {
        if text.chars().any(|c| c.is_control())
            || self.chars.len() + text.chars().count() > self.limit
        {
            self.rejected = true;
            return false;
        }
        self.rejected = false;
        let n = text.chars().count();
        self.chars.splice(self.cursor..self.cursor, text.chars());
        self.cursor += n;
        true
    }
    fn edit(&mut self, key: Key) -> bool {
        match key {
            Key::Text(c) => return self.insert(c.encode_utf8(&mut [0; 4])),
            Key::Left => self.cursor = self.cursor.saturating_sub(1),
            Key::Right => self.cursor = (self.cursor + 1).min(self.chars.len()),
            Key::Start => self.cursor = 0,
            Key::End => self.cursor = self.chars.len(),
            Key::Backspace if self.cursor > 0 => {
                self.cursor -= 1;
                self.chars.remove(self.cursor);
                self.rejected = false;
            }
            Key::Delete if self.cursor < self.chars.len() => {
                self.chars.remove(self.cursor);
                self.rejected = false;
            }
            Key::ClearLeft => {
                self.chars.drain(..self.cursor);
                self.cursor = 0;
                self.rejected = false;
            }
            Key::DeleteWord => {
                let mut start = self.cursor;
                while start > 0 && py_space(self.chars[start - 1]) {
                    start -= 1;
                }
                while start > 0 && !py_space(self.chars[start - 1]) {
                    start -= 1;
                }
                self.chars.drain(start..self.cursor);
                self.cursor = start;
                self.rejected = false;
            }
            _ => {}
        }
        true
    }
    fn value(&self) -> String {
        self.chars
            .iter()
            .collect::<String>()
            .trim_matches(py_space)
            .to_owned()
    }
    fn visible(&self, room: usize, focused: bool) -> (String, usize) {
        let room = room.max(1);
        let mut start = if focused { self.cursor } else { 0 };
        let mut cols = 0;
        if focused {
            while start > 0 {
                let n = printable(self.chars[start - 1]).width().unwrap_or(0);
                if cols + n >= room {
                    break;
                }
                cols += n;
                start -= 1;
            }
        }
        let mut shown = String::new();
        let mut width = 0;
        for &c in &self.chars[start..] {
            let c = printable(c);
            let n = c.width().unwrap_or(0);
            if width + n >= room {
                break;
            }
            shown.push(c);
            width += n;
        }
        (shown, cols)
    }
}

struct Form {
    mode: Mode,
    fields: [Field; 3],
    focus: usize,
    error: &'static str,
}
impl Form {
    fn new(mode: Mode, account: &str) -> Result<Self, &'static str> {
        if account.chars().count() > 256 || account.chars().any(|c| c.is_control()) {
            return Err(REFUSED);
        }
        Ok(Self {
            mode,
            fields: [
                Field::new(
                    if mode == Mode::Create {
                        "AI Memory"
                    } else {
                        ""
                    },
                    mode.limit(),
                ),
                Field::new("", 256),
                Field::new(account, 256),
            ],
            focus: 0,
            error: "",
        })
    }
    fn submit(&mut self) -> Option<Fields> {
        let [value, profile, account] = self.fields.each_ref().map(Field::value);
        for (i, field) in [&value, &profile, &account].into_iter().enumerate() {
            if self.fields[i].rejected || (i == 0 && field.is_empty()) || !backend_line(field) {
                self.focus = i;
                self.error = "Тохиргооны утгаа шалгана уу.";
                return None;
            }
        }
        Some(Fields {
            mode: self.mode.wire(),
            value,
            profile,
            account,
        })
    }
    fn change(&mut self, key: Key, input: &mut impl Read) -> Result<Step, &'static str> {
        match key {
            Key::Cancel | Key::Eof | Key::Stop => return Ok(Step::Cancel),
            Key::Tab => self.focus = (self.focus + 1) % 5,
            Key::BackTab => self.focus = (self.focus + 4) % 5,
            Key::Apply if self.focus == 4 => return Ok(Step::Cancel),
            Key::Apply => {
                if let Some(fields) = self.submit() {
                    return Ok(Step::Submit(fields));
                }
            }
            Key::Paste => {
                let line = paste_first_line(input).map_err(|_| IO)?;
                if self.focus < 3 {
                    let field = &mut self.fields[self.focus];
                    let accepted = line.as_deref().is_some_and(|s| field.insert(s));
                    field.rejected = !accepted;
                    self.error = if accepted {
                        ""
                    } else {
                        "Оруулсан утга хэт урт эсвэл буруу."
                    };
                }
            }
            _ if self.focus < 3 => {
                let field = &mut self.fields[self.focus];
                field.edit(key);
                self.error = if field.rejected {
                    "Оруулсан утга хэт урт эсвэл буруу."
                } else {
                    ""
                };
            }
            _ => {}
        }
        Ok(Step::Stay)
    }
}
enum Step {
    Stay,
    Cancel,
    Submit(Fields),
}

fn exact_lines(text: &str, width: usize) -> Vec<String> {
    let mut lines = vec![String::new()];
    let mut cells = 0;
    for c in text.chars() {
        let n = c.width().unwrap_or(0);
        if cells + n > width {
            lines.push(String::new());
            cells = 0;
        }
        lines.last_mut().expect("one line").push(c);
        cells += n;
    }
    lines
}

fn row(out: &mut impl Write, text: &str, width: usize) -> io::Result<()> {
    for line in wrap(text, width) {
        write!(out, "{line}\r\n")?;
    }
    Ok(())
}

/// Use the prompt's existing raw terminal and bracket-paste guard. No nested
/// terminal ownership, subprocess, archive writer, provider or credentials.
/// None means cancellation; the caller must not run any effect for None/Err.
pub(super) fn run(
    selection: Selection,
    owner: Option<&LocalOwner>,
    account: &str,
    input: &mut impl Read,
    out: &mut impl Write,
) -> Result<Option<Request>, &'static str> {
    selection.verify(owner)?;
    let mut chosen = Mode::Create;
    let mut form: Option<Form> = None;
    let mut last_size = None;
    loop {
        let (width, height) = size()?;
        let path = selection.path.to_str().ok_or(REFUSED)?;
        let archive = format!("Архив: {path:?}");
        let lines = exact_lines(&archive, width.saturating_sub(1).max(1));
        // Do not accept submission when the selected archive cannot be shown.
        let fits = width >= 31 && height >= lines.len() + 14;
        if last_size != Some((width, height)) {
            write!(out, "\x1b[H\x1b[2J\x1b[?25l").map_err(|_| IO)?;
            if !fits {
                write!(out, "Resize terminal or Esc to cancel.").map_err(|_| IO)?;
            } else {
                row(out, "Memory | /setup", width - 1).map_err(|_| IO)?;
                for line in &lines {
                    write!(out, "{line}\r\n").map_err(|_| IO)?;
                }
                row(
                    out,
                    if selection.is_missing() {
                        "Шинэ архив · баталгаажуулсны дараа"
                    } else {
                        "Одоо байгаа архив · NotebookLM холбоогүй"
                    },
                    width - 1,
                )
                .map_err(|_| IO)?;
                if let Some(form) = form.as_ref() {
                    let labels = [
                        if form.mode == Mode::Create {
                            "Notebook-ийн нэр"
                        } else {
                            "Notebook-ийн линк эсвэл ID"
                        },
                        "Brave профайл · сонголтоор",
                        "Google имэйл · сонголтоор",
                    ];
                    // Absolute rows avoid multiline labels shifting the cursor.
                    let base = lines.len() + 5;
                    let mut cursor = None;
                    for (i, field) in form.fields.iter().enumerate() {
                        let y = base + i * 2;
                        let (shown, col) = field.visible(width - 4, form.focus == i);
                        write!(out, "\x1b[{y};1H{}\x1b[{};1H> {shown}", labels[i], y + 1)
                            .map_err(|_| IO)?;
                        if form.focus == i {
                            cursor = Some((y + 1, col + 3));
                        }
                    }
                    let submit = if form.mode == Mode::Create {
                        "Үүсгэх"
                    } else {
                        "Холбох"
                    };
                    let buttons = format!(
                        "{}{}{}  {}Буцах{}",
                        if form.focus == 3 { "[" } else { "" },
                        submit,
                        if form.focus == 3 { "]" } else { "" },
                        if form.focus == 4 { "[" } else { "" },
                        if form.focus == 4 { "]" } else { "" }
                    );
                    write!(out, "\x1b[{};1H{buttons}", base + 6).map_err(|_| IO)?;
                    // Two reserved rows fit even on a 32-column physical
                    // terminal; never let a validation message autowrap.
                    for (i, line) in wrap(form.error, width - 1).iter().take(2).enumerate() {
                        write!(out, "\x1b[{};1H{line}", base + 7 + i).map_err(|_| IO)?;
                    }
                    write!(out, "\x1b[{height};1HTab · Enter · Esc").map_err(|_| IO)?;
                    if let Some((y, x)) = cursor {
                        write!(out, "\x1b[{y};{x}H\x1b[?25h").map_err(|_| IO)?;
                    }
                } else {
                    row(
                        out,
                        if chosen == Mode::Create {
                            "> Notebook үүсгэх"
                        } else {
                            "  Notebook үүсгэх"
                        },
                        width - 1,
                    )
                    .map_err(|_| IO)?;
                    row(
                        out,
                        if chosen == Mode::Attach {
                            "> Бэлэн notebook"
                        } else {
                            "  Бэлэн notebook"
                        },
                        width - 1,
                    )
                    .map_err(|_| IO)?;
                    write!(out, "\x1b[{height};1HTab · Enter · Esc").map_err(|_| IO)?;
                }
            }
            out.flush().map_err(|_| IO)?;
            last_size = Some((width, height));
        }
        let key = read_key(input).map_err(|_| IO)?;
        if key == Key::Skip {
            continue;
        }
        last_size = None;
        if matches!(key, Key::Cancel | Key::Eof | Key::Stop) {
            return Ok(None);
        }
        if !fits {
            if key == Key::Paste {
                let _ = paste_first_line(input).map_err(|_| IO)?;
            }
            continue;
        }
        if let Some(draft) = form.as_mut() {
            match draft.change(key, input)? {
                Step::Stay => {}
                Step::Cancel => return Ok(None),
                Step::Submit(fields) => {
                    selection.verify(owner)?;
                    return Ok(Some(Request {
                        archive: selection,
                        fields,
                    }));
                }
            }
        } else {
            match key {
                Key::Tab | Key::BackTab | Key::Up | Key::Down | Key::Left | Key::Right => {
                    chosen = if chosen == Mode::Create {
                        Mode::Attach
                    } else {
                        Mode::Create
                    };
                }
                Key::Apply => form = Some(Form::new(chosen, account)?),
                Key::Paste => {
                    let _ = paste_first_line(input).map_err(|_| IO)?;
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::{Connection, params};
    #[test]
    fn wire_matches_legacy_form_and_trim_only() {
        let mut f = Form::new(Mode::Create, "synthetic@example.invalid").unwrap();
        f.fields[0] = Field::new("  Монгол нэр  ", 150);
        let fields = f.submit().unwrap();
        assert_eq!(
            serde_json::to_value(fields).unwrap(),
            serde_json::json!({
                "mode":"create", "value":"Монгол нэр", "profile":"", "account":"synthetic@example.invalid"
            })
        );
        let mut f = Form::new(Mode::Attach, "").unwrap();
        assert!(f.submit().is_none());
        f.fields[0] = Field::new("fixture-id", 512);
        f.fields[1] = Field::new("Profile  1", 256);
        assert!(f.submit().is_none());
        assert_eq!(f.focus, 1);
    }
    #[test]
    fn cancel_and_tab_do_not_submit() {
        let mut f = Form::new(Mode::Create, "").unwrap();
        let mut input = io::empty();
        assert!(matches!(
            f.change(Key::Tab, &mut input).unwrap(),
            Step::Stay
        ));
        assert_eq!(f.focus, 1);
        assert!(matches!(
            f.change(Key::Cancel, &mut input).unwrap(),
            Step::Cancel
        ));
        f.focus = 4;
        assert!(matches!(
            f.change(Key::Apply, &mut input).unwrap(),
            Step::Cancel
        ));
        assert!(!f.fields[0].insert(&"x".repeat(151)));
        assert_eq!(f.fields[0].value(), "AI Memory");
        assert!(f.submit().is_none());
        assert_eq!(exact_lines("a  b", 2).concat(), "a  b");
    }
    #[test]
    fn settings_refuse_unknown_bound_pending_and_preserve_absence() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE settings(key TEXT PRIMARY KEY,value TEXT NOT NULL)")
            .unwrap();
        for (k, v) in [
            ("receipt_key", "\"synthetic\""),
            (
                "archive_instance_id",
                "\"0123456789abcdef0123456789abcdef\"",
            ),
        ] {
            conn.execute("INSERT INTO settings VALUES(?1,?2)", params![k, v])
                .unwrap();
        }
        let tx = conn.transaction().unwrap();
        let original = settings(&tx).unwrap();
        tx.execute("INSERT INTO settings VALUES('tui_auto_sync','false')", [])
            .unwrap();
        assert!(settings(&tx).unwrap() != original);
        for (k, v) in [
            ("future_setting", "null"),
            ("notebook_id", "\"bound\""),
            ("notebook_create_pending", "{}"),
            ("storage_path", "false"),
            ("docs_web_session", "{}"),
        ] {
            tx.execute("INSERT INTO settings VALUES(?1,?2)", params![k, v])
                .unwrap();
            assert!(settings(&tx).is_err());
            tx.execute("DELETE FROM settings WHERE key=?1", [k])
                .unwrap();
        }
        tx.rollback().unwrap();
        assert_eq!(
            conn.query_row("SELECT count(*) FROM settings", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            2
        );
    }
    #[test]
    fn missing_selection_never_creates_or_adopts_an_existing_file() {
        // Private synthetic directory, no user's archive or HOME.
        let dir = std::env::temp_dir().join(format!(
            "memory-setup-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&dir).unwrap();
        let dir = dir.canonicalize().unwrap();
        let path = dir.join("archive.sqlite");
        let selected = select_archive(&path, None).unwrap();
        assert!(selected.is_missing());
        assert!(selected.verify(None).is_ok());
        assert!(!path.exists());
        fs::write(&path, b"synthetic replacement").unwrap();
        assert!(selected.verify(None).is_err());
        assert!(select_archive(&path, None).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"synthetic replacement");
        fs::remove_dir_all(dir).unwrap();
    }
}
