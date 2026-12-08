//! The local part of unconfigured NotebookLM setup. The resulting draft is
//! provider-independent. This module cannot open an archive or a network socket.

use super::{Editor, Key, readable, wrap};
use std::io::{self, Write};
use unicode_width::UnicodeWidthChar;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Mode {
    Create,
    Attach,
}

impl Mode {
    fn toggle(self) -> Self {
        match self {
            Self::Create => Self::Attach,
            Self::Attach => Self::Create,
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct Draft {
    mode: &'static str,
    value: String,
    profile: String,
    account: String,
}

pub(super) enum Outcome {
    Open,
    Cancel,
    Submit(Draft),
}

struct Form {
    mode: Mode,
    fields: [Editor; 3],
    focused: usize,
    selected_all: bool,
    invalid: bool,
}

impl Form {
    fn new(mode: Mode) -> Self {
        let mut value = Editor::default();
        if mode == Mode::Create {
            value.insert("AI Memory".chars());
        }
        Self {
            mode,
            fields: [value, Editor::default(), Editor::default()],
            focused: 0,
            selected_all: true,
            invalid: false,
        }
    }

    fn submit(&mut self) -> Outcome {
        let [value, profile, account] = self.fields.each_ref().map(|field| {
            let value: String = field.draft.iter().collect();
            value.trim().to_owned()
        });
        if value.is_empty() {
            self.invalid = true;
            self.focused = 0;
            self.selected_all = true;
            return Outcome::Open;
        }
        Outcome::Submit(Draft {
            mode: match self.mode {
                Mode::Create => "create",
                Mode::Attach => "attach",
            },
            value,
            profile,
            account,
        })
    }

    fn key(&mut self, key: Key, pasted: Option<&str>) -> Outcome {
        match key {
            Key::Cancel | Key::Stop => return Outcome::Cancel,
            Key::Apply if self.focused == 4 => return Outcome::Cancel,
            Key::Apply => return self.submit(),
            Key::Tab | Key::BackTab => {
                self.focused = (self.focused + if key == Key::Tab { 1 } else { 4 }) % 5;
                self.selected_all = true;
            }
            _ if self.focused >= self.fields.len() => {}
            _ => {
                let field = &mut self.fields[self.focused];
                let max: usize = match (self.focused, self.mode) {
                    (0, Mode::Attach) => 512,
                    (0, Mode::Create) => 150,
                    _ => 256,
                };
                let len = field.draft.len();
                let mut changed = false;
                let selected = self.selected_all;
                let used = if selected { 0 } else { len };
                let inserted = match key {
                    Key::Text(ch) if !ch.is_control() => Some(ch.to_string()),
                    Key::Paste => {
                        pasted.map(|text| text.chars().filter(|ch| !ch.is_control()).collect())
                    }
                    _ => None,
                };
                if let Some(text) = inserted {
                    if text.chars().count() <= max.saturating_sub(used) {
                        if selected {
                            field.cancel();
                        }
                        field.insert(text.chars());
                        self.selected_all = false;
                        changed = true;
                    }
                } else {
                    match key {
                        Key::Left | Key::Start if selected => field.cursor = 0,
                        Key::Right | Key::End if selected => field.cursor = len,
                        Key::Left => field.cursor = field.cursor.saturating_sub(1),
                        Key::Right => field.cursor = (field.cursor + 1).min(len),
                        Key::Start => field.cursor = 0,
                        Key::End => field.cursor = len,
                        Key::Delete
                        | Key::Eof
                        | Key::Backspace
                        | Key::ClearLeft
                        | Key::DeleteWord
                            if selected =>
                        {
                            field.cancel();
                            changed = len != 0;
                        }
                        Key::Delete | Key::Eof if field.cursor < len => {
                            field.draft.remove(field.cursor);
                            changed = true;
                        }
                        Key::Backspace if field.cursor > 0 => {
                            field.cursor -= 1;
                            field.draft.remove(field.cursor);
                            changed = true;
                        }
                        Key::DeleteWord => {
                            field.delete_word();
                            changed = field.draft.len() != len;
                        }
                        Key::ClearLeft => {
                            field.draft.drain(..field.cursor);
                            field.cursor = 0;
                            changed = field.draft.len() != len;
                        }
                        _ => return Outcome::Open,
                    }
                    self.selected_all = false;
                }
                if self.focused == 0 && changed {
                    self.invalid = false;
                }
            }
        }
        Outcome::Open
    }

    fn paint(&self, out: &mut impl Write, width: usize, height: usize) -> io::Result<()> {
        let (heading, value_label, submit) = match self.mode {
            Mode::Create => ("Notebook үүсгэх", "Notebook-ийн нэр", "Үүсгэх"),
            Mode::Attach => (
                "Бэлэн notebook холбох",
                "Notebook-ийн линк эсвэл ID",
                "Холбох",
            ),
        };
        writeln!(out, "{heading}\r")?;
        let labels = [
            value_label,
            "Brave профайл · сонголтоор",
            "Google имэйл · сонголтоор",
        ];
        for (i, label) in labels.iter().enumerate() {
            write!(out, "\x1b[{};1H{label}", 3 + i * 2)?;
            if self.focused != i {
                let mut columns = 0;
                let text: String = self.fields[i]
                    .draft
                    .iter()
                    .map(|ch| readable(*ch))
                    .take_while(|ch| {
                        columns += ch.width().unwrap_or(0);
                        columns < width.saturating_sub(3)
                    })
                    .collect();
                write!(out, "\x1b[{};1H  {text}", 4 + i * 2)?;
            }
        }
        if self.invalid {
            write!(out, "\x1b[9;1HТалбарыг бөглөнө үү.")?;
        }
        let (submit, cancel): (String, String) = match self.focused {
            3 => (format!("[{submit}]"), "Буцах".into()),
            4 => (submit.into(), "[Буцах]".into()),
            _ => (submit.into(), "Буцах".into()),
        };
        write!(
            out,
            "\x1b[{};1H{submit} · {cancel}\x1b[{height};1HTab · Enter · Esc",
            height - 1
        )?;
        if let Some(field) = self.fields.get(self.focused) {
            field.paint(out, width, 4 + self.focused * 2)?;
        }
        Ok(())
    }
}

pub(super) struct Dialog {
    choice: Mode,
    form: Option<Form>,
}

impl Dialog {
    pub(super) fn new() -> Self {
        Self {
            choice: Mode::Create,
            form: None,
        }
    }

    pub(super) fn key(&mut self, key: Key, pasted: Option<&str>) -> Outcome {
        if let Some(form) = &mut self.form {
            return form.key(key, pasted);
        }
        match key {
            Key::Cancel | Key::Stop => return Outcome::Cancel,
            Key::Apply => self.form = Some(Form::new(self.choice)),
            Key::Tab | Key::BackTab | Key::Up | Key::Down | Key::Left | Key::Right => {
                self.choice = self.choice.toggle();
            }
            _ => {}
        }
        Outcome::Open
    }

    pub(super) fn paint(
        &self,
        out: &mut impl Write,
        width: usize,
        height: usize,
    ) -> io::Result<()> {
        out.write_all(b"\x1b[H\x1b[2J\x1b[?25l")?;
        if width < 32 || height < 12 {
            out.write_all(b"Resize or Esc to return.")?;
        } else if let Some(form) = &self.form {
            form.paint(out, width, height)?;
        } else {
            writeln!(out, "Холболт\r")?;
            for line in wrap("NotebookLM тохируулаагүй.", width) {
                writeln!(out, "{line}\r")?;
            }
            let (create, attach) = match self.choice {
                Mode::Create => ("[Notebook үүсгэх]", "Бэлэн notebook"),
                Mode::Attach => ("Notebook үүсгэх", "[Бэлэн notebook]"),
            };
            write!(
                out,
                "\x1b[5;1H{create}\x1b[6;1H{attach}\x1b[{height};1HTab · Enter · Esc"
            )?;
        }
        out.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notebook_form_has_textual_defaults_validation_and_trimmed_draft() {
        let mut create = Dialog::new();
        assert!(matches!(create.key(Key::Apply, None), Outcome::Open));
        match create.key(Key::Apply, None) {
            Outcome::Submit(draft) => assert_eq!(
                draft,
                Draft {
                    mode: "create",
                    value: "AI Memory".into(),
                    profile: "".into(),
                    account: "".into()
                }
            ),
            _ => panic!("Expected a typed setup draft."),
        }
        let mut attach = Dialog::new();
        attach.key(Key::Tab, None);
        attach.key(Key::Apply, None);
        assert!(matches!(attach.key(Key::Apply, None), Outcome::Open));
        assert!(attach.form.as_ref().unwrap().invalid);
        for text in ["  abc-def  ", " Profile 2 ", " user@example.invalid "] {
            attach.key(Key::Paste, Some(text));
            attach.key(Key::Tab, None);
        }
        match attach.key(Key::Apply, None) {
            Outcome::Submit(draft) => assert_eq!(
                draft,
                Draft {
                    mode: "attach",
                    value: "abc-def".into(),
                    profile: "Profile 2".into(),
                    account: "user@example.invalid".into()
                }
            ),
            _ => panic!("Expected a valid draft, not a provider effect."),
        }
        assert!(matches!(attach.key(Key::Cancel, None), Outcome::Cancel));
    }
}
