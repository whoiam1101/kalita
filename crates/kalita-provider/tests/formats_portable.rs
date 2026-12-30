/*!
 * Integration tests for `DEFAULT_SYSTEM_PROMPT`, `bash_tool_schema()`,
 * `format_by_name()`, `FormatWire` delegation, provider-artifact stripping,
 * all 6 cross-format `portable()` conversion pairs, round-trip fidelity,
 * and portable edge cases.
 */
use kalita_core::{Call, Json, RunStatus, Wire};
use kalita_provider::{
    AnthropicFormat, BASH_TOOL_NAME, ChatFormat, DEFAULT_SYSTEM_PROMPT, Format, FormatWire,
    ResponsesFormat, bash_tool_schema, format_by_name,
};
use serde_json::json;

#[test]
fn default_system_prompt_is_concise_and_covers_runtime_contract() {
    let words = DEFAULT_SYSTEM_PROMPT.split_whitespace().count();
    assert!(
        (150..=230).contains(&words),
        "expected DEFAULT_SYSTEM_PROMPT word count in 150..=230, got {words}"
    );
    for needle in [
        "bash",
        "timeout_s",
        "label",
        "$HOME",
        "$KALITA_WORK",
        "$KALITA_WORK/out",
        "$KALITA_WORK/transcript.json",
        "auto",
    ] {
        assert!(
            DEFAULT_SYSTEM_PROMPT.contains(needle),
            "DEFAULT_SYSTEM_PROMPT missing '{needle}'"
        );
    }
}

#[test]
fn bash_tool_schema_matches_canonical_contract() {
    let schema = bash_tool_schema();
    assert_eq!(schema["name"], BASH_TOOL_NAME);
    assert_eq!(
        schema["description"],
        "Run a shell command in a fresh bash process in the project root."
    );
    assert_eq!(schema["parameters"]["type"], "object");
    assert_eq!(schema["parameters"]["required"], json!(["command"]));
    assert_eq!(schema["parameters"]["additionalProperties"], false);
    assert_eq!(
        schema["parameters"]["properties"]["command"]["type"],
        "string"
    );
    assert_eq!(
        schema["parameters"]["properties"]["timeout_s"]["type"],
        "integer"
    );
    assert_eq!(
        schema["parameters"]["properties"]["timeout_s"]["minimum"],
        1
    );
    assert_eq!(
        schema["parameters"]["properties"]["label"]["type"],
        "string"
    );
}

#[test]
fn format_by_name_and_format_wire_delegation_work() {
    assert!(format_by_name("unknown").is_none());
    let call = Call {
        id: "c1".to_owned(),
        command: Ok("true".to_owned()),
        timeout_s: None,
        label: None,
    };
    for name in ["anthropic", "responses", "chat"] {
        let arc = format_by_name(name).unwrap();
        assert_eq!(arc.name(), name);
        let wire = FormatWire::new(arc);
        assert_eq!(wire.name(), name);
        assert_eq!(wire.inner().name(), name);
        assert!(format!("{wire:?}").contains(name));
        assert_eq!(Wire::note(&wire, "hello"), wire.user("hello"));
        assert!(!Wire::result(&wire, &call, RunStatus::Ok, "ok").is_null());
    }
}

fn rich_anthropic_context() -> Vec<Json> {
    vec![
        json!({
            "role": "user",
            "content": [{ "type": "text", "text": "list project files", "cache_control": { "type": "ephemeral" } }]
        }),
        json!({
            "role": "assistant",
            "content": [
                { "type": "thinking", "thinking": "secret chain", "signature": "sig_1" },
                { "type": "redacted_thinking", "data": "opaque==" },
                { "type": "text", "text": "Checking workspace." },
                { "type": "tool_use", "id": "call_1", "name": "bash", "input": { "command": "ls", "timeout_s": 10 } }
            ]
        }),
        json!({
            "role": "user",
            "content": [{ "type": "tool_result", "tool_use_id": "call_1", "content": "Cargo.toml\nsrc", "is_error": false, "cache_control": { "type": "ephemeral" } }]
        }),
        json!({ "role": "assistant", "content": [{ "type": "text", "text": "Found Cargo.toml and src." }] }),
    ]
}

fn rich_responses_context() -> Vec<Json> {
    vec![
        json!({ "id": "msg_u1", "type": "message", "role": "user", "status": "completed", "content": [{ "type": "input_text", "text": "list project files" }] }),
        json!({ "id": "rs_1", "type": "reasoning", "summary": [{ "type": "summary_text", "text": "internal" }], "encrypted_content": "enc_123" }),
        json!({ "id": "msg_a1", "type": "message", "role": "assistant", "status": "completed", "content": [{ "type": "output_text", "text": "Checking workspace." }] }),
        json!({ "id": "fc_1", "type": "function_call", "status": "completed", "call_id": "call_1", "name": "bash", "arguments": "{\"command\":\"ls\",\"timeout_s\":10}" }),
        json!({ "type": "function_call_output", "call_id": "call_1", "output": "Cargo.toml\nsrc" }),
        json!({ "id": "msg_a2", "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": "Found Cargo.toml and src." }] }),
    ]
}

fn rich_chat_context() -> Vec<Json> {
    vec![
        json!({ "role": "user", "content": "list project files" }),
        json!({
            "role": "assistant",
            "content": "Checking workspace.",
            "reasoning_content": "private thoughts",
            "tool_calls": [{ "id": "call_1", "type": "function", "function": { "name": "bash", "arguments": "{\"command\":\"ls\",\"timeout_s\":10}" } }]
        }),
        json!({ "role": "tool", "tool_call_id": "call_1", "content": "Cargo.toml\nsrc" }),
        json!({ "role": "assistant", "content": "Found Cargo.toml and src." }),
    ]
}

fn assert_no_provider_artifacts(items: &[Json]) {
    let Ok(serialized) = serde_json::to_string(items) else {
        panic!("failed to serialize portable items");
    };
    for forbidden in [
        "\"thinking\"",
        "\"redacted_thinking\"",
        "\"signature\"",
        "\"reasoning\"",
        "\"reasoning_content\"",
        "\"cache_control\"",
        "\"encrypted_content\"",
        "\"msg_u1\"",
        "\"fc_1\"",
    ] {
        assert!(
            !serialized.contains(forbidden),
            "portable output leaked artifact {forbidden}: {serialized}"
        );
    }
}

#[test]
fn portable_strips_artifacts_and_converts_all_six_pairs_with_round_trip() {
    let ant = rich_anthropic_context();
    let resp = rich_responses_context();
    let chat = rich_chat_context();

    let clean_ant = AnthropicFormat.portable(&ant);
    let clean_resp = ResponsesFormat.portable(&resp);
    let clean_chat = ChatFormat.portable(&chat);
    assert_no_provider_artifacts(&clean_ant);
    assert_no_provider_artifacts(&clean_resp);
    assert_no_provider_artifacts(&clean_chat);

    assert_eq!(ResponsesFormat.portable(&ant), clean_resp);
    assert_eq!(ChatFormat.portable(&ant), clean_chat);
    assert_eq!(AnthropicFormat.portable(&resp), clean_ant);
    assert_eq!(ChatFormat.portable(&resp), clean_chat);
    assert_eq!(AnthropicFormat.portable(&chat), clean_ant);
    assert_eq!(ResponsesFormat.portable(&chat), clean_resp);

    let cycled = AnthropicFormat.portable(&ChatFormat.portable(&ResponsesFormat.portable(&ant)));
    assert_eq!(cycled, clean_ant);
}

#[test]
fn portable_handles_mixed_users_refusals_tool_only_errors_and_degraded_items() {
    // Empty and degraded/unknown inputs produce empty output without panicking.
    assert_eq!(AnthropicFormat.portable(&[]), Vec::<Json>::new());
    let degraded = vec![
        json!(null),
        json!(42),
        json!({ "role": "user", "content": "" }),
        json!({ "role": "system", "content": "ignored" }),
        json!({ "role": "assistant", "content": [{ "type": "thinking", "thinking": "only thought" }] }),
        json!({ "type": "reasoning", "summary": [] }),
    ];
    for fmt in [
        &AnthropicFormat as &dyn Format,
        &ResponsesFormat,
        &ChatFormat,
    ] {
        let once = fmt.portable(&degraded);
        assert_eq!(once, Vec::<Json>::new());
        assert_eq!(fmt.portable(&once), once);
    }

    // Coalesced Anthropic user mixing tool_result (with array content & is_error: true) + text.
    let mixed = vec![json!({
        "role": "user",
        "content": [
            { "type": "text", "text": "before" },
            { "type": "tool_result", "tool_use_id": "t1", "content": [{ "type": "text", "text": "err line 1" }, { "type": "text", "text": "err line 2" }], "is_error": true },
            { "type": "text", "text": "after" }
        ]
    })];
    let mixed_ant = AnthropicFormat.portable(&mixed);
    assert_eq!(mixed_ant.len(), 3);
    assert_eq!(mixed_ant[0]["content"][0]["text"], "before");
    assert_eq!(mixed_ant[1]["content"][0]["tool_use_id"], "t1");
    assert_eq!(
        mixed_ant[1]["content"][0]["content"],
        "err line 1\nerr line 2"
    );
    assert_eq!(mixed_ant[1]["content"][0]["is_error"], true);
    assert_eq!(mixed_ant[2]["content"][0]["text"], "after");

    // Tool-only assistant turn -> content: null in Chat; malformed/non-object tool args -> {} in Anthropic.
    let tool_only = vec![json!({
        "type": "function_call",
        "call_id": "c_bad",
        "name": "bash",
        "arguments": "[1, 2, 3]"
    })];
    let to_chat = ChatFormat.portable(&tool_only);
    assert_eq!(to_chat[0]["content"], Json::Null);
    assert_eq!(to_chat[0]["tool_calls"][0]["id"], "c_bad");
    let to_ant = AnthropicFormat.portable(&tool_only);
    assert_eq!(to_ant[0]["content"][0]["input"], json!({}));

    // Chat top-level refusal is preserved across formats.
    let chat_refusal = vec![json!({
        "role": "assistant",
        "content": "",
        "refusal": "cannot run that"
    })];
    assert_eq!(
        AnthropicFormat.portable(&chat_refusal)[0]["content"][0]["text"],
        "cannot run that"
    );
    assert_eq!(
        ResponsesFormat.portable(&chat_refusal)[0]["content"][0]["text"],
        "cannot run that"
    );
}
