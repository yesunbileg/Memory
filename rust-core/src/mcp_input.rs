//! Experimental input validator for normalized Memory MCP tool calls.
//! No stdio protocol, retrieval, logging or provider calls are involved.
use serde_json::Value;

pub const QUESTION_LIMIT: usize = 4_000;
// Python gateway.py's GOALS_QUESTION uses 652 code points for framing.
// Keep this synchronized with the published MCP input schema.
pub const GOALS_TOPIC_LIMIT: usize = QUESTION_LIMIT - 652;

/// Validated input borrows the original text; avoid Debug/Display for it.
pub enum Request<'a> {
    Status,
    Ask(&'a str),
    Goals(&'a str),
}

#[derive(Debug, PartialEq, Eq)]
pub struct ValidationError {
    pub code: &'static str,
    pub message: &'static str,
}

fn error(code: &'static str, message: &'static str) -> ValidationError {
    ValidationError { code, message }
}

/// Check the current tool-input contract without echoing any submitted values.
/// The request must already have been decoded; non-object arguments fail closed.
pub fn validate<'a>(tool: &str, arguments: &'a Value) -> Result<Request<'a>, ValidationError> {
    match tool {
        "memory_status" if arguments.as_object().is_some_and(|args| args.is_empty()) => {
            Ok(Request::Status)
        }
        "memory_status" => Err(error(
            "invalid_arguments",
            "memory_status takes no arguments.",
        )),
        "memory_ask" => single_value(arguments, "question")
            .map(Request::Ask)
            .ok_or_else(|| {
                error(
                    "invalid_question",
                    "Provide a question of 1 to 4000 characters.",
                )
            }),
        "memory_ask_all_goals_requirements" => {
            let topic = single_value(arguments, "topic").ok_or_else(|| {
                error(
                    "invalid_question",
                    "Provide a topic of 1 to 4000 characters.",
                )
            })?;
            if topic.chars().take(GOALS_TOPIC_LIMIT + 1).count() > GOALS_TOPIC_LIMIT {
                return Err(error(
                    "invalid_question",
                    "Topic is too long for the retrieval question.",
                ));
            }
            Ok(Request::Goals(topic))
        }
        _ => Err(error("unknown_tool", "Unknown memory tool.")),
    }
}

fn single_value<'a>(arguments: &'a Value, key: &str) -> Option<&'a str> {
    let args = arguments.as_object().filter(|args| args.len() == 1)?;
    let text = args.get(key)?.as_str()?;
    if text.chars().take(QUESTION_LIMIT + 1).count() > QUESTION_LIMIT {
        return None;
    }
    // Python str.strip treats four information separators as whitespace too.
    if text
        .chars()
        .any(|ch| !(ch.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&ch)))
    {
        Some(text)
    } else {
        None
    }
}
