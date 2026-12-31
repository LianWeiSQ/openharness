//! Shared protocol contracts for OpenHarness.

pub mod permissions;
pub mod sidecar;
pub mod tool_error_class;

pub use permissions::*;
pub use sidecar::*;

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const CRATE_NAME: &str = env!("CARGO_PKG_NAME");
pub const BRIDGE_API_CONTRACT_SOURCE: &str = include_str!("../bridge-api-contract.json");

pub const RUNTIME_OPTION_KEYS: &[&str] = &[
    "compaction",
    "context_budget",
    "logging",
    "observability",
    "runtime_warnings",
    "session_store",
    "trace",
];

#[must_use]
pub const fn crate_name() -> &'static str {
    CRATE_NAME
}

/// Returns the checked-in Bridge operation and error catalog shared by Runtime and CLI.
///
/// The source artifact intentionally remains JSON so non-Rust clients can verify or generate
/// their request surface from the exact same contract.
#[must_use]
pub fn bridge_api_contract() -> Value {
    let contract = serde_json::from_str::<Value>(BRIDGE_API_CONTRACT_SOURCE)
        .expect("checked-in Bridge API contract must be valid JSON");
    validate_bridge_api_contract(&contract)
        .expect("checked-in Bridge API contract must satisfy its invariants");
    contract
}

/// Returns the catalogued retry policy for a stable Bridge error code.
#[must_use]
pub fn bridge_error_retryable(code: &str) -> Option<bool> {
    bridge_api_contract()["errors"]
        .as_array()?
        .iter()
        .find_map(|row| {
            let row = row.as_array()?;
            (row.first()?.as_str()? == code)
                .then(|| row.get(2)?.as_bool())
                .flatten()
        })
}

/// Validates the compact Bridge API catalog before it is projected as OpenAPI.
pub fn validate_bridge_api_contract(contract: &Value) -> Result<(), String> {
    let object = contract
        .as_object()
        .ok_or_else(|| "Bridge API contract must be an object".to_string())?;
    for (key, expected) in [
        ("schema_version", "openagent.bridge_api_contract.v1"),
        ("openapi_version", "3.1.0"),
        ("error_schema_version", "openagent.bridge_error.v1"),
    ] {
        if object.get(key).and_then(Value::as_str) != Some(expected) {
            return Err(format!("Bridge API contract {key} must be {expected}"));
        }
    }
    let api_version = object
        .get("api_version")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if api_version.is_empty() {
        return Err("Bridge API contract api_version must not be empty".to_string());
    }
    let expected_operation_fields = [
        "method",
        "path",
        "operation_id",
        "domain",
        "success_status",
        "response_kind",
    ];
    let operation_fields = object
        .get("operation_fields")
        .and_then(Value::as_array)
        .ok_or_else(|| "Bridge API contract operation_fields must be an array".to_string())?;
    if operation_fields
        .iter()
        .filter_map(Value::as_str)
        .ne(expected_operation_fields)
    {
        return Err("Bridge API contract operation_fields are unsupported".to_string());
    }
    let operations = object
        .get("operations")
        .and_then(Value::as_array)
        .ok_or_else(|| "Bridge API contract operations must be an array".to_string())?;
    if operations.is_empty() {
        return Err("Bridge API contract must declare operations".to_string());
    }
    let mut operation_ids = BTreeSet::new();
    let mut method_paths = BTreeSet::new();
    for operation in operations {
        let row = operation
            .as_array()
            .filter(|row| row.len() == expected_operation_fields.len())
            .ok_or_else(|| "Bridge API operation rows must contain six values".to_string())?;
        let method = row[0]
            .as_str()
            .filter(|method| matches!(*method, "GET" | "POST" | "PUT" | "PATCH" | "DELETE"))
            .ok_or_else(|| "Bridge API operation method is unsupported".to_string())?;
        let path = row[1]
            .as_str()
            .filter(|path| path.starts_with('/'))
            .ok_or_else(|| "Bridge API operation path must start with /".to_string())?;
        if path.matches('{').count() != path.matches('}').count() {
            return Err(format!(
                "Bridge API operation path has unbalanced parameters: {path}"
            ));
        }
        let operation_id = row[2]
            .as_str()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "Bridge API operation_id must not be empty".to_string())?;
        let domain = row[3]
            .as_str()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "Bridge API operation domain must not be empty".to_string())?;
        let status = row[4]
            .as_u64()
            .filter(|status| (100..600).contains(status))
            .ok_or_else(|| "Bridge API success_status is invalid".to_string())?;
        let response_kind = row[5]
            .as_str()
            .filter(|kind| matches!(*kind, "json" | "sse" | "text"))
            .ok_or_else(|| "Bridge API response_kind is unsupported".to_string())?;
        if !operation_ids.insert(operation_id.to_string()) {
            return Err(format!("duplicate Bridge API operation_id: {operation_id}"));
        }
        if !method_paths.insert(format!("{method} {path}")) {
            return Err(format!("duplicate Bridge API method/path: {method} {path}"));
        }
        let _ = (domain, status, response_kind);
    }

    let expected_error_fields = ["code", "http_status", "retryable", "description"];
    let error_fields = object
        .get("error_fields")
        .and_then(Value::as_array)
        .ok_or_else(|| "Bridge API contract error_fields must be an array".to_string())?;
    if error_fields
        .iter()
        .filter_map(Value::as_str)
        .ne(expected_error_fields)
    {
        return Err("Bridge API contract error_fields are unsupported".to_string());
    }
    let errors = object
        .get("errors")
        .and_then(Value::as_array)
        .ok_or_else(|| "Bridge API contract errors must be an array".to_string())?;
    let mut error_codes = BTreeSet::new();
    for error in errors {
        let row = error
            .as_array()
            .filter(|row| row.len() == expected_error_fields.len())
            .ok_or_else(|| "Bridge API error rows must contain four values".to_string())?;
        let code = row[0]
            .as_str()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "Bridge API error code must not be empty".to_string())?;
        let status = row[1]
            .as_u64()
            .filter(|status| (400..600).contains(status))
            .ok_or_else(|| "Bridge API error status is invalid".to_string())?;
        if row[2].as_bool().is_none() || row[3].as_str().is_none_or(str::is_empty) {
            return Err(format!("Bridge API error definition is incomplete: {code}"));
        }
        if !error_codes.insert(code.to_string()) {
            return Err(format!("duplicate Bridge API error code: {code}"));
        }
        let _ = status;
    }
    for required in [
        "invalid_request",
        "unauthorized",
        "endpoint_not_found",
        "session_not_found",
        "internal_error",
        "upstream_unavailable",
    ] {
        if !error_codes.contains(required) {
            return Err(format!("Bridge API error catalog is missing {required}"));
        }
    }
    Ok(())
}

/// Projects the compact shared contract as a complete OpenAPI 3.1 document.
#[must_use]
pub fn bridge_openapi_document() -> Value {
    let contract = bridge_api_contract();
    let mut paths = Map::new();
    for operation in contract["operations"]
        .as_array()
        .expect("validated Bridge operations")
    {
        let row = operation
            .as_array()
            .expect("validated Bridge operation row");
        let method = row[0]
            .as_str()
            .expect("validated method")
            .to_ascii_lowercase();
        let path = row[1].as_str().expect("validated path");
        let operation_id = row[2].as_str().expect("validated operation id");
        let domain = row[3].as_str().expect("validated domain");
        let success_status = row[4].as_u64().expect("validated status").to_string();
        let response_kind = row[5].as_str().expect("validated response kind");
        let media_type = match response_kind {
            "sse" => "text/event-stream",
            "text" => "text/plain",
            _ => "application/json",
        };
        let response_schema = if response_kind == "json" {
            serde_json::json!({"type": "object", "additionalProperties": true})
        } else {
            serde_json::json!({"type": "string"})
        };
        let parameters = path
            .split('/')
            .filter_map(|segment| segment.strip_prefix('{')?.strip_suffix('}'))
            .map(|name| {
                serde_json::json!({
                    "name": name,
                    "in": "path",
                    "required": true,
                    "schema": {"type": "string", "minLength": 1},
                    "x-openagent-catch-all": name == "control_path",
                })
            })
            .collect::<Vec<_>>();
        let content = Value::Object(Map::from_iter([(
            media_type.to_string(),
            serde_json::json!({"schema": response_schema}),
        )]));
        let success_response = serde_json::json!({
            "description": "Successful Runtime response",
            "content": content,
        });
        let responses = Value::Object(Map::from_iter([
            (success_status, success_response),
            (
                "default".to_string(),
                serde_json::json!({"$ref": "#/components/responses/BridgeError"}),
            ),
        ]));
        let mut operation_object = serde_json::json!({
            "operationId": operation_id,
            "tags": [domain],
            "x-openagent-domain": domain,
            "x-openagent-response-kind": response_kind,
            "responses": responses,
        });
        if !parameters.is_empty() {
            operation_object["parameters"] = Value::Array(parameters);
        }
        if path == "/api/mcp/oauth/callback" {
            operation_object["security"] = Value::Array(Vec::new());
        }
        paths
            .entry(path.to_string())
            .or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut()
            .expect("path item must be an object")
            .insert(method, operation_object);
    }
    let error_codes = contract["errors"]
        .as_array()
        .expect("validated Bridge errors")
        .iter()
        .filter_map(|row| row.as_array()?.first()?.as_str())
        .map(str::to_string)
        .collect::<Vec<_>>();
    serde_json::json!({
        "openapi": contract["openapi_version"],
        "info": {
            "title": "OpenAgent Bridge API",
            "version": contract["api_version"],
        },
        "servers": [{"url": "http://127.0.0.1:8787"}],
        "security": [{"bearerAuth": []}, {"bridgeToken": []}],
        "paths": Value::Object(paths),
        "components": {
            "securitySchemes": {
                "bearerAuth": {"type": "http", "scheme": "bearer"},
                "bridgeToken": {"type": "apiKey", "in": "header", "name": "X-OpenAgent-Token"},
            },
            "schemas": {
                "BridgeError": {
                    "type": "object",
                    "required": ["error", "code", "error_schema_version", "retryable"],
                    "properties": {
                        "error": {"type": "string"},
                        "code": {"type": "string", "enum": error_codes},
                        "error_schema_version": {"const": contract["error_schema_version"]},
                        "retryable": {"type": "boolean"},
                        "details": {"type": ["object", "null"], "additionalProperties": true},
                    },
                    "additionalProperties": true,
                },
            },
            "responses": {
                "BridgeError": {
                    "description": "Stable Bridge error envelope",
                    "content": {
                        "application/json": {"schema": {"$ref": "#/components/schemas/BridgeError"}},
                    },
                },
            },
        },
        "x-openagent-contract-schema": contract["schema_version"],
        "x-openagent-error-schema": contract["error_schema_version"],
        "x-openagent-error-catalog": contract["errors"],
    })
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct ModelPricing {
    pub input_per_1m: f64,
    pub output_per_1m: f64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ModelCapabilities {
    pub vision: bool,
    pub tools: bool,
    pub streaming: bool,
    pub reasoning: bool,
}

impl Default for ModelCapabilities {
    fn default() -> Self {
        Self {
            vision: false,
            tools: true,
            streaming: true,
            reasoning: false,
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Model {
    pub id: String,
    pub provider_id: String,
    pub name: String,
    pub context_window: u64,
    pub max_output: u64,
    pub capabilities: ModelCapabilities,
    pub pricing: ModelPricing,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ChatMessage {
    pub role: Role,
    pub content: String,
    pub name: Option<String>,
    pub tool_call_id: Option<String>,
    pub metadata: BTreeMap<String, Value>,
}

impl ChatMessage {
    #[must_use]
    pub fn new(role: Role, content: impl Into<String>) -> Self {
        Self {
            role,
            content: content.into(),
            name: None,
            tool_call_id: None,
            metadata: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageStatus {
    Pending,
    Running,
    #[default]
    Completed,
    Error,
    Interrupted,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MessagePartKind {
    Text,
    Tool,
    Reasoning,
    File,
    Approval,
    Question,
    Usage,
    Patch,
    Result,
    Compaction,
    Context,
    Subtask,
}

impl MessagePartKind {
    #[must_use]
    pub fn from_type(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "tool" | "tool_call" | "tool_result" => Self::Tool,
            "reasoning" => Self::Reasoning,
            "file" | "attachment" => Self::File,
            "approval" | "permission" => Self::Approval,
            "question" => Self::Question,
            "usage" => Self::Usage,
            "patch" | "diff" => Self::Patch,
            "result" | "final_result" => Self::Result,
            "compaction" | "compact" => Self::Compaction,
            "context" | "context_asset" => Self::Context,
            "subtask" => Self::Subtask,
            _ => Self::Text,
        }
    }

    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Tool => "tool",
            Self::Reasoning => "reasoning",
            Self::File => "file",
            Self::Approval => "approval",
            Self::Question => "question",
            Self::Usage => "usage",
            Self::Patch => "patch",
            Self::Result => "result",
            Self::Compaction => "compaction",
            Self::Context => "context",
            Self::Subtask => "subtask",
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct MessageInfo {
    pub id: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    pub role: Role,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at_ms: Option<u64>,
    pub run_id: Option<String>,
    pub step_index: Option<u64>,
    pub status: MessageStatus,
    pub metadata: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct MessagePart {
    pub id: String,
    pub message_id: String,
    pub session_id: String,
    pub seq: u64,
    pub kind: MessagePartKind,
    pub status: MessageStatus,
    pub content: Value,
    pub attributes: BTreeMap<String, Value>,
    pub timestamp_ms: u64,
    pub run_id: Option<String>,
    pub step_index: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct MessageWithParts {
    pub info: MessageInfo,
    pub parts: Vec<MessagePart>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ToolSchema {
    pub name: String,
    pub description: String,
    pub schema: Option<Value>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub strict: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub parallel_safe: bool,
    pub group: String,
    pub dangerous: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolChoice {
    #[default]
    Auto,
    None,
    Required,
    Tool {
        name: String,
    },
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ToolCallPolicy {
    #[serde(default)]
    pub choice: ToolChoice,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel: Option<bool>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ToolCall {
    pub name: String,
    pub input: Value,
    pub call_id: String,
}

impl ToolCall {
    #[must_use]
    pub fn key(&self) -> String {
        format!("{}:{}", self.name, stable_json_dumps(&self.input))
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ToolResult {
    pub call_id: String,
    pub output: String,
    pub error: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "tool_error_class"
    )]
    pub error_class: Option<String>,
    pub metadata: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost: f64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    Stop,
    ToolCall,
    Length,
    Error,
    Unknown,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum StreamEvent {
    TextStart {
        id: String,
        metadata: Option<Value>,
    },
    TextDelta {
        id: String,
        text: String,
    },
    TextEnd {
        id: String,
    },
    ToolCall {
        name: String,
        input: Value,
        call_id: String,
    },
    ToolResult {
        call_id: String,
        output: String,
        error: Option<String>,
        metadata: Option<Value>,
    },
    StepStart {
        snapshot_id: String,
    },
    StepFinish {
        tokens: BTreeMap<String, u64>,
        cost: f64,
        finish_reason: FinishReason,
    },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PermissionAction {
    Allow,
    Deny,
    Ask,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PermissionRule {
    pub tool: String,
    pub action: PermissionAction,
    pub pattern: Option<String>,
    pub condition: Option<Value>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Ord, PartialOrd, Serialize)]
pub enum PermissionRuleset {
    #[serde(rename = "FULL")]
    Full,
    #[serde(rename = "READONLY")]
    Readonly,
    #[serde(rename = "PLAN_ONLY")]
    PlanOnly,
    #[serde(rename = "NONE")]
    None,
}

impl PermissionRuleset {
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Full => "FULL",
            Self::Readonly => "READONLY",
            Self::PlanOnly => "PLAN_ONLY",
            Self::None => "NONE",
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PermissionRulesetDef {
    pub name: PermissionRuleset,
    pub rules: Vec<PermissionRule>,
}

#[must_use]
pub fn ruleset(name: PermissionRuleset) -> PermissionRulesetDef {
    let rules = match name {
        PermissionRuleset::Full => vec![simple_permission_rule("*", PermissionAction::Allow)],
        PermissionRuleset::Readonly => {
            let mut rules = vec![simple_permission_rule("*", PermissionAction::Deny)];
            rules.extend(
                readonly_tools().map(|tool| simple_permission_rule(tool, PermissionAction::Allow)),
            );
            rules
        }
        PermissionRuleset::PlanOnly => {
            let mut rules = vec![simple_permission_rule("*", PermissionAction::Ask)];
            rules.extend(
                plan_only_tools().map(|tool| simple_permission_rule(tool, PermissionAction::Allow)),
            );
            rules
        }
        PermissionRuleset::None => vec![simple_permission_rule("*", PermissionAction::Deny)],
    };
    PermissionRulesetDef { name, rules }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct OpenAiFunction {
    pub name: String,
    pub description: String,
    pub parameters: Value,
    #[serde(default, skip_serializing_if = "is_false")]
    pub strict: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct OpenAiTool {
    #[serde(rename = "type")]
    pub kind: String,
    pub function: OpenAiFunction,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct MaterializedPayload {
    pub messages: Vec<Value>,
    pub tools: Vec<OpenAiTool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub provider_options: BTreeMap<String, Value>,
}

#[must_use]
pub fn materialize_openai_compatible_payload(
    system: Option<&str>,
    messages: &[ChatMessage],
    tools: &[ToolSchema],
    model: Option<&Model>,
    options: Option<&BTreeMap<String, Value>>,
) -> MaterializedPayload {
    MaterializedPayload {
        messages: materialize_openai_compatible_messages(system, messages),
        tools: materialize_openai_compatible_tools(tools),
        model: model.map(|item| item.id.clone()),
        provider_options: provider_options(options),
    }
}

#[must_use]
pub fn materialize_openai_compatible_payload_from_parts(
    system: Option<&str>,
    messages: &[MessageWithParts],
    tools: &[ToolSchema],
    model: Option<&Model>,
    options: Option<&BTreeMap<String, Value>>,
) -> MaterializedPayload {
    MaterializedPayload {
        messages: materialize_model_messages(system, messages),
        tools: materialize_openai_compatible_tools(tools),
        model: model.map(|item| item.id.clone()),
        provider_options: provider_options(options),
    }
}

#[must_use]
pub fn materialize_model_messages(
    system: Option<&str>,
    messages: &[MessageWithParts],
) -> Vec<Value> {
    let legacy_messages = message_parts_to_chat_messages(messages);
    materialize_openai_compatible_messages(system, &legacy_messages)
}

#[must_use]
pub fn message_parts_to_chat_messages(messages: &[MessageWithParts]) -> Vec<ChatMessage> {
    let mut normalized = Vec::new();
    for message in messages {
        match message.info.role {
            Role::Assistant => {
                let text = text_content_from_parts(&message.parts);
                let tool_states = tool_states_from_parts(&message.parts);
                let mut metadata = message.info.metadata.clone();
                metadata
                    .entry("message_id".to_string())
                    .or_insert_with(|| json_value_string(message.info.id.clone()));
                let tool_calls = tool_states
                    .iter()
                    .filter_map(ToolPartProjection::tool_call_value)
                    .collect::<Vec<_>>();
                if !tool_calls.is_empty() {
                    metadata.insert("tool_calls".to_string(), Value::Array(tool_calls));
                }
                if !text.is_empty()
                    || !tool_states.is_empty()
                    || metadata.contains_key("reasoning_content")
                {
                    normalized.push(ChatMessage {
                        role: Role::Assistant,
                        content: text,
                        name: None,
                        tool_call_id: None,
                        metadata,
                    });
                }
                for tool_state in tool_states {
                    if let Some(tool_message) = tool_state.result_message() {
                        normalized.push(tool_message);
                    }
                }
            }
            Role::Tool => {
                if let Some(tool_message) = tool_message_from_parts(message) {
                    normalized.push(tool_message);
                }
            }
            Role::System | Role::User => {
                let content = text_content_from_parts(&message.parts);
                let attachments = attachment_content_from_parts(&message.parts);
                if content.is_empty() && attachments.is_empty() {
                    continue;
                }
                let mut metadata = message.info.metadata.clone();
                metadata
                    .entry("message_id".to_string())
                    .or_insert_with(|| json_value_string(message.info.id.clone()));
                if !attachments.is_empty() {
                    metadata.insert("context_attachments".to_string(), Value::Array(attachments));
                }
                normalized.push(ChatMessage {
                    role: message.info.role.clone(),
                    content,
                    name: None,
                    tool_call_id: None,
                    metadata,
                });
            }
        }
    }
    normalized
}

#[must_use]
pub fn materialize_openai_compatible_messages(
    system: Option<&str>,
    messages: &[ChatMessage],
) -> Vec<Value> {
    let mut normalized = Vec::new();
    if let Some(system) = system {
        normalized.push(json_object([
            ("role", Value::String("system".to_string())),
            ("content", Value::String(system.to_string())),
        ]));
    }

    let last_real_user_idx = messages.iter().rposition(|message| {
        message.role == Role::User
            && !["synthetic_context_item", "synthetic_steering"]
                .iter()
                .any(|key| message.metadata.get(*key).and_then(Value::as_bool) == Some(true))
    });
    for (idx, message) in messages.iter().enumerate() {
        let role = serde_json::to_value(&message.role).expect("role serializes");
        let mut item = Map::from_iter([
            ("role".to_string(), role),
            (
                "content".to_string(),
                Value::String(message.content.clone()),
            ),
        ]);
        if message.role != Role::Tool
            && let Some(name) = &message.name
        {
            item.insert("name".to_string(), Value::String(name.clone()));
        }
        if let Some(tool_call_id) = &message.tool_call_id {
            item.insert(
                "tool_call_id".to_string(),
                Value::String(tool_call_id.clone()),
            );
        }
        if message.role == Role::Assistant
            && last_real_user_idx.is_none_or(|user_idx| idx > user_idx)
            && let Some(reasoning) = message
                .metadata
                .get("reasoning_content")
                .and_then(Value::as_str)
            && !reasoning.is_empty()
        {
            item.insert("reasoning_content".into(), Value::String(reasoning.into()));
        }
        if message.role == Role::Assistant
            && let Some(tool_calls) = message.metadata.get("tool_calls")
            && matches!(tool_calls, Value::Array(items) if !items.is_empty())
        {
            item.insert("tool_calls".to_string(), tool_calls.clone());
            if message.content.is_empty() {
                item.insert("content".to_string(), Value::Null);
            }
        }
        normalized.push(Value::Object(item));
    }
    normalized
}

#[derive(Clone, Debug, Default)]
struct ToolPartProjection {
    call_id: String,
    name: String,
    input: Value,
    output: Option<String>,
    error: Option<String>,
    metadata: BTreeMap<String, Value>,
    status: MessageStatus,
}

impl ToolPartProjection {
    fn merge_part(&mut self, part: &MessagePart) {
        self.status = part.status.clone();
        if let Some(value) =
            string_from_part(part, "call_id").or_else(|| string_from_part(part, "id"))
        {
            self.call_id = value;
        }
        if let Some(value) = string_from_part(part, "name") {
            self.name = value;
        }
        if self.input.is_null()
            && let Some(value) = value_from_part(part, "input")
        {
            self.input = value;
        }
        if let Some(value) = string_from_part(part, "output") {
            self.output = Some(value);
        }
        if let Some(value) = string_from_part(part, "error") {
            self.error = Some(value);
        }
        if let Some(Value::Object(items)) = value_from_part(part, "metadata") {
            self.metadata.extend(items);
        }
        self.metadata.extend(part.attributes.clone());
    }

    fn tool_call_value(&self) -> Option<Value> {
        if self.call_id.is_empty() || self.name.is_empty() {
            return None;
        }
        Some(json_object([
            ("id", Value::String(self.call_id.clone())),
            ("call_id", Value::String(self.call_id.clone())),
            ("type", Value::String("function".to_string())),
            (
                "function",
                json_object([
                    ("name", Value::String(self.name.clone())),
                    ("arguments", Value::String(stable_json_dumps(&self.input))),
                ]),
            ),
            ("name", Value::String(self.name.clone())),
            ("input", self.input.clone()),
        ]))
    }

    fn result_message(&self) -> Option<ChatMessage> {
        if self.call_id.is_empty() {
            return None;
        }
        let pending_error = match self.status {
            MessageStatus::Pending | MessageStatus::Running | MessageStatus::Interrupted => {
                Some("Tool call interrupted before completion".to_string())
            }
            MessageStatus::Error | MessageStatus::Completed => None,
        };
        let error = self.error.clone().or(pending_error);
        let content = error.as_ref().map_or_else(
            || self.output.clone().unwrap_or_default(),
            |error| format!("Tool failed: {error}"),
        );
        let mut metadata = self.metadata.clone();
        metadata.insert(
            "tool_result".to_string(),
            json_object([
                ("call_id", Value::String(self.call_id.clone())),
                (
                    "output",
                    Value::String(self.output.clone().unwrap_or_default()),
                ),
                ("error", error.clone().map_or(Value::Null, Value::String)),
                (
                    "metadata",
                    Value::Object(metadata.clone().into_iter().collect()),
                ),
            ]),
        );
        Some(ChatMessage {
            role: Role::Tool,
            content,
            name: (!self.name.is_empty()).then(|| self.name.clone()),
            tool_call_id: Some(self.call_id.clone()),
            metadata,
        })
    }
}

fn tool_states_from_parts(parts: &[MessagePart]) -> Vec<ToolPartProjection> {
    // Keep the first occurrence order, merging later updates in place.
    let mut indices = BTreeMap::new();
    let mut states = Vec::<ToolPartProjection>::new();
    for part in parts
        .iter()
        .filter(|part| part.kind == MessagePartKind::Tool)
    {
        let call_id = string_from_part(part, "call_id")
            .or_else(|| string_from_part(part, "id"))
            .unwrap_or_default();
        let idx = if call_id.is_empty() {
            states.len()
        } else {
            *indices.entry(call_id).or_insert(states.len())
        };
        if idx == states.len() {
            states.push(ToolPartProjection::default());
        }
        states[idx].merge_part(part);
    }
    states
}

fn tool_message_from_parts(message: &MessageWithParts) -> Option<ChatMessage> {
    let tool_part = message
        .parts
        .iter()
        .find(|part| part.kind == MessagePartKind::Tool)
        .or_else(|| message.parts.first())?;
    let mut state = ToolPartProjection {
        input: Value::Null,
        ..ToolPartProjection::default()
    };
    state.merge_part(tool_part);
    if state.call_id.is_empty() {
        state.call_id = message
            .info
            .metadata
            .get("tool_call_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
    }
    if state.name.is_empty() {
        state.name = message
            .info
            .metadata
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
    }
    state.output = state
        .output
        .or_else(|| Some(text_content_from_parts(&message.parts)));
    state.result_message()
}

fn text_content_from_parts(parts: &[MessagePart]) -> String {
    parts
        .iter()
        .filter(|part| {
            matches!(
                part.kind,
                MessagePartKind::Text | MessagePartKind::Reasoning
            )
        })
        .filter_map(part_text)
        .collect::<Vec<_>>()
        .join("")
}

fn attachment_content_from_parts(parts: &[MessagePart]) -> Vec<Value> {
    parts
        .iter()
        .filter(|part| part.kind == MessagePartKind::File)
        .map(|part| match &part.content {
            Value::Object(_) => part.content.clone(),
            content => serde_json::json!({
                "id": part.id,
                "kind": "file",
                "content_type": "application/octet-stream",
                "size_bytes": 0,
                "content": content,
            }),
        })
        .collect()
}

fn part_text(part: &MessagePart) -> Option<String> {
    part.content
        .as_str()
        .map(ToString::to_string)
        .or_else(|| string_from_part(part, "text"))
        .or_else(|| string_from_part(part, "content"))
}

fn string_from_part(part: &MessagePart, key: &str) -> Option<String> {
    value_from_part(part, key).and_then(|value| match value {
        Value::String(value) => Some(value),
        Value::Null => None,
        other => Some(stable_json_dumps(&other)),
    })
}

fn value_from_part(part: &MessagePart, key: &str) -> Option<Value> {
    part.content
        .get(key)
        .cloned()
        .or_else(|| part.attributes.get(key).cloned())
}

fn json_value_string(value: String) -> Value {
    Value::String(value)
}

#[must_use]
pub fn materialize_openai_compatible_tools(tools: &[ToolSchema]) -> Vec<OpenAiTool> {
    tools
        .iter()
        .map(|tool| OpenAiTool {
            kind: "function".to_string(),
            function: OpenAiFunction {
                name: tool.name.clone(),
                description: tool.description.clone(),
                parameters: tool.schema.clone().unwrap_or_else(|| {
                    json_object([("type", Value::String("object".to_string()))])
                }),
                strict: tool.strict,
            },
        })
        .collect()
}

const fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RunStatus {
    Completed,
    Partial,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum PermissionMode {
    #[serde(rename = "READONLY")]
    Readonly,
    #[serde(rename = "FULL")]
    Full,
    #[serde(rename = "PLAN_ONLY")]
    PlanOnly,
    #[serde(rename = "NONE")]
    None,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct RunLimits {
    pub max_steps: Option<u64>,
    pub max_input_tokens: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub max_cost: Option<f64>,
    pub timeout_seconds: Option<Value>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct FanoutBudget {
    pub max_concurrent: u64,
    pub max_total_workers: u64,
    pub max_total_tokens: Option<u64>,
    pub max_total_cost: Option<f64>,
}

impl Default for FanoutBudget {
    fn default() -> Self {
        Self {
            max_concurrent: 4,
            max_total_workers: 8,
            max_total_tokens: None,
            max_total_cost: None,
        }
    }
}

impl FanoutBudget {
    #[must_use]
    pub fn normalized(&self) -> Self {
        Self {
            max_concurrent: self.max_concurrent.max(1),
            max_total_workers: self.max_total_workers.max(1),
            max_total_tokens: self.max_total_tokens,
            max_total_cost: self.max_total_cost,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct SwarmUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost: f64,
    pub steps: u64,
    pub latency_ms: u64,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct ArtifactRef {
    pub kind: String,
    pub uri: String,
    pub title: String,
    pub metadata: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct AgentSpec {
    pub role: String,
    pub objective: String,
    pub context: String,
    pub boundaries: String,
    pub output_schema: Value,
    pub inputs: BTreeMap<String, Value>,
    pub limits: RunLimits,
    pub permissions: PermissionMode,
    pub metadata: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct AgentResult {
    pub status: RunStatus,
    pub summary: String,
    pub evidence: Vec<String>,
    pub open_questions: Vec<String>,
    pub confidence: f64,
    pub artifacts: Vec<ArtifactRef>,
    pub usage: SwarmUsage,
    pub metadata: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct AgentDescriptor {
    pub id: String,
    pub roles: Vec<String>,
    pub tool_groups: Vec<String>,
    pub model_tier: String,
    pub max_context: u64,
    pub supports_streaming: bool,
    pub kind: String,
    pub metadata: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct RunContext {
    pub run_id: String,
    pub parent_span_id: Option<String>,
    pub budget: FanoutBudget,
    pub cancellation: Option<Value>,
    pub metadata: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolConcurrency {
    Safe,
    Exclusive,
    Keyed,
    Unknown,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ToolExecutionSchema {
    pub read_only: bool,
    pub mutates_workspace: bool,
    pub mutates_session: bool,
    pub mutates_external: bool,
    pub external_io: bool,
    pub requires_user_interaction: bool,
    pub concurrency: ToolConcurrency,
    pub batch_group: String,
    pub conflict_key_template: Option<String>,
    pub max_parallelism: Option<u64>,
}

impl ToolExecutionSchema {
    #[must_use]
    pub fn readonly(batch_group: impl Into<String>, max_parallelism: Option<u64>) -> Self {
        Self {
            read_only: true,
            mutates_workspace: false,
            mutates_session: false,
            mutates_external: false,
            external_io: false,
            requires_user_interaction: false,
            concurrency: ToolConcurrency::Safe,
            batch_group: batch_group.into(),
            conflict_key_template: None,
            max_parallelism,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolExecutionScope {
    Workspace,
    Agnostic,
    HostOnly,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ToolDefinitionSchemaFixture {
    pub schema_version: u64,
    pub tool_id: String,
    pub description: String,
    pub group: String,
    pub execution_scope: ToolExecutionScope,
    pub execution_schema: ToolExecutionSchema,
    pub parameters_schema: Value,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct WorkState {
    pub task: String,
    pub progress: Vec<String>,
    pub decisions: Vec<String>,
    pub files: Vec<WorkStateFile>,
    pub tool_findings: Vec<String>,
    pub todos: Vec<String>,
    pub open_questions: Vec<String>,
    pub blockers: Vec<String>,
    pub next_steps: Vec<String>,
    pub risks: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct WorkStateFile {
    pub path: String,
    pub status: String,
    pub note: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct CompactionRecord {
    pub schema_version: u64,
    pub format: String,
    pub state: WorkState,
    pub summary: String,
    pub compacted_until: u64,
    pub updated_at: u64,
    pub source: String,
}

#[must_use]
pub fn render_work_state(state: &WorkState) -> String {
    let mut sections = vec![
        "[Structured work state]".to_string(),
        "Task:".to_string(),
        if state.task.is_empty() {
            "(unspecified)".to_string()
        } else {
            state.task.clone()
        },
    ];

    append_text_section(&mut sections, "Progress", &state.progress);
    append_text_section(&mut sections, "Decisions", &state.decisions);
    append_files_section(&mut sections, &state.files);
    append_text_section(&mut sections, "Tool findings", &state.tool_findings);
    append_text_section(&mut sections, "Todos", &state.todos);
    append_text_section(&mut sections, "Open questions", &state.open_questions);
    append_text_section(&mut sections, "Blockers", &state.blockers);
    append_text_section(&mut sections, "Next steps", &state.next_steps);
    append_text_section(&mut sections, "Risks", &state.risks);

    sections.join("\n").trim().to_string()
}

#[must_use]
pub fn build_compaction_record(
    state: WorkState,
    compacted_until: u64,
    updated_at: u64,
) -> CompactionRecord {
    CompactionRecord {
        schema_version: 1,
        format: "structured_work_state".to_string(),
        summary: render_work_state(&state),
        state,
        compacted_until,
        updated_at,
        source: "model_json".to_string(),
    }
}

fn readonly_tools() -> impl Iterator<Item = &'static str> {
    [
        "read",
        "glob",
        "grep",
        "ls",
        "lsp",
        "skill",
        "web_fetch",
        "todoread",
        "question",
    ]
    .into_iter()
}

fn plan_only_tools() -> impl Iterator<Item = &'static str> {
    [
        "read",
        "glob",
        "grep",
        "ls",
        "lsp",
        "skill",
        "web_fetch",
        "todoread",
        "todowrite",
        "question",
    ]
    .into_iter()
}

fn simple_permission_rule(tool: &str, action: PermissionAction) -> PermissionRule {
    PermissionRule {
        tool: tool.to_string(),
        action,
        pattern: Some("*".to_string()),
        condition: None,
    }
}

fn provider_options(options: Option<&BTreeMap<String, Value>>) -> BTreeMap<String, Value> {
    let runtime_keys = RUNTIME_OPTION_KEYS.iter().copied().collect::<BTreeSet<_>>();
    options
        .into_iter()
        .flat_map(BTreeMap::iter)
        .filter(|(key, _value)| !runtime_keys.contains(key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

fn append_text_section(lines: &mut Vec<String>, title: &str, items: &[String]) {
    if items.is_empty() {
        return;
    }
    lines.push(String::new());
    lines.push(format!("{title}:"));
    lines.extend(items.iter().map(|item| format!("- {item}")));
}

fn append_files_section(lines: &mut Vec<String>, files: &[WorkStateFile]) {
    if files.is_empty() {
        return;
    }
    lines.push(String::new());
    lines.push("Files:".to_string());
    lines.extend(
        files
            .iter()
            .map(|file| format!("- {} ({}) - {}", file.path, file.status, file.note)),
    );
}

fn json_object(items: impl IntoIterator<Item = (&'static str, Value)>) -> Value {
    Value::Object(Map::from_iter(
        items
            .into_iter()
            .map(|(key, value)| (key.to_string(), value)),
    ))
}

fn stable_json_dumps(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(value) => {
            if *value {
                "true".to_string()
            } else {
                "false".to_string()
            }
        }
        Value::Number(value) => value.to_string(),
        Value::String(value) => serde_json::to_string(value).expect("string serializes"),
        Value::Array(items) => {
            let inner = items
                .iter()
                .map(stable_json_dumps)
                .collect::<Vec<_>>()
                .join(", ");
            format!("[{inner}]")
        }
        Value::Object(items) => {
            let inner = items
                .iter()
                .map(|(key, value)| {
                    let key = serde_json::to_string(key).expect("key serializes");
                    let value = stable_json_dumps(value);
                    format!("{key}: {value}")
                })
                .collect::<Vec<_>>()
                .join(", ");
            format!("{{{inner}}}")
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn exposes_crate_name() {
        assert_eq!(crate_name(), "openharness-protocol");
    }

    #[test]
    fn tool_call_key_matches_stable_json_format() {
        let call = ToolCall {
            name: "read".to_string(),
            input: json!({"path": "README.md"}),
            call_id: "call_fixture_read".to_string(),
        };
        assert_eq!(call.key(), "read:{\"path\": \"README.md\"}");
    }

    #[test]
    fn bridge_api_contract_generates_complete_openapi_surface() {
        let contract = bridge_api_contract();
        assert_eq!(
            contract["schema_version"],
            "openagent.bridge_api_contract.v1"
        );
        assert!(
            contract["operations"]
                .as_array()
                .is_some_and(|operations| operations.len() >= 100)
        );
        let openapi = bridge_openapi_document();
        assert_eq!(openapi["openapi"], "3.1.0");
        assert_eq!(
            openapi["x-openagent-error-schema"],
            "openagent.bridge_error.v1"
        );
        for (path, method, operation_id) in [
            ("/api/protocol", "get", "getProtocol"),
            ("/api/openapi.json", "get", "getOpenApi"),
            ("/api/sessions/{session_id}/turns", "post", "startTurn"),
            ("/api/turns/{turn_id}/events", "get", "getTurnEvents"),
            (
                "/api/sessions/{session_id}/tasks/{task_id}/resume",
                "post",
                "resumeSessionTask",
            ),
        ] {
            assert_eq!(openapi["paths"][path][method]["operationId"], operation_id);
        }
        assert_eq!(
            openapi["components"]["schemas"]["BridgeError"]["required"],
            json!(["error", "code", "error_schema_version", "retryable"])
        );
        assert_eq!(bridge_error_retryable("turn_queue_full"), Some(true));
        assert_eq!(
            bridge_error_retryable("turn_retry_limit_reached"),
            Some(false)
        );
        assert_eq!(bridge_error_retryable("unknown"), None);
    }
}
