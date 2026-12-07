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

// Return only source indices, never copies of visible or hidden text. Python
// retains the exact timestamp rounding, IDs and alias reconciliation.
fn part_groups(value: &Value) -> Result<Value, &'static str> {
    let messages = value.as_array().ok_or("invalid_messages")?;
    let mut plans = Vec::with_capacity(messages.len());
    for message in messages {
        let mut groups: Vec<(&str, Vec<usize>)> = Vec::new();
        let progress =
            message.pointer("/metadata/kind").and_then(Value::as_str) == Some("progress");
        if let Some(parts) = message.get("parts").and_then(Value::as_array) {
            for (index, part) in parts.iter().enumerate() {
                if !part
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
                    || part.get("visibility").and_then(Value::as_str) == Some("hidden")
                    || part.get("synthetic").and_then(Value::as_bool) == Some(true)
                    || part.get("ignored").and_then(Value::as_bool) == Some(true)
                {
                    continue;
                }
                let kind = match part.get("type").and_then(Value::as_str) {
                    Some("text") if progress => "progress",
                    Some("text") => "text",
                    Some("thinking")
                        if part.get("visibility").and_then(Value::as_str) == Some("ui") =>
                    {
                        "thinking_summary"
                    }
                    _ => continue,
                };
                if let Some((previous, indices)) = groups.last_mut() {
                    if *previous == kind {
                        indices.push(index);
                        continue;
                    }
                }
                groups.push((kind, vec![index]));
            }
        }
        plans.push(groups);
    }
    Ok(json!(plans))
}

// The v2 wire carries only enum markers and booleans, never source text,
// identities, timestamps, or arbitrary metadata. A null row is not a message.
type ProjectedPart = (Option<String>, Option<String>, bool, bool, bool);
type ProjectedMessage = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    bool,
    Option<Vec<Option<ProjectedPart>>>,
);

fn visible_plans(value: Value) -> Result<Value, &'static str> {
    let messages: Vec<Option<ProjectedMessage>> =
        serde_json::from_value(value).map_err(|_| "invalid_messages")?;
    let mut plans = Vec::with_capacity(messages.len());
    for message in messages {
        let Some((role, visibility, source, channel, kind, has_content, parts)) = message else {
            plans.push(Value::Null);
            continue;
        };
        if !matches!(role.as_deref(), Some("user" | "assistant"))
            || visibility.as_deref() == Some("hidden")
            || source.as_deref() == Some("response_item.agent_message")
            || matches!(
                channel.as_deref(),
                Some("analysis" | "justify" | "confidence")
            )
        {
            plans.push(Value::Null);
            continue;
        }
        let mut groups: Vec<(&str, Vec<usize>)> = Vec::new();
        let mut content_kind = None;
        if let Some(parts) = parts.filter(|parts| !parts.is_empty()) {
            for (index, part) in parts.iter().enumerate() {
                let Some((part_type, part_visibility, has_text, synthetic, ignored)) = part else {
                    continue;
                };
                if !*has_text
                    || *synthetic
                    || *ignored
                    || part_visibility.as_deref() == Some("hidden")
                {
                    continue;
                }
                let part_kind = match part_type.as_deref() {
                    Some("text") if kind.as_deref() == Some("progress") => "progress",
                    Some("text") => "text",
                    Some("thinking") if part_visibility.as_deref() == Some("ui") => {
                        "thinking_summary"
                    }
                    _ => continue,
                };
                if let Some((previous, indices)) = groups.last_mut() {
                    if *previous == part_kind {
                        indices.push(index);
                        continue;
                    }
                }
                groups.push((part_kind, vec![index]));
            }
        } else if has_content {
            content_kind = match kind.as_deref() {
                Some("text") => Some("text"),
                Some("progress") => Some("progress"),
                Some("thinking_summary") if visibility.as_deref() == Some("ui") => {
                    Some("thinking_summary")
                }
                _ => None,
            };
        }
        // An admitted message with no groups is distinct from a skipped message:
        // it still consumes its source identity occurrence in the Python caller.
        plans.push(json!([groups, content_kind]));
    }
    Ok(json!(plans))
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
    let multipart = verb == "--part-groups" && platform == "v1";
    let visibility = verb == "--visible-plans" && platform == "v2";
    if verb != "--hook-route" && !multipart && !visibility {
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
            .and_then(|event| {
                if visibility {
                    visible_plans(event)
                } else if multipart {
                    part_groups(&event)
                } else {
                    route(platform, &event)
                }
            })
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
    fn visibility_plan_distinguishes_skipped_and_empty() {
        let input = json!([
            ["assistant", null, null, "analysis", "text", true, null],
            ["user", null, null, null, "text", true, []],
            [
                "assistant",
                null,
                null,
                null,
                "text",
                true,
                [["thinking", null, true, false, false]]
            ],
            [
                "assistant",
                "ui",
                null,
                null,
                "thinking_summary",
                true,
                null
            ],
            [
                "assistant",
                null,
                null,
                null,
                "progress",
                false,
                [
                    ["text", null, true, false, false],
                    null,
                    ["text", null, true, false, false],
                    ["thinking", "ui", true, false, false]
                ]
            ],
            null
        ]);
        assert_eq!(
            visible_plans(input),
            Ok(json!([
                null,
                [[], "text"],
                [[], null],
                [[], "thinking_summary"],
                [[["progress", [0, 2]], ["thinking_summary", [3]]], null],
                null
            ]))
        );
        assert_eq!(visible_plans(json!([["user"]])), Err("invalid_messages"));
    }

    #[test]
    fn multipart_indices_preserve_order_and_visibility() {
        let input = json!([{"metadata":{"kind":"progress"}, "parts":[
            {"type":"text","text":"Монгол"},
            {"type":"thinking","text":"private"},
            {"type":"text","text":"🌱"},
            {"type":"thinking","visibility":"ui","text":"summary"},
            {"type":"text","text":"ignored","ignored":true},
            {"type":"text","text":"end"}
        ]}, {"content":"fallback"}]);
        assert_eq!(
            part_groups(&input),
            Ok(json!([
                [
                    ["progress", [0, 2]],
                    ["thinking_summary", [3]],
                    ["progress", [5]]
                ],
                []
            ]))
        );
        assert_eq!(part_groups(&json!({})), Err("invalid_messages"));
    }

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
