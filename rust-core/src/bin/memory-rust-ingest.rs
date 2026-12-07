#![forbid(unsafe_code)]

//! Private, side-effect-free lifecycle hook routing. Source selection, collection
//! and archive transactions remain with their existing owners.
use serde_json::{Value, json};
use std::{
    io::{self, Read, Write},
    process::ExitCode,
};

const LIMIT: u64 = 16 * 1024 * 1024;

fn route(platform: &str, event: &Value) -> Result<Value, &'static str> {
    let event = event.as_object().ok_or("invalid_event")?;
    let id = event
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|id| (1..=512).contains(&id.chars().count()))
        .ok_or("invalid_session")?;
    match platform {
        "codex" => {
            if event.get("hook_event_name").and_then(Value::as_str) != Some("Stop") {
                return Err("invalid_stop");
            }
            let transcript = event.get("transcript_path").ok_or("invalid_stop")?;
            if !transcript.is_null() && !transcript.is_string() {
                return Err("invalid_transcript");
            }
            Ok(json!({"session_id": id, "transcript_path": transcript}))
        }
        "opencode" if event.get("event").and_then(Value::as_str) == Some("session.idle") => {
            Ok(json!({"session_id": id}))
        }
        _ => Err("invalid_idle"),
    }
}

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.len() == 1 && args[0] == "--hook-route-protocol" {
        println!("memory-rust-hook-route-v1");
        return ExitCode::SUCCESS;
    }
    let [verb, platform] = args.as_slice() else {
        return ExitCode::from(2);
    };
    if verb != "--hook-route" {
        return ExitCode::from(2);
    }
    let Some(platform) = platform.to_str() else {
        return ExitCode::from(2);
    };
    let mut input = Vec::new();
    let result = if io::stdin()
        .lock()
        .take(LIMIT + 1)
        .read_to_end(&mut input)
        .is_err()
    {
        Err("invalid_event")
    } else if input.len() as u64 > LIMIT {
        Err("event_too_large")
    } else {
        serde_json::from_slice::<Value>(&input)
            .map_err(|_| "invalid_event")
            .and_then(|event| route(platform, &event))
    };
    let response = match result {
        Ok(value) => json!({"version": 1, "route": value}),
        Err(code) => json!({"version": 1, "error": code}),
    };
    if writeln!(io::stdout().lock(), "{response}").is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_routing_fields_leave_the_event() {
        let event = json!({"session_id":"Монгол🌱", "hook_event_name":"Stop",
            "transcript_path":"/tmp/é.jsonl", "last_assistant_message":"private"});
        assert_eq!(
            route("codex", &event),
            Ok(json!({"session_id":"Монгол🌱",
            "transcript_path":"/tmp/é.jsonl"}))
        );
        assert_eq!(route("opencode", &event), Err("invalid_idle"));
    }

    #[test]
    fn ephemeral_and_invalid_events() {
        let mut event = json!({"session_id":"🌱".repeat(512), "hook_event_name":"Stop",
            "transcript_path":null});
        assert!(route("codex", &event).is_ok());
        event["session_id"] = json!("🌱".repeat(513));
        assert_eq!(route("codex", &event), Err("invalid_session"));
        assert_eq!(route("codex", &json!([])), Err("invalid_event"));
        assert_eq!(
            route("codex", &json!({"session_id":"s","hook_event_name":"Stop"})),
            Err("invalid_stop")
        );
    }
}
