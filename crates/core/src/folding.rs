//! Deterministic large tool-output folding and `tool_call` / `tool_result` pair integrity.

use std::collections::{BTreeMap, BTreeSet};

use openharness_protocol::{ChatMessage, Role};
use openharness_session::{FileSessionStore, SessionArtifactRecord};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Extracted durable artifact metadata from a folded tool result message.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct FoldedArtifactRef {
    pub artifact_id: String,
    pub tool_name: String,
    pub original_bytes: usize,
    pub original_lines: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_path: Option<String>,
}

pub const DEFAULT_FOLD_MAX_BYTES: usize = 16 * 1024;
pub const DEFAULT_FOLD_MAX_LINES: usize = 200;
pub const DEFAULT_FOLD_HEAD_LINES: usize = 40;
pub const DEFAULT_FOLD_TAIL_LINES: usize = 20;
pub const DEFAULT_FOLD_MAX_LINE_CHARS: usize = 240;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ToolOutputFoldConfig {
    pub max_bytes: usize,
    pub max_lines: usize,
    pub head_lines: usize,
    pub tail_lines: usize,
    pub max_line_chars: usize,
}

impl Default for ToolOutputFoldConfig {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_FOLD_MAX_BYTES,
            max_lines: DEFAULT_FOLD_MAX_LINES,
            head_lines: DEFAULT_FOLD_HEAD_LINES,
            tail_lines: DEFAULT_FOLD_TAIL_LINES,
            max_line_chars: DEFAULT_FOLD_MAX_LINE_CHARS,
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct FoldedToolOutput {
    pub folded: bool,
    pub projected_content: String,
    pub original_bytes: usize,
    pub original_lines: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact: Option<SessionArtifactRecord>,
}

/// Folds oversized tool or MCP outputs into a durable session artifact and returns a compact
/// structured head/tail projection with paginated read guidance.
pub fn fold_tool_output(
    store: &FileSessionStore,
    session_id: &str,
    run_id: &str,
    tool_call_id: &str,
    tool_name: &str,
    raw_output: &str,
    config: &ToolOutputFoldConfig,
) -> Result<FoldedToolOutput, String> {
    let original_bytes = raw_output.len();
    let lines: Vec<&str> = raw_output.lines().collect();
    let original_lines = lines.len();

    if original_bytes <= config.max_bytes && original_lines <= config.max_lines {
        return Ok(FoldedToolOutput {
            folded: false,
            projected_content: raw_output.to_string(),
            original_bytes,
            original_lines,
            artifact: None,
        });
    }

    let artifact = store
        .write_artifact(session_id, run_id, tool_call_id, tool_name, raw_output)
        .map_err(|err| format!("failed to persist tool output artifact: {err}"))?;

    let projected_content = render_folded_projection(
        tool_name,
        &artifact.artifact_id,
        &lines,
        original_bytes,
        original_lines,
        config,
    );

    Ok(FoldedToolOutput {
        folded: true,
        projected_content,
        original_bytes,
        original_lines,
        artifact: Some(artifact),
    })
}

#[must_use]
pub fn render_folded_projection(
    tool_name: &str,
    artifact_id: &str,
    lines: &[&str],
    original_bytes: usize,
    original_lines: usize,
    config: &ToolOutputFoldConfig,
) -> String {
    let head_count = config.head_lines.min(original_lines);
    let remaining_after_head = original_lines.saturating_sub(head_count);
    let tail_count = config.tail_lines.min(remaining_after_head);
    let omitted_lines = original_lines.saturating_sub(head_count + tail_count);

    let mut sections = Vec::new();
    sections.push(format!(
        "[TOOL OUTPUT FOLDED | tool={tool_name} | artifact_id={artifact_id} | total_bytes={original_bytes} | total_lines={original_lines}]"
    ));

    if head_count > 0 {
        sections.push(format!("--- head (lines 1..={head_count}) ---"));
        for (idx, line) in lines.iter().take(head_count).enumerate() {
            sections.push(format!(
                "{}: {}",
                idx + 1,
                clip_line(line, config.max_line_chars)
            ));
        }
    }

    if omitted_lines > 0 {
        sections.push(format!(
            "... [{omitted_lines} lines omitted from model context; full output persisted in artifact `{artifact_id}`] ..."
        ));
    }

    if tail_count > 0 {
        let tail_start = original_lines.saturating_sub(tail_count);
        sections.push(format!(
            "--- tail (lines {}..={original_lines}) ---",
            tail_start + 1
        ));
        for (offset, line) in lines[tail_start..].iter().enumerate() {
            sections.push(format!(
                "{}: {}",
                tail_start + offset + 1,
                clip_line(line, config.max_line_chars)
            ));
        }
    }

    let next_offset = head_count;
    let suggested_limit = 80;
    sections.push(format!(
        "[READ GUIDANCE] To inspect omitted lines, call `read_artifact` with {{\"artifact_id\": \"{artifact_id}\", \"offset\": {next_offset}, \"limit\": {suggested_limit}}} (or GET /v1/sessions/{{session_id}}/artifacts/{artifact_id}?offset={next_offset}&limit={suggested_limit})."
    ));

    sections.join("\n")
}

fn clip_line(line: &str, max_chars: usize) -> String {
    if max_chars == 0 || line.chars().count() <= max_chars {
        return line.to_string();
    }
    let marker = "...[truncated]";
    let keep = max_chars.saturating_sub(marker.chars().count()).max(1);
    let prefix: String = line.chars().take(keep).collect();
    format!("{prefix}{marker}")
}

/// Extracts durable folded artifact metadata from a `Role::Tool` message (either from structured
/// metadata written by `AgentRuntime` or from the deterministic `[TOOL OUTPUT FOLDED | ...]` header).
#[must_use]
pub fn extract_folded_artifact_ref(message: &ChatMessage) -> Option<FoldedArtifactRef> {
    if let Some(artifact_id) = message
        .metadata
        .get("artifact_id")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
    {
        let tool_name = message
            .name
            .clone()
            .or_else(|| {
                message
                    .metadata
                    .get("tool_name")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
            })
            .unwrap_or_else(|| "tool".to_string());
        let original_bytes = message
            .metadata
            .get("original_bytes")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        let original_lines = message
            .metadata
            .get("original_lines")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        let artifact_path = message
            .metadata
            .get("artifact_path")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        return Some(FoldedArtifactRef {
            artifact_id: artifact_id.to_string(),
            tool_name,
            original_bytes,
            original_lines,
            artifact_path,
        });
    }

    let first_line = message.content.lines().next()?.trim();
    let header = first_line
        .strip_prefix("[TOOL OUTPUT FOLDED |")?
        .strip_suffix(']')?;
    let mut fields = BTreeMap::new();
    for segment in header.split('|') {
        if let Some((key, value)) = segment.split_once('=') {
            fields.insert(key.trim(), value.trim());
        }
    }
    let artifact_id = (*fields.get("artifact_id")?).trim();
    if artifact_id.is_empty() {
        return None;
    }
    let tool_name = fields
        .get("tool")
        .copied()
        .or(message.name.as_deref())
        .unwrap_or("tool")
        .to_string();
    let original_bytes = fields
        .get("total_bytes")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let original_lines = fields
        .get("total_lines")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    Some(FoldedArtifactRef {
        artifact_id: artifact_id.to_string(),
        tool_name,
        original_bytes,
        original_lines,
        artifact_path: None,
    })
}

/// Ensures that the projected message sequence sent to a model never contains orphaned
/// `Role::Tool` results or dangling assistant `tool_calls` without matching results.
#[must_use]
pub fn enforce_tool_pair_integrity(messages: Vec<ChatMessage>) -> Vec<ChatMessage> {
    let mut declared_calls = BTreeSet::new();
    let mut valid_ids = BTreeSet::new();

    for message in &messages {
        if message.role == Role::Assistant {
            for call_id in assistant_tool_call_ids(message) {
                declared_calls.insert(call_id);
            }
        } else if message.role == Role::Tool
            && let Some(call_id) = message.tool_call_id.as_deref().filter(|id| !id.is_empty())
            && declared_calls.contains(call_id)
        {
            valid_ids.insert(call_id.to_string());
        }
    }

    let mut emitted_tool_ids = BTreeSet::new();
    let mut result = Vec::with_capacity(messages.len());
    for mut message in messages {
        match message.role {
            Role::Tool => {
                let keep = message.tool_call_id.as_deref().is_some_and(|id| {
                    valid_ids.contains(id) && emitted_tool_ids.insert(id.to_string())
                });
                if keep {
                    result.push(message);
                }
            }
            Role::Assistant => {
                if let Some(raw_calls) = message
                    .metadata
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .cloned()
                {
                    let mut seen_in_msg = BTreeSet::new();
                    let filtered: Vec<Value> = raw_calls
                        .into_iter()
                        .filter(|call| {
                            call_id_from_value(call).is_some_and(|id| {
                                valid_ids.contains(id) && seen_in_msg.insert(id.to_string())
                            })
                        })
                        .collect();
                    if filtered.is_empty() {
                        message.metadata.remove("tool_calls");
                        if !message.content.trim().is_empty() {
                            result.push(message);
                        }
                    } else {
                        message
                            .metadata
                            .insert("tool_calls".to_string(), Value::Array(filtered));
                        result.push(message);
                    }
                } else {
                    result.push(message);
                }
            }
            _ => result.push(message),
        }
    }
    result
}

fn assistant_tool_call_ids(message: &ChatMessage) -> Vec<String> {
    message
        .metadata
        .get("tool_calls")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(call_id_from_value)
        .map(str::to_string)
        .collect()
}

fn call_id_from_value(value: &Value) -> Option<&str> {
    value
        .get("call_id")
        .or_else(|| value.get("id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
}
