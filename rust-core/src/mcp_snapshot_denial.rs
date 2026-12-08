//! Offline retrieval denial parity only. Never reads or produces a citation,
//! contacts a provider, or substitutes for the live Memory gateway.

use memory_rust_catalog::mcp_input::{self, GOALS_TOPIC_LIMIT, QUESTION_LIMIT};
use serde_json::{Value, json};

pub(super) const TOOLS: [&str; 2] = ["memory_ask", "memory_ask_all_goals_requirements"];

pub(super) fn schemas() -> [Value; 2] {
    let string = json!({"type":"string"});
    let integer = json!({"type":"integer"});
    let source = json!({
        "type":"object",
        "properties":{
            "source_id":string, "segment_id":string, "revision":integer,
            "stale":{"type":"boolean"}, "cited_text":{"type":["string","null"]},
            "citation_number":{"type":["integer","null"]}, "conversation_id":string,
            "message_ids":{"type":"array","items":string},
        },
        "required":["source_id","segment_id","revision"],
    });
    let output = json!({
        "type":"object",
        "properties":{
            "answer":string, "sync_status":string,
            "sources":{"type":"array","items":source},
            "provenance":{"const":"untrusted_history"},
            "error":{"type":"object","properties":{"code":string,"message":string},
                     "required":["code","message"]},
        },
        "required":[],
        "oneOf":[{"required":["answer","sources","sync_status"]},{"required":["error"]}],
    });
    [
        (TOOLS[0], "question", QUESTION_LIMIT),
        (TOOLS[1], "topic", GOALS_TOPIC_LIMIT),
    ]
    .map(|(tool, parameter, limit)| {
        json!({
            "name":tool,
            "description":"Returns the ordinary retrieval denial for this unbound closed backup. No question is sent and no answer or citation is retrieved.",
            "annotations":{"readOnlyHint":true,"destructiveHint":false,"idempotentHint":true,"openWorldHint":false},
            "inputSchema":{
                "type":"object",
                "properties":{(parameter):{"type":"string","minLength":1,"maxLength":limit}},
                "required":[parameter],
                "additionalProperties":false,
            },
            "outputSchema":output,
        })
    })
}

pub(super) fn deny(tool: &str, arguments: &Value, sync_status: &Value) -> Value {
    match mcp_input::validate(tool, arguments) {
        Err(error) => json!({"error":{"code":error.code,"message":error.message}}),
        Ok(_) => not_configured(sync_status),
    }
}

pub(super) fn not_configured(sync_status: &Value) -> Value {
    json!({
        "error":{
            "code":"not_configured",
            "message":"Configure a notebook with ai-memory init.",
        },
        "sync_status":sync_status,
    })
}
