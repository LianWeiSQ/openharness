//! Deterministic token-budgeted multi-turn `ContextPack` micro-compaction,
//! semantic anchor preservation, and strict atomic `tool_call` <-> `tool_result`
//! pair pruning invariants (Issue #92).
//!
//! Projection model (strictly read-only over the durable `SessionStore` ledger):
//! 1. **Pinned Head**: leading system messages + initial user task goal (never dropped).
//! 2. **Compacted Middle Epoch Summary**: deterministic high-SNR structured digest of
//!    older `AtomicInteractionUnit`s + pinned `SemanticAnchor`s (user constraints,
//!    closeout `required_files`/`required_commands` progress, folded `artifact_id`
//!    pointers, and unresolved errors/warnings).
//! 3. **Recent Verbatim Tail**: the most recent `K` complete `AtomicInteractionUnit`s
//!    preserved verbatim within the remaining input token budget.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    fmt,
    path::{Path, PathBuf},
};

use openharness_protocol::{ChatMessage, Role, ToolSchema};
use openharness_session::SessionArtifactRecord;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    ContextPack,
    folding::{FoldedArtifactRef, extract_folded_artifact_ref},
    guard::{
        CloseoutCheckResult, CloseoutSpec, GuardWarning, ToolActionKind, classify_tool_action,
    },
};

pub const DEFAULT_MAX_INPUT_TOKENS: u64 = 32_000;
pub const DEFAULT_RESERVED_OUTPUT_TOKENS: u64 = 4_096;
pub const DEFAULT_RECENT_VERBATIM_TURNS: usize = 6;
pub const DEFAULT_SUMMARY_MAX_TOKENS: u64 = 1_536;
pub const DEFAULT_COMPACTION_TRIGGER_RATIO: f64 = 1.0;
pub const MESSAGE_ENVELOPE_TOKENS: u64 = 4;

const COMPACTION_SUMMARY_HEADER_PREFIX: &str = "[CONTEXT COMPACTION SUMMARY";

fn default_summary_max_tokens() -> u64 {
    DEFAULT_SUMMARY_MAX_TOKENS
}

fn default_compaction_trigger_ratio() -> f64 {
    DEFAULT_COMPACTION_TRIGGER_RATIO
}

/// Token-budget and sliding-window configuration for [`MicroCompactor`].
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ContextBudgetConfig {
    /// Total input token cap for the model call (including reserved output headroom).
    pub max_input_tokens: u64,
    /// Tokens reserved for model completion; subtracted from `max_input_tokens` to
    /// obtain the effective prompt budget.
    pub reserved_output_tokens: u64,
    /// Number of most recent atomic interaction units to keep verbatim in the tail window.
    pub recent_verbatim_turns: usize,
    /// Soft ceiling on tokens allocated to the compacted middle epoch summary message.
    #[serde(default = "default_summary_max_tokens")]
    pub summary_max_tokens: u64,
    /// Trigger threshold ratio in `(0.0, 1.0]` relative to `effective_input_budget()`.
    #[serde(default = "default_compaction_trigger_ratio")]
    pub compaction_trigger_ratio: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub high_watermark_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub low_watermark_tokens: Option<u64>,
}

impl Default for ContextBudgetConfig {
    fn default() -> Self {
        Self {
            max_input_tokens: DEFAULT_MAX_INPUT_TOKENS,
            reserved_output_tokens: DEFAULT_RESERVED_OUTPUT_TOKENS,
            recent_verbatim_turns: DEFAULT_RECENT_VERBATIM_TURNS,
            summary_max_tokens: DEFAULT_SUMMARY_MAX_TOKENS,
            compaction_trigger_ratio: DEFAULT_COMPACTION_TRIGGER_RATIO,
            high_watermark_tokens: None,
            low_watermark_tokens: None,
        }
    }
}

impl ContextBudgetConfig {
    #[must_use]
    pub fn new(
        max_input_tokens: u64,
        reserved_output_tokens: u64,
        recent_verbatim_turns: usize,
    ) -> Self {
        let effective = max_input_tokens.saturating_sub(reserved_output_tokens);
        let summary_max_tokens = DEFAULT_SUMMARY_MAX_TOKENS.min((effective / 2).max(128));
        Self {
            max_input_tokens,
            reserved_output_tokens,
            recent_verbatim_turns,
            summary_max_tokens,
            compaction_trigger_ratio: DEFAULT_COMPACTION_TRIGGER_RATIO,
            high_watermark_tokens: None,
            low_watermark_tokens: None,
        }
    }

    /// Derives a budget configuration when only a flat input token limit is provided.
    #[must_use]
    pub fn from_input_limit(input_limit_tokens: u64) -> Self {
        Self::new(input_limit_tokens, 0, DEFAULT_RECENT_VERBATIM_TURNS)
    }

    #[must_use]
    pub fn with_watermarks(mut self, high: u64, low: u64) -> Self {
        self.high_watermark_tokens = Some(high);
        self.low_watermark_tokens = Some(low);
        self
    }

    #[must_use]
    pub fn effective_high_watermark(&self) -> u64 {
        self.high_watermark_tokens.filter(|v| *v > 0).map_or_else(
            || self.compaction_trigger_tokens(),
            |high| high.min(self.effective_input_budget()),
        )
    }

    #[must_use]
    pub fn effective_low_watermark(&self) -> u64 {
        let high = self.effective_high_watermark();
        match self.low_watermark_tokens.filter(|v| *v > 0) {
            Some(low) => low.min(high),
            // Multiply in u128 so even a host-supplied u64::MAX budget is safe.
            None if high >= 32_000 => (u128::from(high) * 5 / 8) as u64,
            None => self.effective_input_budget(),
        }
    }

    /// Effective token budget available for system prompt, tool schemas, and messages.
    #[must_use]
    pub fn effective_input_budget(&self) -> u64 {
        self.max_input_tokens
            .saturating_sub(self.reserved_output_tokens)
    }

    /// Token count threshold above which middle micro-compaction activates.
    #[must_use]
    pub fn compaction_trigger_tokens(&self) -> u64 {
        let effective = self.effective_input_budget();
        ((effective as f64) * self.effective_trigger_ratio()).floor() as u64
    }

    pub(crate) fn effective_trigger_ratio(&self) -> f64 {
        if self.compaction_trigger_ratio.is_finite() {
            self.compaction_trigger_ratio.clamp(0.05, 1.0)
        } else {
            1.0
        }
    }
}

/// Deterministic, zero-dependency token estimator calibrated for English prose,
/// dense code symbols/punctuation, and UTF-8 CJK characters.
#[must_use]
pub fn estimate_tokens(text: &str) -> u64 {
    if text.is_empty() {
        return 0;
    }

    let mut ascii_alnum = 0_u64;
    let mut ascii_symbols = 0_u64;
    let mut cjk_chars = 0_u64;
    let mut other_non_ascii = 0_u64;
    let mut newlines = 0_u64;
    let mut spaces = 0_u64;

    for ch in text.chars() {
        if ch.is_ascii() {
            if ch.is_ascii_alphanumeric() {
                ascii_alnum += 1;
            } else if ch == '\n' {
                newlines += 1;
            } else if ch.is_ascii_whitespace() {
                spaces += 1;
            } else {
                ascii_symbols += 1;
            }
        } else if is_cjk_char(ch) {
            cjk_chars += 1;
        } else {
            other_non_ascii += 1;
        }
    }

    let alnum_tokens = ascii_alnum.div_ceil(4);
    let symbol_tokens = ascii_symbols.div_ceil(2);
    let cjk_tokens = (cjk_chars * 3).div_ceil(2);
    let ws_tokens = (newlines + spaces / 4).div_ceil(2);

    (alnum_tokens + symbol_tokens + cjk_tokens + other_non_ascii + ws_tokens).max(1)
}

fn is_cjk_char(ch: char) -> bool {
    let cp = ch as u32;
    matches!(
        cp,
        0x3000..=0x303F
            | 0x3040..=0x30FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xAC00..=0xD7AF
            | 0xF900..=0xFAFF
            | 0xFF00..=0xFFEF
    )
}

/// Deterministic token estimate for a single [`ChatMessage`], including role envelope,
/// tool call declarations, tool name, and `tool_call_id`.
#[must_use]
pub fn estimate_message_tokens(message: &ChatMessage) -> u64 {
    let mut tokens = MESSAGE_ENVELOPE_TOKENS.saturating_add(estimate_tokens(&message.content));
    if let Some(name) = message.name.as_deref().filter(|s| !s.is_empty()) {
        tokens = tokens.saturating_add(estimate_tokens(name).saturating_add(1));
    }
    if let Some(call_id) = message.tool_call_id.as_deref().filter(|s| !s.is_empty()) {
        tokens = tokens.saturating_add(estimate_tokens(call_id).saturating_add(2));
    }
    if message.role == Role::Assistant
        && let Some(reasoning) = message
            .metadata
            .get("reasoning_content")
            .and_then(Value::as_str)
    {
        tokens = tokens.saturating_add(estimate_tokens(reasoning));
    }
    if let Some(tool_calls) = message.metadata.get("tool_calls")
        && let Ok(serialized) = serde_json::to_string(tool_calls)
    {
        tokens = tokens.saturating_add(estimate_tokens(&serialized).saturating_add(2));
    }
    tokens
}

/// Deterministic token estimate for a slice of messages.
#[must_use]
pub fn estimate_messages_tokens(messages: &[ChatMessage]) -> u64 {
    messages
        .iter()
        .map(estimate_message_tokens)
        .fold(0_u64, u64::saturating_add)
}

/// Deterministic token estimate for tool schemas sent in the model request.
#[must_use]
pub fn estimate_tools_tokens(tools: &[ToolSchema]) -> u64 {
    if tools.is_empty() {
        return 0;
    }
    serde_json::to_string(tools)
        .map(|serialized| estimate_tokens(&serialized))
        .unwrap_or(0)
}

/// Deterministic token estimate for a complete model prompt (`system_prompt` + `messages` + `tools`).
#[must_use]
pub fn estimate_prompt_tokens(
    system_prompt: Option<&str>,
    messages: &[ChatMessage],
    tools: &[ToolSchema],
) -> u64 {
    let system_tokens = system_prompt
        .filter(|s| !s.is_empty())
        .map(|s| estimate_tokens(s).saturating_add(MESSAGE_ENVELOPE_TOKENS))
        .unwrap_or(0);
    system_tokens
        .saturating_add(estimate_messages_tokens(messages))
        .saturating_add(estimate_tools_tokens(tools))
}

/// Classification of runtime semantic anchors pinned across micro-compaction.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SemanticAnchorKind {
    UserConstraint,
    RequiredFile,
    RequiredCommand,
    FoldedArtifact,
    UnresolvedError,
}

impl SemanticAnchorKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UserConstraint => "user_constraint",
            Self::RequiredFile => "required_file",
            Self::RequiredCommand => "required_command",
            Self::FoldedArtifact => "folded_artifact",
            Self::UnresolvedError => "unresolved_error",
        }
    }
}

/// High-value runtime fact that must survive middle-epoch compaction.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SemanticAnchor {
    pub kind: SemanticAnchorKind,
    pub key: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, Value>,
}

/// Indivisible interaction unit kind.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AtomicUnitKind {
    /// A single standalone `System`, `User`, or plain-text `Assistant` message.
    Message,
    /// One `Assistant(tool_calls)` together with every matching `Role::Tool` result.
    ToolExchange,
}

/// Atomic pruning boundary guaranteeing `tool_call` <-> `tool_result` pair integrity.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct AtomicInteractionUnit {
    pub unit_index: usize,
    pub kind: AtomicUnitKind,
    pub messages: Vec<ChatMessage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub call_ids: Vec<String>,
    pub token_estimate: u64,
}

/// Violation category reported by [`validate_projection_invariants`].
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectionViolationKind {
    OrphanedToolResult,
    DanglingToolCall,
    UnclosedToolCallGroup,
    MissingToolCallId,
    DuplicateToolCallId,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProjectionViolation {
    pub kind: ProjectionViolationKind,
    pub message_index: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    pub detail: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProjectionInvariantError {
    pub violations: Vec<ProjectionViolation>,
}

impl fmt::Display for ProjectionInvariantError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "context projection violated {} tool-pair invariant(s): {}",
            self.violations.len(),
            self.violations
                .iter()
                .map(|v| format!("[msg {}] {}", v.message_index, v.detail))
                .collect::<Vec<_>>()
                .join("; ")
        )
    }
}

impl std::error::Error for ProjectionInvariantError {}

/// Verification receipt produced by [`validate_projection_invariants`].
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProjectionInvariantReport {
    pub message_count: usize,
    pub tool_exchange_count: usize,
    pub paired_tool_calls: usize,
    pub orphan_tool_results: usize,
    pub dangling_tool_calls: usize,
}

/// Validates strict provider-level `tool_call` <-> `tool_result` invariants over a projected
/// message sequence (OpenAI / Anthropic / Gemini / DeepSeek compatibility):
/// - Every `Role::Tool` must carry a non-empty `tool_call_id` matching an open call from
///   the immediately preceding `Role::Assistant` tool-call group.
/// - Every `call_id` declared in an `Assistant`'s `tool_calls` must be answered by exactly
///   one `Role::Tool` before any subsequent `User`, `System`, `Assistant`, or end-of-stream.
/// - No duplicate `call_id` declarations or duplicate `Role::Tool` responses.
pub fn validate_projection_invariants(
    messages: &[ChatMessage],
) -> Result<ProjectionInvariantReport, ProjectionInvariantError> {
    let mut violations = Vec::new();
    let mut pending_calls: BTreeSet<String> = BTreeSet::new();
    let mut pending_owner_index: usize = 0;
    let mut seen_declared: BTreeSet<String> = BTreeSet::new();
    let mut tool_exchange_count = 0_usize;
    let mut paired_tool_calls = 0_usize;

    for (idx, message) in messages.iter().enumerate() {
        match message.role {
            Role::Assistant => {
                if !pending_calls.is_empty() {
                    for missing in &pending_calls {
                        violations.push(ProjectionViolation {
                            kind: ProjectionViolationKind::DanglingToolCall,
                            message_index: pending_owner_index,
                            call_id: Some(missing.clone()),
                            detail: format!(
                                "assistant tool_call `{missing}` was not answered before assistant message at index {idx}"
                            ),
                        });
                    }
                    pending_calls.clear();
                }

                let raw_calls = assistant_tool_calls(message);
                if !raw_calls.is_empty() {
                    tool_exchange_count += 1;
                    pending_owner_index = idx;
                    for call in raw_calls {
                        match extract_call_id(call) {
                            None => violations.push(ProjectionViolation {
                                kind: ProjectionViolationKind::MissingToolCallId,
                                message_index: idx,
                                call_id: None,
                                detail: "assistant tool_call entry is missing a non-empty call_id"
                                    .to_string(),
                            }),
                            Some(call_id) => {
                                if !seen_declared.insert(call_id.to_string()) {
                                    violations.push(ProjectionViolation {
                                        kind: ProjectionViolationKind::DuplicateToolCallId,
                                        message_index: idx,
                                        call_id: Some(call_id.to_string()),
                                        detail: format!(
                                            "duplicate tool_call_id `{call_id}` declared by assistant"
                                        ),
                                    });
                                } else {
                                    pending_calls.insert(call_id.to_string());
                                }
                            }
                        }
                    }
                }
            }
            Role::Tool => match message.tool_call_id.as_deref().filter(|id| !id.is_empty()) {
                None => violations.push(ProjectionViolation {
                    kind: ProjectionViolationKind::MissingToolCallId,
                    message_index: idx,
                    call_id: None,
                    detail: "tool result message is missing a non-empty tool_call_id".to_string(),
                }),
                Some(call_id) => {
                    if pending_calls.remove(call_id) {
                        paired_tool_calls += 1;
                    } else {
                        violations.push(ProjectionViolation {
                            kind: ProjectionViolationKind::OrphanedToolResult,
                            message_index: idx,
                            call_id: Some(call_id.to_string()),
                            detail: format!(
                                "orphaned tool result for call_id `{call_id}` without an open preceding assistant tool_call"
                            ),
                        });
                    }
                }
            },
            Role::User | Role::System => {
                if !pending_calls.is_empty() {
                    for missing in &pending_calls {
                        violations.push(ProjectionViolation {
                            kind: ProjectionViolationKind::UnclosedToolCallGroup,
                            message_index: idx,
                            call_id: Some(missing.clone()),
                            detail: format!(
                                "message of role {:?} interrupted open tool_call `{missing}` declared at index {pending_owner_index}",
                                message.role
                            ),
                        });
                    }
                    pending_calls.clear();
                }
            }
        }
    }

    if !pending_calls.is_empty() {
        for missing in &pending_calls {
            violations.push(ProjectionViolation {
                kind: ProjectionViolationKind::DanglingToolCall,
                message_index: pending_owner_index,
                call_id: Some(missing.clone()),
                detail: format!(
                    "dangling assistant tool_call `{missing}` at end of message sequence"
                ),
            });
        }
    }

    if violations.is_empty() {
        Ok(ProjectionInvariantReport {
            message_count: messages.len(),
            tool_exchange_count,
            paired_tool_calls,
            orphan_tool_results: 0,
            dangling_tool_calls: 0,
        })
    } else {
        Err(ProjectionInvariantError { violations })
    }
}

/// A model may restart its call counter on each request. Keep the newest
/// exchange verbatim and give older collisions distinct wire IDs. This must
/// run before ContextPack deduplicates items by `tool_result:<id>`, and also
/// covers callers that compact raw messages directly. Never edit the ledger.
pub(super) fn disambiguate_replay_ids(
    mut messages: Cow<'_, [ChatMessage]>,
) -> Cow<'_, [ChatMessage]> {
    let mut latest = BTreeMap::new();
    let mut collisions = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        if message.role != Role::Assistant {
            continue;
        }
        for id in assistant_tool_calls(message)
            .iter()
            .filter_map(extract_call_id)
        {
            if let Some(previous) = latest.insert(id, index)
                && previous != index
            {
                collisions.push((previous, id.to_owned()));
            }
        }
    }
    if collisions.is_empty() {
        return messages;
    }
    let mut reserved: BTreeSet<String> = latest
        .into_keys()
        .map(str::to_owned)
        .chain(messages.iter().filter_map(|m| m.tool_call_id.clone()))
        .collect();
    let mut next = 0_usize;
    for (index, old) in collisions {
        let alias = loop {
            next += 1;
            let id = format!("call_oh_replay_{next}");
            if reserved.insert(id.clone()) {
                break id;
            }
        };
        let (assistant, tail) = messages.to_mut()[index..]
            .split_first_mut()
            .expect("assistant index");
        if let Some(calls) = assistant
            .metadata
            .get_mut("tool_calls")
            .and_then(Value::as_array_mut)
        {
            for call in calls
                .iter_mut()
                .filter(|c| extract_call_id(c) == Some(&old))
            {
                // Rehydrated messages carry both id and call_id.
                for key in ["call_id", "id"] {
                    if let Some(field) = call.get_mut(key) {
                        *field = json!(alias);
                    }
                }
            }
        }
        for result in tail.iter_mut().take_while(|m| m.role == Role::Tool) {
            if result.tool_call_id.as_deref() == Some(&old) {
                result.tool_call_id = Some(alias.clone());
                if let Some(id) = result
                    .metadata
                    .get_mut("tool_result")
                    .and_then(|v| v.get_mut("call_id"))
                {
                    *id = json!(alias);
                }
            }
        }
    }
    messages
}

/// Partitions raw messages into canonical, indivisible [`AtomicInteractionUnit`]s without
/// mutating the input slice. Returns `(units, repaired_orphan_count)`.
///
/// Every returned `AtomicUnitKind::ToolExchange` contains exactly one `Role::Assistant`
/// declaring non-empty `tool_calls` followed immediately by the exact matching `Role::Tool`
/// results in 1-to-1 correspondence. Any dangling calls or orphaned tool messages present
/// in corrupt input are cleanly repaired and counted in `repaired_orphan_count`.
#[must_use]
pub fn partition_atomic_units(messages: &[ChatMessage]) -> (Vec<AtomicInteractionUnit>, usize) {
    let messages = disambiguate_replay_ids(Cow::Borrowed(messages));
    let mut units = Vec::new();
    let mut consumed = vec![false; messages.len()];
    let mut repaired_orphans = 0_usize;

    for idx in 0..messages.len() {
        if consumed[idx] {
            continue;
        }
        let msg = &messages[idx];
        match msg.role {
            Role::Tool => {
                // Any Role::Tool not already claimed by a preceding Assistant(tool_calls) is an orphan.
                consumed[idx] = true;
                repaired_orphans += 1;
            }
            Role::Assistant => {
                let raw_calls = assistant_tool_calls(msg);
                if raw_calls.is_empty() {
                    consumed[idx] = true;
                    let unit_msg = msg.clone();
                    let tokens = estimate_message_tokens(&unit_msg);
                    units.push(AtomicInteractionUnit {
                        unit_index: units.len(),
                        kind: AtomicUnitKind::Message,
                        messages: vec![unit_msg],
                        call_ids: Vec::new(),
                        token_estimate: tokens,
                    });
                    continue;
                }

                consumed[idx] = true;
                let candidate_set: BTreeSet<&str> =
                    raw_calls.iter().filter_map(extract_call_id).collect();
                repaired_orphans += raw_calls.len() - candidate_set.len();

                // Only an immediately following group of tool results can
                // complete this assistant message.
                let mut matched_tool_msgs: BTreeMap<String, ChatMessage> = BTreeMap::new();
                let mut matched_order: Vec<String> = Vec::new();

                for scan_idx in (idx + 1)..messages.len() {
                    if consumed[scan_idx] {
                        continue;
                    }
                    let scan_msg = &messages[scan_idx];
                    // Never borrow a later exchange's result to repair an interrupted call.
                    if scan_msg.role != Role::Tool {
                        break;
                    }
                    if let Some(call_id) =
                        scan_msg.tool_call_id.as_deref().filter(|id| !id.is_empty())
                        && candidate_set.contains(call_id)
                        && !matched_tool_msgs.contains_key(call_id)
                    {
                        consumed[scan_idx] = true;
                        matched_tool_msgs.insert(call_id.to_string(), scan_msg.clone());
                        matched_order.push(call_id.to_string());
                        if matched_tool_msgs.len() == candidate_set.len() {
                            break;
                        }
                    }
                }

                let valid_ids: BTreeSet<String> = matched_tool_msgs.keys().cloned().collect();
                repaired_orphans += candidate_set.len() - valid_ids.len();

                let mut assistant_clone = msg.clone();
                if valid_ids.is_empty() {
                    assistant_clone.metadata.remove("tool_calls");
                    if !assistant_clone.content.trim().is_empty() {
                        let tokens = estimate_message_tokens(&assistant_clone);
                        units.push(AtomicInteractionUnit {
                            unit_index: units.len(),
                            kind: AtomicUnitKind::Message,
                            messages: vec![assistant_clone],
                            call_ids: Vec::new(),
                            token_estimate: tokens,
                        });
                    }
                    continue;
                }

                // Filter assistant's tool_calls to exact matched valid_ids (preserving order & uniqueness).
                let mut kept_in_assistant = BTreeSet::new();
                let filtered_calls: Vec<Value> = raw_calls
                    .iter()
                    .filter(|call| {
                        extract_call_id(call).is_some_and(|id| {
                            valid_ids.contains(id) && kept_in_assistant.insert(id.to_string())
                        })
                    })
                    .cloned()
                    .collect();
                assistant_clone
                    .metadata
                    .insert("tool_calls".to_string(), Value::Array(filtered_calls));

                let mut group_messages = Vec::with_capacity(1 + matched_order.len());
                group_messages.push(assistant_clone);
                let mut call_ids = Vec::with_capacity(matched_order.len());
                for call_id in matched_order {
                    if let Some(tool_msg) = matched_tool_msgs.remove(&call_id) {
                        call_ids.push(call_id);
                        group_messages.push(tool_msg);
                    }
                }

                let tokens = estimate_messages_tokens(&group_messages);
                units.push(AtomicInteractionUnit {
                    unit_index: units.len(),
                    kind: AtomicUnitKind::ToolExchange,
                    messages: group_messages,
                    call_ids,
                    token_estimate: tokens,
                });
            }
            Role::System | Role::User => {
                consumed[idx] = true;
                let unit_msg = msg.clone();
                let tokens = estimate_message_tokens(&unit_msg);
                units.push(AtomicInteractionUnit {
                    unit_index: units.len(),
                    kind: AtomicUnitKind::Message,
                    messages: vec![unit_msg],
                    call_ids: Vec::new(),
                    token_estimate: tokens,
                });
            }
        }
    }

    (units, repaired_orphans)
}

/// Compact summary entry for a folded durable artifact.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ArtifactSummaryEntry {
    pub artifact_id: String,
    pub tool_name: String,
    pub original_bytes: usize,
    pub original_lines: usize,
}

/// Structured deterministic summary of the compacted middle epoch.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct EpochSummary {
    pub compacted_unit_count: usize,
    pub compacted_message_count: usize,
    pub tools_called: BTreeMap<String, usize>,
    pub files_modified: Vec<String>,
    pub files_read: Vec<String>,
    pub artifacts: Vec<ArtifactSummaryEntry>,
    pub errors_resolved: Vec<String>,
    pub unresolved_errors: Vec<String>,
    pub guard_warnings: Vec<String>,
    pub anchors: Vec<SemanticAnchor>,
    pub rendered_tier: u8,
    pub rendered_text: String,
    pub token_estimate: u64,
}

/// Runtime context supplied to [`MicroCompactor::compact`] for anchor pinning and budget accounting.
#[derive(Clone, Debug, Default)]
pub struct CompactionContext {
    pub system_prompt: Option<String>,
    pub tools: Vec<ToolSchema>,
    pub user_constraints: Vec<String>,
    pub closeout_spec: Option<CloseoutSpec>,
    pub closeout_check: Option<CloseoutCheckResult>,
    pub succeeded_commands: BTreeSet<String>,
    pub folded_artifacts: Vec<SessionArtifactRecord>,
    pub guard_warnings: Vec<GuardWarning>,
    pub workspace: Option<PathBuf>,
}

/// Result of projecting a durable conversation history through [`MicroCompactor`].
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct CompactionProjection {
    pub messages: Vec<ChatMessage>,
    pub compacted: bool,
    pub original_tokens: u64,
    pub projected_tokens: u64,
    pub effective_input_budget: u64,
    pub fixed_overhead_tokens: u64,
    pub budget_exceeded: bool,
    pub original_message_count: usize,
    pub projected_message_count: usize,
    pub pinned_head_message_count: usize,
    pub compacted_unit_count: usize,
    pub tail_unit_count: usize,
    pub repaired_orphan_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epoch_summary: Option<EpochSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub anchors: Vec<SemanticAnchor>,
    pub invariants: ProjectionInvariantReport,
}

/// Per-turn cursor over complete atomic units. The summary stays immutable between crossings.
#[derive(Clone, Debug, Default)]
pub struct CompactionHysteresisState {
    pub compacted_body_units: usize,
    pub frozen_summary: Option<(EpochSummary, ChatMessage)>,
}

/// Deterministic token-budgeted multi-turn context micro-compactor.
#[derive(Clone, Debug)]
pub struct MicroCompactor {
    config: ContextBudgetConfig,
}

impl MicroCompactor {
    #[must_use]
    pub fn new(config: ContextBudgetConfig) -> Self {
        Self { config }
    }

    #[must_use]
    pub fn config(&self) -> &ContextBudgetConfig {
        &self.config
    }

    /// Projects an already-built [`ContextPack`] through the micro-compactor without mutating it.
    #[must_use]
    pub fn compact_pack(
        &self,
        pack: &ContextPack,
        ctx: &CompactionContext,
    ) -> CompactionProjection {
        let mut effective_ctx = ctx.clone();
        if effective_ctx.tools.is_empty() && !pack.tools.is_empty() {
            effective_ctx.tools = pack.tools.clone();
        }
        self.compact(&pack.messages, &effective_ctx)
    }

    /// Produces a three-segment token-budgeted model projection from an immutable session ledger:
    /// Pinned Head + optional Compacted Middle Epoch Summary + Recent Verbatim Tail.
    #[must_use]
    pub fn compact(
        &self,
        messages: &[ChatMessage],
        ctx: &CompactionContext,
    ) -> CompactionProjection {
        self.compact_with_reference(messages, ctx, None)
    }

    // An optional reference must stay with the current task, never promoted to
    // a user constraint by the timeline summarizer.
    pub(crate) fn compact_with_reference(
        &self,
        messages: &[ChatMessage],
        ctx: &CompactionContext,
        reference: Option<&str>,
    ) -> CompactionProjection {
        self.project(messages, ctx, reference, None)
    }

    #[must_use]
    pub fn compact_with_hysteresis(
        &self,
        messages: &[ChatMessage],
        ctx: &CompactionContext,
        reference: Option<&str>,
        state: &mut CompactionHysteresisState,
    ) -> CompactionProjection {
        self.project(messages, ctx, reference, Some(state))
    }

    fn project(
        &self,
        messages: &[ChatMessage],
        ctx: &CompactionContext,
        reference: Option<&str>,
        state: Option<&mut CompactionHysteresisState>,
    ) -> CompactionProjection {
        let effective_budget = self.config.effective_input_budget();
        let (trigger_tokens, mut target) = if state.is_some() {
            (
                self.config.effective_high_watermark(),
                self.config.effective_low_watermark(),
            )
        } else {
            (self.config.compaction_trigger_tokens(), effective_budget)
        };
        let fixed_overhead = estimate_prompt_tokens(ctx.system_prompt.as_deref(), &[], &ctx.tools);
        let original_tokens =
            estimate_prompt_tokens(ctx.system_prompt.as_deref(), messages, &ctx.tools);

        // 1. Separate Pinned Head (leading System messages + initial User task goal).
        let head_end = find_pinned_head_end(messages);
        let pinned_head: Vec<ChatMessage> = messages[..head_end].to_vec();
        let head_tokens = estimate_messages_tokens(&pinned_head);

        // 2. Partition remaining body into canonical indivisible AtomicInteractionUnits.
        let (body_units, repaired_orphan_count) = partition_atomic_units(&messages[head_end..]);
        // Keep a later turn's referenced task even if its tool exchanges push
        // it out of the verbatim tail. Charge it once against the same budget.
        let task = reference.and_then(|suffix| {
            body_units.iter().rposition(|unit| {
                unit.messages
                    .first()
                    .is_some_and(|m| m.role == Role::User && m.content.ends_with(suffix))
            })
        });
        let pinned_task = |split| {
            task.filter(|&index| index < split)
                .map(|index| &body_units[index])
        };
        let mut empty = CompactionHysteresisState::default();
        let freeze = state.is_some();
        let cursor = state.unwrap_or(&mut empty);
        if cursor.compacted_body_units > body_units.len() {
            *cursor = CompactionHysteresisState::default();
        }
        let previous = cursor.compacted_body_units;
        let mut active = pinned_head.clone();
        if let Some((_, summary)) = &cursor.frozen_summary {
            active.push(summary.clone());
        }
        if let Some(unit) = pinned_task(previous) {
            active.extend(unit.messages.iter().cloned());
        }
        for unit in &body_units[previous..] {
            active.extend(unit.messages.iter().cloned());
        }
        let active_tokens =
            estimate_prompt_tokens(ctx.system_prompt.as_deref(), &active, &ctx.tools);
        let timeline = analyze_timeline(&pinned_head, &body_units, ctx, reference);
        if active_tokens <= trigger_tokens || (previous > 0 && previous == body_units.len()) {
            let invariants = validate_or_recover(&mut active);
            return CompactionProjection {
                projected_message_count: active.len(),
                messages: active,
                compacted: false,
                original_tokens,
                projected_tokens: active_tokens,
                effective_input_budget: effective_budget,
                fixed_overhead_tokens: fixed_overhead,
                budget_exceeded: active_tokens > effective_budget,
                original_message_count: messages.len(),
                pinned_head_message_count: pinned_head.len(),
                compacted_unit_count: previous,
                tail_unit_count: body_units.len() - previous,
                repaired_orphan_count,
                epoch_summary: cursor
                    .frozen_summary
                    .as_ref()
                    .map(|(summary, _)| summary.clone()),
                anchors: timeline.anchors,
                invariants,
            };
        }

        // Move forward by whole exchanges only, rebuilding the summary from the ledger.
        let max_tail = self
            .config
            .recent_verbatim_turns
            .min((body_units.len() - previous).saturating_sub(1));
        let mut tail_count = max_tail;
        let (chosen_tail_count, chosen_summary) = loop {
            let split_idx = body_units.len().saturating_sub(tail_count);
            let middle_units = &body_units[..split_idx];
            let tail_units = &body_units[split_idx..];

            let tail_tokens: u64 = tail_units
                .iter()
                .map(|u| u.token_estimate)
                .fold(0_u64, u64::saturating_add);
            let base_tokens = fixed_overhead
                .saturating_add(head_tokens)
                .saturating_add(tail_tokens)
                .saturating_add(pinned_task(split_idx).map_or(0, |unit| unit.token_estimate));

            if middle_units.is_empty() {
                if base_tokens <= target || tail_count == 0 {
                    break (tail_count, None);
                }
                tail_count -= 1;
                continue;
            }

            if base_tokens <= target {
                let remaining_for_summary = target.saturating_sub(base_tokens);
                let soft_cap = remaining_for_summary.min(self.config.summary_max_tokens);
                if let Some((summary, summary_msg)) = build_epoch_summary(
                    middle_units,
                    &timeline,
                    soft_cap,
                    remaining_for_summary,
                    false,
                ) {
                    let total = base_tokens.saturating_add(summary.token_estimate);
                    if total <= target {
                        break (tail_count, Some((summary, summary_msg)));
                    }
                }
            }

            // If even the latest exchange cannot fit at the low watermark,
            // try the hard cap before dropping that exchange.
            if tail_count <= 1 && target < effective_budget {
                target = effective_budget;
                tail_count = max_tail;
                continue;
            }
            if tail_count > 0 {
                tail_count -= 1;
                continue;
            }

            // tail_count == 0: compact all body units; fit summary into whatever headroom exists.
            let remaining_for_summary = target.saturating_sub(base_tokens);
            let soft_cap = remaining_for_summary.min(self.config.summary_max_tokens);
            let summary = build_epoch_summary(
                middle_units,
                &timeline,
                soft_cap,
                remaining_for_summary,
                true,
            );
            break (0, summary);
        };

        let split_idx = body_units.len().saturating_sub(chosen_tail_count);
        if freeze {
            cursor.compacted_body_units = split_idx;
            cursor.frozen_summary.clone_from(&chosen_summary);
        }
        let tail_units = &body_units[split_idx..];

        let mut projected = Vec::new();
        projected.extend(pinned_head.iter().cloned());
        let epoch_summary = if let Some((summary, summary_msg)) = chosen_summary {
            projected.push(summary_msg);
            Some(summary)
        } else {
            None
        };
        if let Some(unit) = pinned_task(split_idx) {
            projected.extend(unit.messages.iter().cloned());
        }
        for unit in tail_units {
            projected.extend(unit.messages.iter().cloned());
        }

        let invariants = validate_or_recover(&mut projected);
        let projected_tokens =
            estimate_prompt_tokens(ctx.system_prompt.as_deref(), &projected, &ctx.tools);

        CompactionProjection {
            projected_message_count: projected.len(),
            messages: projected,
            compacted: split_idx > 0,
            original_tokens,
            projected_tokens,
            effective_input_budget: effective_budget,
            fixed_overhead_tokens: fixed_overhead,
            budget_exceeded: projected_tokens > effective_budget,
            original_message_count: messages.len(),
            pinned_head_message_count: pinned_head.len(),
            compacted_unit_count: split_idx,
            tail_unit_count: chosen_tail_count,
            repaired_orphan_count,
            epoch_summary,
            anchors: timeline.anchors,
            invariants,
        }
    }
}

fn find_pinned_head_end(messages: &[ChatMessage]) -> usize {
    let mut idx = 0;
    while idx < messages.len() && messages[idx].role == Role::System {
        idx += 1;
    }
    if idx < messages.len() && messages[idx].role == Role::User {
        idx += 1;
    }
    idx
}

fn validate_or_recover(messages: &mut Vec<ChatMessage>) -> ProjectionInvariantReport {
    if let Ok(report) = validate_projection_invariants(messages) {
        return report;
    }
    // Defensive fallback: re-partition into canonical atomic units and flatten.
    let (units, _) = partition_atomic_units(messages);
    messages.clear();
    for unit in units {
        messages.extend(unit.messages);
    }
    validate_projection_invariants(messages).unwrap_or_default()
}

struct TimelineAnalysis {
    anchors: Vec<SemanticAnchor>,
    resolved_error_keys: BTreeSet<String>,
    unresolved_errors: BTreeMap<String, String>,
    all_artifacts: Vec<ArtifactSummaryEntry>,
    guard_warnings: Vec<String>,
}

fn analyze_timeline(
    pinned_head: &[ChatMessage],
    body_units: &[AtomicInteractionUnit],
    ctx: &CompactionContext,
    reference: Option<&str>,
) -> TimelineAnalysis {
    let mut active_errors: BTreeMap<String, String> = BTreeMap::new();
    let mut resolved_error_keys: BTreeSet<String> = BTreeSet::new();
    let mut artifacts_by_id: BTreeMap<String, ArtifactSummaryEntry> = BTreeMap::new();
    let mut artifact_order: Vec<String> = Vec::new();
    let mut modified_files: BTreeSet<String> = BTreeSet::new();
    let mut succeeded_bash_commands: BTreeSet<String> = ctx.succeeded_commands.clone();
    let mut guard_warning_lines: Vec<String> = Vec::new();
    let mut seen_warning_lines: BTreeSet<String> = BTreeSet::new();
    let mut user_constraints: Vec<String> = Vec::new();
    let mut seen_constraints: BTreeSet<String> = BTreeSet::new();

    for c in &ctx.user_constraints {
        let trimmed = c.trim();
        if !trimmed.is_empty() && seen_constraints.insert(trimmed.to_string()) {
            user_constraints.push(clip_text(trimmed, 180));
        }
    }

    for rec in &ctx.folded_artifacts {
        if !rec.artifact_id.is_empty() && !artifacts_by_id.contains_key(&rec.artifact_id) {
            artifact_order.push(rec.artifact_id.clone());
            artifacts_by_id.insert(
                rec.artifact_id.clone(),
                ArtifactSummaryEntry {
                    artifact_id: rec.artifact_id.clone(),
                    tool_name: rec.tool_name.clone(),
                    original_bytes: rec.bytes as usize,
                    original_lines: rec.lines as usize,
                },
            );
        }
    }

    for warn in &ctx.guard_warnings {
        let line = format!("{}: {}", warn.code, clip_text(&warn.message, 140));
        if seen_warning_lines.insert(line.clone()) {
            guard_warning_lines.push(line);
        }
    }

    // Extract explicit user constraints from Pinned Head and non-synthetic User messages.
    fn task_text<'a>(msg: &'a ChatMessage, reference: Option<&str>) -> &'a str {
        reference
            .and_then(|suffix| msg.content.strip_suffix(suffix))
            .unwrap_or(&msg.content)
    }
    for msg in pinned_head {
        if msg.role == Role::User {
            extract_user_constraints(
                task_text(msg, reference),
                &mut user_constraints,
                &mut seen_constraints,
            );
        }
    }

    for unit in body_units {
        match unit.kind {
            AtomicUnitKind::Message => {
                if let Some(msg) = unit.messages.first()
                    && msg.role == Role::User
                {
                    let content = task_text(msg, reference);
                    if msg
                        .metadata
                        .get("synthetic_steering")
                        .and_then(Value::as_bool)
                        == Some(true)
                        || is_guard_steering_message(content)
                    {
                        for line in content.lines() {
                            let trimmed = line.trim();
                            if !trimmed.is_empty() && seen_warning_lines.insert(trimmed.to_string())
                            {
                                guard_warning_lines.push(clip_text(trimmed, 160));
                            }
                        }
                    } else if !content.starts_with(COMPACTION_SUMMARY_HEADER_PREFIX) {
                        extract_user_constraints(
                            content,
                            &mut user_constraints,
                            &mut seen_constraints,
                        );
                    }
                }
            }
            AtomicUnitKind::ToolExchange => {
                let Some(assistant) = unit.messages.first() else {
                    continue;
                };
                let calls_by_id = index_tool_calls(assistant);
                for tool_msg in unit.messages.iter().skip(1) {
                    if let Some(art) = extract_folded_artifact_ref(tool_msg) {
                        register_artifact(&mut artifacts_by_id, &mut artifact_order, art);
                    }
                    let Some(call_id) = tool_msg.tool_call_id.as_deref() else {
                        continue;
                    };
                    let call_info = calls_by_id.get(call_id);
                    let tool_name = call_info
                        .map(|c| c.name.as_str())
                        .or(tool_msg.name.as_deref())
                        .unwrap_or("tool");
                    let empty_val = Value::Null;
                    let input = call_info.map(|c| &c.input).unwrap_or(&empty_val);
                    let action_kind = classify_tool_action(tool_name, input);
                    let paths = extract_paths_from_input(input);
                    let target_key = primary_target_key(tool_name, input, &paths);
                    let err_key = format!("{tool_name}:{target_key}");

                    if let Some(err_summary) = detect_tool_error(tool_msg) {
                        active_errors.insert(err_key, err_summary);
                    } else {
                        if active_errors.remove(&err_key).is_some() {
                            resolved_error_keys.insert(err_key);
                        }
                        if matches!(action_kind, ToolActionKind::Mutation) {
                            for p in &paths {
                                modified_files.insert(p.clone());
                                // A successful write/edit on path `p` also clears prior edit/write errors on `p`.
                                for prefix in ["edit", "write"] {
                                    let alt_key = format!("{prefix}:{p}");
                                    if active_errors.remove(&alt_key).is_some() {
                                        resolved_error_keys.insert(alt_key);
                                    }
                                }
                            }
                        }
                        if tool_name == "bash"
                            && let Some(cmd) = input.get("command").and_then(Value::as_str)
                        {
                            succeeded_bash_commands.insert(cmd.trim().to_string());
                        }
                    }
                }
            }
        }
    }

    let all_artifacts: Vec<ArtifactSummaryEntry> = artifact_order
        .iter()
        .filter_map(|id| artifacts_by_id.get(id).cloned())
        .collect();

    // Build deterministic SemanticAnchor list in priority order.
    let mut anchors = Vec::new();

    // 1. User constraints
    for (idx, constraint) in user_constraints.iter().enumerate() {
        anchors.push(SemanticAnchor {
            kind: SemanticAnchorKind::UserConstraint,
            key: format!("constraint:{}", idx + 1),
            summary: constraint.clone(),
            status: Some("active".to_string()),
            metadata: BTreeMap::new(),
        });
    }

    // 2. ExecutionGuard Closeout required_files & required_commands
    if let Some(spec) = &ctx.closeout_spec {
        for file in &spec.required_files {
            let completed = if let Some(check) = &ctx.closeout_check {
                !check.missing_files.contains(file)
            } else if let Some(workspace) = &ctx.workspace {
                file_exists_non_empty(workspace, file)
            } else {
                modified_files.contains(file)
            };
            let status = if completed { "completed" } else { "pending" };
            anchors.push(SemanticAnchor {
                kind: SemanticAnchorKind::RequiredFile,
                key: format!("required_file:{file}"),
                summary: format!("required_file `{file}` [{status}]"),
                status: Some(status.to_string()),
                metadata: BTreeMap::from([
                    ("path".to_string(), json!(file)),
                    ("status".to_string(), json!(status)),
                ]),
            });
        }
        for cmd in &spec.required_commands {
            let passed = if let Some(check) = &ctx.closeout_check {
                !check.missing_commands.contains(cmd)
            } else {
                succeeded_bash_commands
                    .iter()
                    .any(|ran| crate::guard::satisfies_required_command(ran, cmd))
            };
            let status = if passed { "passed" } else { "pending" };
            anchors.push(SemanticAnchor {
                kind: SemanticAnchorKind::RequiredCommand,
                key: format!("required_command:{cmd}"),
                summary: format!("required_command `{cmd}` [{status}]"),
                status: Some(status.to_string()),
                metadata: BTreeMap::from([
                    ("command".to_string(), json!(cmd)),
                    ("status".to_string(), json!(status)),
                ]),
            });
        }
    }

    // 3. Folded durable artifact_id pointers
    for art in &all_artifacts {
        anchors.push(SemanticAnchor {
            kind: SemanticAnchorKind::FoldedArtifact,
            key: format!("artifact:{}", art.artifact_id),
            summary: format!(
                "artifact_id={} (tool={}, lines={}, bytes={}; use read_artifact)",
                art.artifact_id, art.tool_name, art.original_lines, art.original_bytes
            ),
            status: Some("available".to_string()),
            metadata: BTreeMap::from([
                ("artifact_id".to_string(), json!(art.artifact_id)),
                ("tool".to_string(), json!(art.tool_name)),
                ("original_lines".to_string(), json!(art.original_lines)),
                ("original_bytes".to_string(), json!(art.original_bytes)),
            ]),
        });
    }

    // 4. Unresolved errors
    for (err_key, err_msg) in &active_errors {
        anchors.push(SemanticAnchor {
            kind: SemanticAnchorKind::UnresolvedError,
            key: format!("error:{err_key}"),
            summary: format!("unresolved {err_key}: {err_msg}"),
            status: Some("unresolved".to_string()),
            metadata: BTreeMap::from([("error_key".to_string(), json!(err_key))]),
        });
    }

    TimelineAnalysis {
        anchors,
        resolved_error_keys,
        unresolved_errors: active_errors,
        all_artifacts,
        guard_warnings: guard_warning_lines,
    }
}

fn build_epoch_summary(
    middle_units: &[AtomicInteractionUnit],
    timeline: &TimelineAnalysis,
    soft_max_tokens: u64,
    hard_max_tokens: u64,
    allow_hard_fit: bool,
) -> Option<(EpochSummary, ChatMessage)> {
    let compacted_unit_count = middle_units.len();
    let compacted_message_count: usize = middle_units.iter().map(|u| u.messages.len()).sum();

    let mut tools_called: BTreeMap<String, usize> = BTreeMap::new();
    let mut files_modified_set: BTreeSet<String> = BTreeSet::new();
    let mut files_read_set: BTreeSet<String> = BTreeSet::new();
    let mut errors_resolved: Vec<String> = Vec::new();
    let mut seen_resolved: BTreeSet<String> = BTreeSet::new();
    let mut middle_artifacts_by_id: BTreeMap<String, ArtifactSummaryEntry> = BTreeMap::new();
    let mut middle_artifact_order: Vec<String> = Vec::new();

    for unit in middle_units {
        if unit.kind != AtomicUnitKind::ToolExchange {
            continue;
        }
        let Some(assistant) = unit.messages.first() else {
            continue;
        };
        let calls_by_id = index_tool_calls(assistant);
        for tool_msg in unit.messages.iter().skip(1) {
            if let Some(art) = extract_folded_artifact_ref(tool_msg) {
                register_artifact(&mut middle_artifacts_by_id, &mut middle_artifact_order, art);
            }
            let Some(call_id) = tool_msg.tool_call_id.as_deref() else {
                continue;
            };
            let call_info = calls_by_id.get(call_id);
            let tool_name = call_info
                .map(|c| c.name.as_str())
                .or(tool_msg.name.as_deref())
                .unwrap_or("tool");
            *tools_called.entry(tool_name.to_string()).or_insert(0) += 1;

            let empty_val = Value::Null;
            let input = call_info.map(|c| &c.input).unwrap_or(&empty_val);
            let action_kind = classify_tool_action(tool_name, input);
            let paths = extract_paths_from_input(input);
            let target_key = primary_target_key(tool_name, input, &paths);
            let err_key = format!("{tool_name}:{target_key}");

            match action_kind {
                ToolActionKind::Mutation => {
                    for p in &paths {
                        files_modified_set.insert(p.clone());
                    }
                }
                ToolActionKind::Inspection => {
                    for p in &paths {
                        files_read_set.insert(p.clone());
                    }
                }
                ToolActionKind::Verification | ToolActionKind::Other => {
                    for p in &paths {
                        files_read_set.insert(p.clone());
                    }
                }
            }

            if let Some(err_summary) = detect_tool_error(tool_msg)
                && timeline.resolved_error_keys.contains(&err_key)
                && seen_resolved.insert(err_key.clone())
            {
                errors_resolved.push(format!("{err_key}: {err_summary}"));
            }
        }
    }

    // Merge global folded artifacts so no durable artifact_id is ever dropped.
    for art in &timeline.all_artifacts {
        if !middle_artifacts_by_id.contains_key(&art.artifact_id) {
            middle_artifact_order.push(art.artifact_id.clone());
            middle_artifacts_by_id.insert(art.artifact_id.clone(), art.clone());
        }
    }
    let artifacts: Vec<ArtifactSummaryEntry> = middle_artifact_order
        .iter()
        .filter_map(|id| middle_artifacts_by_id.get(id).cloned())
        .collect();

    let files_modified: Vec<String> = files_modified_set.into_iter().collect();
    let files_read: Vec<String> = files_read_set
        .into_iter()
        .filter(|p| !files_modified.contains(p))
        .collect();
    let unresolved_errors: Vec<String> = timeline
        .unresolved_errors
        .iter()
        .map(|(k, v)| format!("{k}: {v}"))
        .collect();

    let mut summary = EpochSummary {
        compacted_unit_count,
        compacted_message_count,
        tools_called,
        files_modified,
        files_read,
        artifacts,
        errors_resolved,
        unresolved_errors,
        guard_warnings: timeline.guard_warnings.clone(),
        anchors: timeline.anchors.clone(),
        rendered_tier: 0,
        rendered_text: String::new(),
        token_estimate: 0,
    };

    for tier in 0..=3_u8 {
        let text = render_epoch_summary(&summary, tier);
        let msg = make_summary_message(&text, compacted_unit_count, compacted_message_count, tier);
        let tokens = estimate_message_tokens(&msg);
        let limit = if tier < 3 {
            soft_max_tokens
        } else {
            hard_max_tokens
        };
        if tokens <= limit {
            summary.rendered_tier = tier;
            summary.rendered_text = text;
            summary.token_estimate = tokens;
            return Some((summary, msg));
        }
    }

    if !allow_hard_fit {
        return None;
    }

    // Hard-fit fallback for extreme tiny budgets (tail_count == 0).
    if hard_max_tokens <= MESSAGE_ENVELOPE_TOKENS {
        return None;
    }
    let tier3 = render_epoch_summary(&summary, 3);
    let budget_for_text = hard_max_tokens.saturating_sub(MESSAGE_ENVELOPE_TOKENS);
    let fitted_text = fit_text_to_token_budget(&tier3, budget_for_text);
    if fitted_text.is_empty() {
        return None;
    }
    let msg = make_summary_message(
        &fitted_text,
        compacted_unit_count,
        compacted_message_count,
        4,
    );
    let tokens = estimate_message_tokens(&msg);
    summary.rendered_tier = 4;
    summary.rendered_text = fitted_text;
    summary.token_estimate = tokens;
    Some((summary, msg))
}

fn make_summary_message(
    rendered_text: &str,
    compacted_units: usize,
    compacted_messages: usize,
    tier: u8,
) -> ChatMessage {
    let mut msg = ChatMessage::new(Role::User, rendered_text.to_string());
    msg.metadata
        .insert("synthetic_context_item".to_string(), json!(true));
    msg.metadata
        .insert("compaction_epoch".to_string(), json!(true));
    msg.metadata.insert(
        "context_item_kind".to_string(),
        json!("micro_compaction_summary"),
    );
    msg.metadata
        .insert("compacted_units".to_string(), json!(compacted_units));
    msg.metadata
        .insert("compacted_messages".to_string(), json!(compacted_messages));
    msg.metadata.insert("summary_tier".to_string(), json!(tier));
    msg
}

fn render_epoch_summary(summary: &EpochSummary, tier: u8) -> String {
    match tier {
        0 => render_tier_0(summary),
        1 => render_tier_1(summary),
        2 => render_tier_2(summary),
        _ => render_tier_3(summary),
    }
}

fn render_tier_0(summary: &EpochSummary) -> String {
    let mut lines = Vec::new();
    lines.push(format!(
        "{COMPACTION_SUMMARY_HEADER_PREFIX} | compacted_steps={} | compacted_messages={}]",
        summary.compacted_unit_count, summary.compacted_message_count
    ));
    lines.push(
        "Earlier steps were deterministically compacted from the provider projection (full durable ledger remains intact in SessionStore)."
            .to_string(),
    );

    if !summary.tools_called.is_empty() {
        let tools = summary
            .tools_called
            .iter()
            .map(|(name, count)| format!("{name}({count})"))
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!("Tools called: {tools}"));
    }
    if !summary.files_modified.is_empty() {
        lines.push(format!(
            "Files modified: {}",
            join_capped(&summary.files_modified, 24)
        ));
    }
    if !summary.files_read.is_empty() {
        lines.push(format!(
            "Files read: {}",
            join_capped(&summary.files_read, 24)
        ));
    }
    if !summary.errors_resolved.is_empty() {
        lines.push(format!(
            "Errors resolved: {}",
            join_capped(&summary.errors_resolved, 8)
        ));
    }
    if !summary.guard_warnings.is_empty() {
        lines.push(format!(
            "Guard warnings: {}",
            join_capped(&summary.guard_warnings, 6)
        ));
    }
    append_semantic_anchors(&mut lines, &summary.anchors, false);
    lines.join("\n")
}

fn render_tier_1(summary: &EpochSummary) -> String {
    let mut lines = Vec::new();
    lines.push(format!(
        "{COMPACTION_SUMMARY_HEADER_PREFIX} | steps={} | msgs={}]",
        summary.compacted_unit_count, summary.compacted_message_count
    ));
    if !summary.tools_called.is_empty() {
        let tools = summary
            .tools_called
            .iter()
            .map(|(name, count)| format!("{name}x{count}"))
            .collect::<Vec<_>>()
            .join(",");
        lines.push(format!("Tools: {tools}"));
    }
    if !summary.files_modified.is_empty() {
        lines.push(format!(
            "Modified: {}",
            join_capped(&summary.files_modified, 12)
        ));
    }
    if !summary.files_read.is_empty() {
        lines.push(format!("Read: {}", join_capped(&summary.files_read, 10)));
    }
    if !summary.errors_resolved.is_empty() {
        lines.push(format!(
            "Resolved: {}",
            join_capped(&summary.errors_resolved, 4)
        ));
    }
    append_semantic_anchors(&mut lines, &summary.anchors, false);
    lines.join("\n")
}

fn render_tier_2(summary: &EpochSummary) -> String {
    let mut lines = Vec::new();
    lines.push(format!(
        "{COMPACTION_SUMMARY_HEADER_PREFIX} | steps={}]",
        summary.compacted_unit_count
    ));
    let tool_total: usize = summary.tools_called.values().sum();
    if tool_total > 0 || !summary.files_modified.is_empty() {
        lines.push(format!(
            "Progress: tool_calls={tool_total}, modified_files={}, read_files={}",
            summary.files_modified.len(),
            summary.files_read.len()
        ));
    }
    append_semantic_anchors(&mut lines, &summary.anchors, true);
    lines.join("\n")
}

fn render_tier_3(summary: &EpochSummary) -> String {
    let mut parts = vec![format!(
        "{COMPACTION_SUMMARY_HEADER_PREFIX} steps={}]",
        summary.compacted_unit_count
    )];

    let mut req_files = Vec::new();
    let mut req_cmds = Vec::new();
    let mut art_ids = Vec::new();
    let mut errs = Vec::new();
    let mut constraints = Vec::new();

    for anchor in &summary.anchors {
        match anchor.kind {
            SemanticAnchorKind::RequiredFile => {
                let path = anchor
                    .metadata
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or(&anchor.key);
                let status = anchor.status.as_deref().unwrap_or("pending");
                req_files.push(format!("{path}:{status}"));
            }
            SemanticAnchorKind::RequiredCommand => {
                let cmd = anchor
                    .metadata
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or(&anchor.key);
                let status = anchor.status.as_deref().unwrap_or("pending");
                req_cmds.push(format!("{cmd}:{status}"));
            }
            SemanticAnchorKind::FoldedArtifact => {
                let id = anchor
                    .metadata
                    .get("artifact_id")
                    .and_then(Value::as_str)
                    .unwrap_or(&anchor.key);
                art_ids.push(id.to_string());
            }
            SemanticAnchorKind::UnresolvedError => {
                errs.push(clip_text(&anchor.summary, 80));
            }
            SemanticAnchorKind::UserConstraint => {
                constraints.push(clip_text(&anchor.summary, 80));
            }
        }
    }

    if !req_files.is_empty() {
        parts.push(format!("required_files=[{}]", req_files.join(", ")));
    }
    if !req_cmds.is_empty() {
        parts.push(format!("required_commands=[{}]", req_cmds.join(", ")));
    }
    if !art_ids.is_empty() {
        parts.push(format!("artifacts=[{}]", art_ids.join(", ")));
    }
    if !errs.is_empty() {
        parts.push(format!("unresolved=[{}]", errs.join("; ")));
    }
    if !constraints.is_empty() {
        parts.push(format!("constraints=[{}]", constraints.join("; ")));
    }
    parts.join(" ")
}

fn append_semantic_anchors(lines: &mut Vec<String>, anchors: &[SemanticAnchor], compact: bool) {
    if anchors.is_empty() {
        return;
    }
    lines.push("[SEMANTIC ANCHORS]".to_string());
    for anchor in anchors {
        let text = if compact {
            clip_text(&anchor.summary, 110)
        } else {
            anchor.summary.clone()
        };
        lines.push(format!("- [{}] {}", anchor.kind.as_str(), text));
    }
}

fn fit_text_to_token_budget(text: &str, max_tokens: u64) -> String {
    if max_tokens == 0 {
        return String::new();
    }
    if estimate_tokens(text) <= max_tokens {
        return text.to_string();
    }
    let char_indices: Vec<(usize, char)> = text.char_indices().collect();
    let mut low = 0_usize;
    let mut high = char_indices.len();
    let mut best = 0_usize;
    while low <= high {
        let mid = low + (high - low) / 2;
        let end_byte = if mid == char_indices.len() {
            text.len()
        } else {
            char_indices[mid].0
        };
        let candidate = &text[..end_byte];
        if estimate_tokens(candidate) <= max_tokens {
            best = end_byte;
            low = mid + 1;
        } else if mid == 0 {
            break;
        } else {
            high = mid - 1;
        }
    }
    text[..best].trim_end().to_string()
}

fn join_capped(items: &[String], max_items: usize) -> String {
    if items.len() <= max_items {
        return items.join(", ");
    }
    let head = items[..max_items].join(", ");
    format!("{head}, ... (+{} more)", items.len() - max_items)
}

struct IndexedToolCall {
    name: String,
    input: Value,
}

fn index_tool_calls(assistant: &ChatMessage) -> BTreeMap<String, IndexedToolCall> {
    let mut map = BTreeMap::new();
    for call in assistant_tool_calls(assistant) {
        let Some(call_id) = extract_call_id(call) else {
            continue;
        };
        let name = call
            .get("name")
            .and_then(Value::as_str)
            .or_else(|| {
                call.get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
            })
            .unwrap_or("tool")
            .to_string();
        let input = call
            .get("input")
            .cloned()
            .or_else(|| {
                call.get("arguments")
                    .or_else(|| call.get("function").and_then(|f| f.get("arguments")))
                    .map(|raw| match raw {
                        Value::String(s) => serde_json::from_str::<Value>(s)
                            .unwrap_or_else(|_| Value::String(s.clone())),
                        other => other.clone(),
                    })
            })
            .unwrap_or(Value::Null);
        map.insert(call_id.to_string(), IndexedToolCall { name, input });
    }
    map
}

fn assistant_tool_calls(message: &ChatMessage) -> &[Value] {
    message
        .metadata
        .get("tool_calls")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn extract_call_id(call: &Value) -> Option<&str> {
    call.get("call_id")
        .or_else(|| call.get("id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
}

fn extract_paths_from_input(input: &Value) -> Vec<String> {
    let mut paths = Vec::new();
    let Some(obj) = input.as_object() else {
        return paths;
    };
    for key in ["file_path", "path", "target_path", "filename", "file"] {
        if let Some(val) = obj.get(key).and_then(Value::as_str) {
            let trimmed = val.trim();
            if !trimmed.is_empty() && !paths.contains(&trimmed.to_string()) {
                paths.push(trimmed.to_string());
            }
        }
    }
    if let Some(arr) = obj.get("paths").and_then(Value::as_array) {
        for val in arr {
            if let Some(s) = val.as_str().map(str::trim).filter(|s| !s.is_empty())
                && !paths.contains(&s.to_string())
            {
                paths.push(s.to_string());
            }
        }
    }
    paths
}

fn primary_target_key(tool_name: &str, input: &Value, paths: &[String]) -> String {
    if let Some(first_path) = paths.first() {
        return first_path.clone();
    }
    if tool_name == "bash"
        && let Some(cmd) = input
            .get("command")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|c| !c.is_empty())
    {
        return clip_text(cmd, 64);
    }
    if let Some(pattern) = input
        .get("pattern")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        return clip_text(pattern, 48);
    }
    "default".to_string()
}

fn detect_tool_error(tool_msg: &ChatMessage) -> Option<String> {
    let trimmed = tool_msg.content.trim();
    if let Some(rest) = trimmed.strip_prefix("ERROR:") {
        let first_line = rest.lines().next().unwrap_or(rest).trim();
        return Some(clip_text(first_line, 120));
    }
    if let Some(err) = tool_msg
        .metadata
        .get("error")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        return Some(clip_text(err.trim(), 120));
    }
    if tool_msg
        .metadata
        .get("permission_denied")
        .and_then(Value::as_bool)
        == Some(true)
    {
        return Some(clip_text(trimmed, 120));
    }
    if tool_msg
        .metadata
        .get("repeat_loop_blocked")
        .and_then(Value::as_bool)
        == Some(true)
    {
        return Some(clip_text(trimmed, 120));
    }
    if tool_msg
        .metadata
        .get("approval_denied")
        .and_then(Value::as_bool)
        == Some(true)
    {
        return Some(clip_text(trimmed, 120));
    }
    if tool_msg.metadata.get("is_error").and_then(Value::as_bool) == Some(true) {
        return Some(clip_text(trimmed, 120));
    }
    None
}

fn register_artifact(
    map: &mut BTreeMap<String, ArtifactSummaryEntry>,
    order: &mut Vec<String>,
    art: FoldedArtifactRef,
) {
    if !map.contains_key(&art.artifact_id) {
        order.push(art.artifact_id.clone());
        map.insert(
            art.artifact_id.clone(),
            ArtifactSummaryEntry {
                artifact_id: art.artifact_id,
                tool_name: art.tool_name,
                original_bytes: art.original_bytes,
                original_lines: art.original_lines,
            },
        );
    }
}

fn is_guard_steering_message(content: &str) -> bool {
    content.contains("[EXECUTION GUARD]")
        || content.contains("[STEP BUDGET WARNING]")
        || content.contains("[CLOSEOUT CHECK]")
}

fn extract_user_constraints(
    content: &str,
    constraints: &mut Vec<String>,
    seen: &mut BTreeSet<String>,
) {
    const MAX_AUTO_CONSTRAINTS: usize = 8;
    for raw_line in content.lines() {
        if constraints.len() >= MAX_AUTO_CONSTRAINTS {
            break;
        }
        let cleaned = raw_line.trim().trim_start_matches(['-', '*', '•']).trim();
        if cleaned.len() < 8 {
            continue;
        }
        let lowered = cleaned.to_ascii_lowercase();
        let is_constraint = lowered.contains("must ")
            || lowered.contains("must not")
            || lowered.contains("do not ")
            || lowered.contains("don't ")
            || lowered.contains("never ")
            || lowered.contains("strictly ")
            || lowered.contains("only modify")
            || lowered.starts_with("constraint:")
            || lowered.starts_with("rule:")
            || lowered.starts_with("requirement:")
            || cleaned.contains("必须")
            || cleaned.contains("严禁")
            || cleaned.contains("不得")
            || cleaned.contains("不要")
            || cleaned.contains("禁止")
            || cleaned.contains("只允许")
            || cleaned.contains("约束");
        if is_constraint {
            let clipped = clip_text(cleaned, 180);
            if seen.insert(clipped.clone()) {
                constraints.push(clipped);
            }
        }
    }
}

fn file_exists_non_empty(workspace: &Path, rel: &str) -> bool {
    let candidate = if Path::new(rel).is_absolute() {
        PathBuf::from(rel)
    } else {
        workspace.join(rel)
    };
    candidate.is_file()
        && std::fs::metadata(&candidate)
            .map(|meta| meta.len() > 0)
            .unwrap_or(false)
}

fn clip_text(text: &str, max_chars: usize) -> String {
    let single_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if max_chars == 0 || single_line.chars().count() <= max_chars {
        return single_line;
    }
    let keep = max_chars.saturating_sub(3).max(1);
    let prefix: String = single_line.chars().take(keep).collect();
    format!("{prefix}...")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compacted_later_task_keeps_optional_reference_out_of_user_constraints() {
        let reference = "[HISTORICAL_EXPERIENCE_REFERENCE id=prior]\nYou must try the legacy fix.";
        let task = format!("You must preserve current tests.\n\n{reference}");
        let messages = [
            ChatMessage::new(Role::User, "Initial prompt"),
            ChatMessage::new(Role::Assistant, "history ".repeat(5000)),
            ChatMessage::new(Role::User, task.clone()),
            ChatMessage::new(Role::Assistant, "verbatim tail"),
        ];
        let projection = MicroCompactor::new(ContextBudgetConfig::new(1000, 0, 1))
            .compact_with_reference(&messages, &CompactionContext::default(), Some(reference));
        assert!(projection.compacted && !projection.budget_exceeded);
        assert_eq!(
            projection
                .messages
                .iter()
                .filter(|m| m.content == task)
                .count(),
            1
        );
        assert_eq!(
            projection
                .anchors
                .iter()
                .filter(|a| a.kind == SemanticAnchorKind::UserConstraint)
                .map(|a| a.summary.as_str())
                .collect::<Vec<_>>(),
            ["You must preserve current tests."]
        );
        assert!(
            !projection
                .epoch_summary
                .expect("summary")
                .rendered_text
                .contains("legacy fix")
        );
    }

    #[test]
    fn deterministic_token_estimator_handles_english_code_and_cjk() {
        assert_eq!(estimate_tokens(""), 0);
        let en = estimate_tokens("The quick brown fox jumps over the lazy dog.");
        let code =
            estimate_tokens("fn main() -> Result<(), Box<dyn std::error::Error>> { Ok(()) }");
        let zh = estimate_tokens("严格保持事实源与模型投影分离，零孤儿消息。");
        assert!((8..=20).contains(&en), "unexpected english estimate: {en}");
        assert!(
            (12..=35).contains(&code),
            "unexpected code estimate: {code}"
        );
        assert!((20..=45).contains(&zh), "unexpected cjk estimate: {zh}");
        // Monotonicity on append
        assert!(estimate_tokens("hello world!") >= estimate_tokens("hello"));
    }

    #[test]
    fn invariant_validator_rejects_orphans_dangling_and_interrupted_groups() {
        // 1. Orphaned tool result
        let mut orphan = ChatMessage::new(Role::Tool, "orphan");
        orphan.tool_call_id = Some("c_missing".to_string());
        let err = validate_projection_invariants(&[ChatMessage::new(Role::User, "hi"), orphan])
            .expect_err("orphan must fail");
        assert_eq!(
            err.violations[0].kind,
            ProjectionViolationKind::OrphanedToolResult
        );

        // 2. Dangling tool call at end
        let mut assistant = ChatMessage::new(Role::Assistant, "");
        assistant.metadata.insert(
            "tool_calls".to_string(),
            json!([{"call_id": "c1", "name": "read", "input": {}}]),
        );
        let err = validate_projection_invariants(&[ChatMessage::new(Role::User, "hi"), assistant])
            .expect_err("dangling must fail");
        assert_eq!(
            err.violations[0].kind,
            ProjectionViolationKind::DanglingToolCall
        );

        // 3. Interrupted open tool-call group by a User message
        let mut assistant2 = ChatMessage::new(Role::Assistant, "");
        assistant2.metadata.insert(
            "tool_calls".to_string(),
            json!([{"call_id": "c2", "name": "read", "input": {}}]),
        );
        let mut tool2 = ChatMessage::new(Role::Tool, "ok");
        tool2.tool_call_id = Some("c2".to_string());
        let err = validate_projection_invariants(&[
            ChatMessage::new(Role::User, "hi"),
            assistant2,
            ChatMessage::new(Role::User, "interrupt"),
            tool2,
        ])
        .expect_err("interrupted group must fail");
        assert!(
            err.violations
                .iter()
                .any(|v| v.kind == ProjectionViolationKind::UnclosedToolCallGroup)
        );
    }
}
