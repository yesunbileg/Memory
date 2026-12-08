//! Offline NotebookLM input and label utility. It does not perform authentication
//! or transport and does not open a database, file or network connection.

#[path = "../notebooklm/mod.rs"]
mod notebooklm;

use notebooklm::notebook_setup::parse_notebook_id;
use notebooklm::source_names::{docs_name, markdown_name};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::{self, Read, Write};

const MAX_REQUEST: u64 = 64 * 1024;

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Command {
    ParseNotebookId {
        value: String,
    },
    DocsName {
        segment_id: String,
        part: i64,
    },
    MarkdownName {
        segment_id: String,
        cold_markdown: bool,
    },
}

fn dispatch(input: &[u8]) -> Result<Value, &'static str> {
    if input.len() as u64 > MAX_REQUEST {
        return Err("invalid request");
    }
    match serde_json::from_slice::<Command>(input).map_err(|_| "invalid request")? {
        Command::ParseNotebookId { value } => parse_notebook_id(&value)
            .map(|id| json!({"notebook_id":id}))
            .ok_or("invalid_notebook"),
        Command::DocsName { segment_id, part } => docs_name(&segment_id, part)
            .map(|title| json!({"title":title}))
            .ok_or("invalid segment ID"),
        Command::MarkdownName {
            segment_id,
            cold_markdown,
        } => markdown_name(&segment_id, cold_markdown)
            .map(|title| json!({"title":title}))
            .ok_or("invalid segment ID"),
    }
}

fn main() -> std::process::ExitCode {
    use std::process::ExitCode;
    match std::env::args_os().skip(1).collect::<Vec<_>>().as_slice() {
        [flag] if flag == "--notebooklm-protocol" => {
            return if writeln!(io::stdout().lock(), "memory-rust-notebooklm-v1").is_ok() {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(2)
            };
        }
        [] => {}
        _ => return ExitCode::from(2),
    }
    let mut input = Vec::new();
    if io::stdin()
        .take(MAX_REQUEST + 1)
        .read_to_end(&mut input)
        .is_err()
    {
        return ExitCode::from(2);
    }
    match dispatch(&input) {
        Ok(value) => {
            if writeln!(io::stdout().lock(), "{value}").is_ok() {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(2)
            }
        }
        Err(message) => {
            let _ = writeln!(io::stderr().lock(), "{message}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_legacy_write_or_transport_command_and_strict_json() {
        for input in [
            br#"{"kind":"prepare_connection","workspace_dir":"/tmp","port":1,"write_config":true}"#.as_slice(),
            br#"{"kind":"check_receiver","port":123,"token":"synthetic","db_path":"archive.sqlite"}"#,
            br#"{"kind":"markdown_name","db_path":"archive.sqlite","segment_id":"SEG-001","cold_markdown":true}"#,
            br#"{"kind":"parse_notebook_id","value":"foo","value":"bar"}"#,
        ] {
            assert_eq!(dispatch(input), Err("invalid request"));
        }
    }

    #[test]
    fn preserves_output_and_caps_input() {
        assert_eq!(
            dispatch(br#"{"kind":"parse_notebook_id","value":"HTTPS://NotebookLM.Google.COM/notebook/xyz?pli=1#tab"}"#),
            Ok(json!({"notebook_id":"xyz"}))
        );
        assert_eq!(
            dispatch(br#"{"kind":"markdown_name","segment_id":"SEG-001","cold_markdown":true}"#),
            Ok(json!({"title":"Архив 001 · 30+ хоног"}))
        );
        assert_eq!(
            dispatch(&vec![b' '; MAX_REQUEST as usize + 1]),
            Err("invalid request")
        );
    }
}
