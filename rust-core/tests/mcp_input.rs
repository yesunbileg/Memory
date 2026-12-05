use memory_rust_catalog::mcp_input::{Request, validate};
use serde_json::json;

fn assert_error(name: &str, args: &serde_json::Value, expected: (&str, &str)) {
    let Err(error) = validate(name, args) else {
        panic!("bad synthetic input was accepted")
    };
    assert_eq!((error.code, error.message), expected);
}

#[test]
fn admitted_requests_preserve_unicode_and_surrounding_whitespace() {
    assert!(matches!(
        validate("memory_status", &json!({})),
        Ok(Request::Status)
    ));
    let ask = json!({"question": "  Монгол 😀?  "});
    assert!(matches!(
        validate("memory_ask", &ask),
        Ok(Request::Ask("  Монгол 😀?  "))
    ));
    let goals = json!({"topic": " Төслийн зорилго "});
    assert!(matches!(
        validate("memory_ask_all_goals_requirements", &goals),
        Ok(Request::Goals(" Төслийн зорилго "))
    ));
}

#[test]
fn errors_have_existing_safe_messages_and_never_echo_private_fields() {
    let ask = (
        "invalid_question",
        "Provide a question of 1 to 4000 characters.",
    );
    for args in [
        json!({}),
        json!({"question":true}),
        json!({"question":"\u{1c}\u{3000} "}),
        json!({"question":"sample","SYNTHETIC_PRIVATE":"hidden"}),
        json!({"question":{"SYNTHETIC_PRIVATE":true}}),
        json!(null),
    ] {
        assert_error("memory_ask", &args, ask);
    }
    assert_error(
        "memory_status",
        &json!({"SYNTHETIC_PRIVATE":1}),
        ("invalid_arguments", "memory_status takes no arguments."),
    );
    assert_error(
        "not_a_tool",
        &json!({}),
        ("unknown_tool", "Unknown memory tool."),
    );
    assert_error(
        "memory_ask_all_goals_requirements",
        &json!({"topic":false}),
        (
            "invalid_question",
            "Provide a topic of 1 to 4000 characters.",
        ),
    );
}

#[test]
fn full_unicode_codepoint_and_bookkeeping_limits_match_python() {
    let question = json!({"question":"😀".repeat(4000)});
    assert!(matches!(
        validate("memory_ask", &question),
        Ok(Request::Ask(_))
    ));
    let too_big = json!({"question":"😀".repeat(4001)});
    assert_error(
        "memory_ask",
        &too_big,
        (
            "invalid_question",
            "Provide a question of 1 to 4000 characters.",
        ),
    );
    let topic = json!({"topic":"Ө".repeat(3348)});
    assert!(matches!(
        validate("memory_ask_all_goals_requirements", &topic),
        Ok(Request::Goals(_))
    ));
    let too_big = json!({"topic":"Ө".repeat(3349)});
    assert_error(
        "memory_ask_all_goals_requirements",
        &too_big,
        (
            "invalid_question",
            "Topic is too long for the retrieval question.",
        ),
    );
}
