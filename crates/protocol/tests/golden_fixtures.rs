use std::{collections::BTreeMap, fs, path::PathBuf};

use openharness_protocol::{
    ChatMessage, CompactionRecord, FinishReason, Model, ModelCapabilities, ModelPricing,
    PermissionRuleset, RUNTIME_OPTION_KEYS, Role, StreamEvent, ToolCall,
    ToolDefinitionSchemaFixture, ToolExecutionSchema, ToolExecutionScope, ToolResult, ToolSchema,
    Usage, WorkState, WorkStateFile, build_compaction_record,
    materialize_openai_compatible_payload, render_work_state, ruleset,
};
use serde::Serialize;
use serde_json::{Value, json};

#[test]
fn core_protocol_fixture_matches_legacy_oracle() {
    assert_fixture_eq("core_protocol.json", core_protocol_fixture());
}

#[test]
fn permission_rulesets_fixture_matches_legacy_oracle() {
    let rulesets = [
        PermissionRuleset::Full,
        PermissionRuleset::None,
        PermissionRuleset::PlanOnly,
        PermissionRuleset::Readonly,
    ]
    .into_iter()
    .map(|name| (name.as_str().to_string(), ruleset(name)))
    .collect::<BTreeMap<_, _>>();

    assert_fixture_eq(
        "permission_rulesets.json",
        json!({
            "schema_version": 1,
            "rulesets": rulesets,
        }),
    );
}

#[test]
fn tool_definition_schema_fixture_matches_legacy_oracle() {
    assert_fixture_eq(
        "tool_definition_schema.json",
        tool_definition_schema_fixture(),
    );
}

#[test]
fn context_state_fixture_matches_legacy_oracle() {
    assert_fixture_eq("context_state.json", context_state_fixture());
}

fn core_protocol_fixture() -> Value {
    let model = fixture_model();
    let tool_schema = fixture_tool_schema();
    let tool_call = ToolCall {
        name: "read".to_string(),
        input: json!({"path": "README.md"}),
        call_id: "call_fixture_read".to_string(),
    };
    let mut result_metadata = BTreeMap::new();
    result_metadata.insert("bytes".to_string(), json!(24));
    result_metadata.insert("tool".to_string(), json!("read"));
    let tool_result = ToolResult {
        call_id: tool_call.call_id.clone(),
        output: "OpenAgent fixture output".to_string(),
        error: None,
        error_class: None,
        metadata: result_metadata,
    };
    let messages = fixture_messages(&tool_call, &tool_result);
    let options = BTreeMap::from([
        ("temperature".to_string(), json!(0.2)),
        ("trace".to_string(), json!({"enabled": true})),
        ("runtime_warnings".to_string(), json!({"enabled": true})),
    ]);
    let payload = materialize_openai_compatible_payload(
        Some("You are OpenAgent."),
        &messages,
        std::slice::from_ref(&tool_schema),
        Some(&model),
        Some(&options),
    );
    let runtime_option_keys = RUNTIME_OPTION_KEYS.to_vec();
    let mut step_tokens = BTreeMap::new();
    step_tokens.insert("input".to_string(), 123);
    step_tokens.insert("output".to_string(), 45);
    let stream_events = vec![
        StreamEvent::StepStart {
            snapshot_id: "snapshot_fixture".to_string(),
        },
        StreamEvent::TextStart {
            id: "text_fixture".to_string(),
            metadata: Some(json!({"channel": "final"})),
        },
        StreamEvent::TextDelta {
            id: "text_fixture".to_string(),
            text: "hello".to_string(),
        },
        StreamEvent::TextEnd {
            id: "text_fixture".to_string(),
        },
        StreamEvent::ToolCall {
            name: tool_call.name.clone(),
            input: tool_call.input.clone(),
            call_id: tool_call.call_id.clone(),
        },
        StreamEvent::ToolResult {
            call_id: tool_result.call_id.clone(),
            output: tool_result.output.clone(),
            error: None,
            metadata: Some(json!(tool_result.metadata)),
        },
        StreamEvent::StepFinish {
            tokens: step_tokens,
            cost: 0.00123,
            finish_reason: FinishReason::Stop,
        },
    ];

    json!({
        "schema_version": 1,
        "model": model,
        "tool_schema": tool_schema,
        "tool_call": tool_call,
        "tool_call_key": tool_call.key(),
        "tool_result": tool_result,
        "usage": Usage { input_tokens: 123, output_tokens: 45, cost: 0.00123 },
        "stream_events": stream_events,
        "runtime_option_keys": runtime_option_keys,
        "openai_payload": value(payload),
    })
}

fn tool_definition_schema_fixture() -> Value {
    json!(ToolDefinitionSchemaFixture {
        schema_version: 1,
        tool_id: "fixture_tool".to_string(),
        description: "Fixture tool for Rust schema parity.".to_string(),
        group: "fixture".to_string(),
        execution_scope: ToolExecutionScope::Workspace,
        execution_schema: ToolExecutionSchema::readonly("fixture", Some(2)),
        parameters_schema: json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Relative path inside the workspace.",
                },
                "mode": {
                    "type": "string",
                    "enum": ["preview", "apply"],
                },
                "max_lines": {"type": "integer"},
                "include_hidden": {"type": "boolean"},
                "labels": {
                    "type": "array",
                    "items": {"type": "string"},
                },
                "weights": {
                    "type": "object",
                    "additionalProperties": {"type": "integer"},
                },
            },
            "required": ["path"],
        }),
    })
}

fn context_state_fixture() -> Value {
    let state = fixture_work_state();
    let rendered = render_work_state(&state);
    let compaction_record: CompactionRecord = build_compaction_record(state, 7, 1_781_840_000_000);
    json!({
        "schema_version": 1,
        "rendered": rendered,
        "compaction_record": compaction_record,
    })
}

fn fixture_model() -> Model {
    Model {
        id: "gpt-fixture".to_string(),
        provider_id: "openai".to_string(),
        name: "Fixture Model".to_string(),
        context_window: 128000,
        max_output: 4096,
        capabilities: ModelCapabilities {
            vision: true,
            tools: true,
            streaming: true,
            reasoning: false,
        },
        pricing: ModelPricing {
            input_per_1m: 1.25,
            output_per_1m: 10.0,
        },
    }
}

fn fixture_tool_schema() -> ToolSchema {
    ToolSchema {
        name: "read".to_string(),
        description: "Read a workspace file.".to_string(),
        schema: Some(json!({
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"],
        })),
        strict: false,
        output_schema: None,
        parallel_safe: false,
        group: "workspace".to_string(),
        dangerous: false,
    }
}

fn fixture_messages(tool_call: &ToolCall, tool_result: &ToolResult) -> Vec<ChatMessage> {
    let mut tool_call_metadata = BTreeMap::new();
    tool_call_metadata.insert(
        "tool_calls".to_string(),
        json!([
            {
                "id": tool_call.call_id,
                "type": "function",
                "function": {
                    "name": tool_call.name,
                    "arguments": "{\"path\": \"README.md\"}",
                },
            }
        ]),
    );
    vec![
        ChatMessage {
            role: Role::User,
            content: "Inspect README.md.".to_string(),
            name: None,
            tool_call_id: None,
            metadata: BTreeMap::new(),
        },
        ChatMessage {
            role: Role::Assistant,
            content: String::new(),
            name: None,
            tool_call_id: None,
            metadata: tool_call_metadata,
        },
        ChatMessage {
            role: Role::Tool,
            content: tool_result.output.clone(),
            name: None,
            tool_call_id: Some(tool_result.call_id.clone()),
            metadata: BTreeMap::new(),
        },
        ChatMessage {
            role: Role::Assistant,
            content: "README.md was inspected.".to_string(),
            name: None,
            tool_call_id: None,
            metadata: BTreeMap::new(),
        },
    ]
}

fn fixture_work_state() -> WorkState {
    WorkState {
        task: "Freeze Python behavior for Rust rewrite.".to_string(),
        progress: vec!["Captured protocol fixtures.".to_string()],
        decisions: vec!["Fixtures must be deterministic.".to_string()],
        files: vec![WorkStateFile {
            path: "doc/rust-rewrite-plan.md".to_string(),
            status: "created".to_string(),
            note: "Goal 0 contract.".to_string(),
        }],
        tool_findings: vec!["No live network calls are required.".to_string()],
        todos: vec!["Compare Rust serde output against fixtures.".to_string()],
        open_questions: Vec::new(),
        blockers: Vec::new(),
        next_steps: vec!["Implement Rust protocol crate.".to_string()],
        risks: vec!["Later live-provider smoke tests need credentials.".to_string()],
    }
}

fn assert_fixture_eq(name: &str, actual: Value) {
    let expected = read_fixture(name);
    assert_eq!(actual, expected, "fixture drifted: {name}");
}

fn read_fixture(name: &str) -> Value {
    let path = repo_root()
        .join("tests")
        .join("golden")
        .join("rust_rewrite")
        .join(name);
    let raw = fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()));
    serde_json::from_str(&raw)
        .unwrap_or_else(|error| panic!("failed to parse {}: {error}", path.display()))
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|path| path.parent())
        .expect("crate lives under src/protocol")
        .to_path_buf()
}

fn value(input: impl Serialize) -> Value {
    serde_json::to_value(input).expect("value serializes")
}
