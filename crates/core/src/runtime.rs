//! Unified `AgentRuntime` loop shared by CLI (`openharness run`), HTTP/SSE Sidecar
//! (`openharness serve`), and Rust embedders.

use std::{
    collections::{BTreeMap, VecDeque},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use openharness_protocol::{
    ApprovalDecision, ApprovalRequestRecord, ChatMessage, PermissionManager, PermissionRuleset,
    Role, SidecarEvent, ToolCall, ToolResult, ToolSchema, Usage, pattern_for,
};
use openharness_provider::{ProviderRequestConfig, ProviderStepResponse, call_provider_step};
use openharness_session::{
    FileSessionStore, Session, SessionArtifactRecord, SessionEventOptions, SessionStatus,
    StartRunOptions,
};
use openharness_tools::{ToolContext, Toolkit};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    ContextPackBuildOptions, ContextPackBuilder, ContextPackInput,
    compaction::{CompactionContext, ContextBudgetConfig, MicroCompactor},
    folding::{ToolOutputFoldConfig, enforce_tool_pair_integrity, fold_tool_output},
    guard::{
        CloseoutStatus, ExecutionGuard, ExecutionGuardConfig, GuardMetricsSnapshot, GuardWarning,
        ToolCallGuardDecision,
    },
};

pub trait ModelDriver: Send {
    fn step(
        &mut self,
        system_prompt: Option<&str>,
        messages: &[ChatMessage],
        tools: &[ToolSchema],
    ) -> Result<ProviderStepResponse, String>;
}

/// Live HTTP provider driver using `openharness-provider`.
pub struct HttpModelDriver {
    pub config: ProviderRequestConfig,
}

impl HttpModelDriver {
    #[must_use]
    pub fn new(config: ProviderRequestConfig) -> Self {
        Self { config }
    }
}

impl ModelDriver for HttpModelDriver {
    fn step(
        &mut self,
        system_prompt: Option<&str>,
        messages: &[ChatMessage],
        tools: &[ToolSchema],
    ) -> Result<ProviderStepResponse, String> {
        call_provider_step(&self.config, system_prompt, messages, tools)
    }
}

/// Deterministic scripted driver for tests and offline reproducible examples.
pub struct ScriptedModelDriver {
    steps: VecDeque<Result<ProviderStepResponse, String>>,
    pub seen_messages: Vec<Vec<ChatMessage>>,
    pub seen_tool_names: Vec<Vec<String>>,
}

impl ScriptedModelDriver {
    #[must_use]
    pub fn new(steps: Vec<ProviderStepResponse>) -> Self {
        Self {
            steps: steps.into_iter().map(Ok).collect(),
            seen_messages: Vec::new(),
            seen_tool_names: Vec::new(),
        }
    }

    #[must_use]
    pub fn from_results(steps: Vec<Result<ProviderStepResponse, String>>) -> Self {
        Self {
            steps: steps.into(),
            seen_messages: Vec::new(),
            seen_tool_names: Vec::new(),
        }
    }
}

impl ModelDriver for ScriptedModelDriver {
    fn step(
        &mut self,
        _system_prompt: Option<&str>,
        messages: &[ChatMessage],
        tools: &[ToolSchema],
    ) -> Result<ProviderStepResponse, String> {
        self.seen_messages.push(messages.to_vec());
        self.seen_tool_names
            .push(tools.iter().map(|t| t.name.clone()).collect());
        self.steps.pop_front().unwrap_or_else(|| {
            Ok(ProviderStepResponse {
                text: "Done.".to_string(),
                tool_calls: Vec::new(),
                finish_reason: "stop".to_string(),
                usage: Usage::default(),
                events: Vec::new(),
            })
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApprovalOutcome {
    Approved,
    Denied(String),
    Cancelled,
}

/// Hook invoked whenever a tool call hits `PermissionAction::Ask`.
pub trait ApprovalGate: Send {
    fn request_approval(&mut self, request: ApprovalRequestRecord) -> ApprovalOutcome;
}

/// Non-interactive fail-closed gate that denies any tool requiring approval.
pub struct DenyAllApprovalGate;

impl ApprovalGate for DenyAllApprovalGate {
    fn request_approval(&mut self, request: ApprovalRequestRecord) -> ApprovalOutcome {
        ApprovalOutcome::Denied(format!(
            "tool `{}` requires interactive approval (running non-interactively)",
            request.tool_name
        ))
    }
}

/// Permissive gate for trusted automation (`--yes`).
pub struct AllowAllApprovalGate;

impl ApprovalGate for AllowAllApprovalGate {
    fn request_approval(&mut self, _request: ApprovalRequestRecord) -> ApprovalOutcome {
        ApprovalOutcome::Approved
    }
}

/// Closure-backed approval gate (used by HTTP/SSE sidecar to pause & resume turns).
pub struct FnApprovalGate<F>(pub F);

impl<F> ApprovalGate for FnApprovalGate<F>
where
    F: FnMut(ApprovalRequestRecord) -> ApprovalOutcome + Send,
{
    fn request_approval(&mut self, request: ApprovalRequestRecord) -> ApprovalOutcome {
        (self.0)(request)
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct TurnConfig {
    pub workspace: PathBuf,
    pub session_id: String,
    pub turn_id: String,
    pub prompt: String,
    #[serde(default)]
    pub system_prompt: Option<String>,
    #[serde(default)]
    pub provider_name: String,
    #[serde(default)]
    pub model_id: String,
    #[serde(default)]
    pub guard: ExecutionGuardConfig,
    #[serde(default)]
    pub fold: ToolOutputFoldConfig,
    #[serde(default)]
    pub context_token_budget: Option<u64>,
    #[serde(default)]
    pub compaction: Option<ContextBudgetConfig>,
    #[serde(default = "default_permission_ruleset")]
    pub permission_ruleset: PermissionRuleset,
}

fn default_permission_ruleset() -> PermissionRuleset {
    PermissionRuleset::PlanOnly
}

impl TurnConfig {
    #[must_use]
    pub fn new(
        workspace: impl Into<PathBuf>,
        session_id: impl Into<String>,
        turn_id: impl Into<String>,
        prompt: impl Into<String>,
    ) -> Self {
        Self {
            workspace: workspace.into(),
            session_id: session_id.into(),
            turn_id: turn_id.into(),
            prompt: prompt.into(),
            system_prompt: None,
            provider_name: "openai".to_string(),
            model_id: "gpt-4o-mini".to_string(),
            guard: ExecutionGuardConfig::default(),
            fold: ToolOutputFoldConfig::default(),
            context_token_budget: None,
            compaction: None,
            permission_ruleset: PermissionRuleset::PlanOnly,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    Completed,
    Incomplete,
    Failed,
    Cancelled,
}

impl TurnStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Incomplete => "incomplete",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct TurnOutcome {
    pub session_id: String,
    pub turn_id: String,
    pub status: TurnStatus,
    pub answer: String,
    pub steps: u64,
    pub tool_calls: u64,
    pub usage: Usage,
    pub closeout_status: CloseoutStatus,
    pub missing_artifacts: Vec<String>,
    pub warnings: Vec<GuardWarning>,
    pub folded_artifacts: Vec<SessionArtifactRecord>,
    pub guard_metrics: GuardMetricsSnapshot,
    #[serde(default)]
    pub compactions: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Runs one durable agent turn through `ContextPack`, `ExecutionGuard`, `Toolkit`, and `FileSessionStore`.
#[allow(clippy::too_many_arguments)]
pub fn run_agent_turn(
    config: &TurnConfig,
    store: &FileSessionStore,
    session: &mut Session,
    permissions: PermissionManager,
    toolkit: &Toolkit,
    driver: &mut dyn ModelDriver,
    approval_gate: &mut dyn ApprovalGate,
    cancel_flag: &Arc<AtomicBool>,
    event_sink: &mut dyn FnMut(SidecarEvent),
) -> Result<TurnOutcome, String> {
    let mut seq = 0_u64;
    let mut emit = |method: &str, params: Value| {
        seq += 1;
        let event = SidecarEvent::new(
            &config.session_id,
            &config.turn_id,
            seq,
            method,
            params,
            now_ms(),
        );
        event_sink(event);
    };

    let mut guard = ExecutionGuard::new(config.guard.clone(), permissions);
    let max_steps = guard.max_steps();

    session.status = SessionStatus::Running;
    store
        .start_run(
            session,
            StartRunOptions {
                run_id: config.turn_id.clone(),
                trace_id: format!("trace_{}", config.turn_id),
                agent_name: "openharness".to_string(),
                model_id: Some(config.model_id.clone()),
                provider_id: Some(config.provider_name.clone()),
                permission: config.permission_ruleset.as_str().to_string(),
                max_steps,
                started_at_ms: None,
            },
        )
        .map_err(|err| format!("failed to start durable run: {err}"))?;

    // Append user prompt to durable session ledger.
    let user_msg = ChatMessage::new(Role::User, config.prompt.clone());
    let user_index = session.messages.len() as u64;
    session.add(user_msg.clone());
    store
        .append_message(session, &user_msg, &config.turn_id, user_index)
        .map_err(|err| format!("failed to persist user message: {err}"))?;

    emit(
        "turn/started",
        json!({
            "session_id": config.session_id,
            "turn_id": config.turn_id,
            "complexity": guard.budget().complexity.as_str(),
            "max_steps": max_steps,
            "explicit_max_steps": guard.budget().explicit_override,
        }),
    );

    let all_tools: Vec<ToolSchema> = toolkit.get_all_tools("local");

    let mut tool_ctx = ToolContext::new(&config.workspace);
    // ExecutionGuard owns permission enforcement and approval gating above the toolkit.
    tool_ctx.dangerously_skip_permissions = true;
    tool_ctx.agent_options.insert(
        "artifacts_dir".to_string(),
        json!(store.artifacts_dir(&config.session_id).to_string_lossy()),
    );

    let mut total_usage = Usage::default();
    let mut total_tool_calls = 0_u64;
    let mut compactions = 0_u64;
    let mut folded_artifacts: Vec<SessionArtifactRecord> = Vec::new();
    let mut steering_messages: Vec<String> = Vec::new();
    let mut final_answer = String::new();
    let mut steps_completed = 0_u64;

    let active_compaction_budget = config.compaction.clone().or_else(|| {
        config
            .context_token_budget
            .map(ContextBudgetConfig::from_input_limit)
    });

    for step in 1..=max_steps {
        if cancel_flag.load(Ordering::SeqCst) {
            session.status = SessionStatus::Stop;
            let _ = store.save_state(session, Some(&config.turn_id));
            emit(
                "turn/cancelled",
                json!({
                    "session_id": config.session_id,
                    "turn_id": config.turn_id,
                    "step": step,
                }),
            );
            return Ok(TurnOutcome {
                session_id: config.session_id.clone(),
                turn_id: config.turn_id.clone(),
                status: TurnStatus::Cancelled,
                answer: final_answer,
                steps: steps_completed,
                tool_calls: total_tool_calls,
                usage: total_usage,
                closeout_status: guard.metrics().closeout_status,
                missing_artifacts: Vec::new(),
                warnings: guard.warnings().to_vec(),
                folded_artifacts,
                guard_metrics: guard.metrics(),
                compactions,
                error: None,
            });
        }

        steps_completed = step;
        let final_text_only = guard.is_final_text_only_step(step);
        let step_tools: Vec<ToolSchema> = if final_text_only {
            Vec::new()
        } else {
            all_tools.clone()
        };

        // Build deterministic ContextPack projection decoupled from durable session ledger.
        let mut build_messages = session.messages.clone();
        if !steering_messages.is_empty() {
            build_messages.push(ChatMessage::new(Role::User, steering_messages.join("\n")));
            steering_messages.clear();
        }
        let pack_options = ContextPackBuildOptions {
            token_budget: if active_compaction_budget.is_some() {
                None
            } else {
                config.context_token_budget
            },
            trace_only: false,
            tool_context_preview_bytes: config.fold.max_bytes as u64,
            tool_context_preview_lines: config.fold.max_lines as u64,
            tool_context_line_max_chars: config.fold.max_line_chars as u64,
            model_id: Some(config.model_id.clone()),
            ..ContextPackBuildOptions::default()
        };
        let pack = ContextPackBuilder::new(Some(pack_options)).build(ContextPackInput {
            messages: build_messages,
            tools: step_tools.clone(),
            ..ContextPackInput::default()
        });
        let projected_messages = if let Some(budget_cfg) = active_compaction_budget.as_ref() {
            let closeout_spec =
                (!guard.closeout_spec().is_empty()).then(|| guard.closeout_spec().clone());
            let closeout_check = closeout_spec
                .as_ref()
                .map(|_| guard.inspect_closeout(&config.workspace));
            let compaction_ctx = CompactionContext {
                system_prompt: config.system_prompt.clone(),
                tools: step_tools.clone(),
                user_constraints: Vec::new(),
                closeout_spec,
                closeout_check,
                succeeded_commands: guard.succeeded_commands().clone(),
                folded_artifacts: folded_artifacts.clone(),
                guard_warnings: guard.warnings().to_vec(),
                workspace: Some(config.workspace.clone()),
            };
            let projection =
                MicroCompactor::new(budget_cfg.clone()).compact(&pack.messages, &compaction_ctx);
            if projection.compacted {
                compactions += 1;
                emit(
                    "context/compacted",
                    json!({
                        "step": step,
                        "original_tokens": projection.original_tokens,
                        "projected_tokens": projection.projected_tokens,
                        "effective_input_budget": projection.effective_input_budget,
                        "compacted_units": projection.compacted_unit_count,
                        "tail_units": projection.tail_unit_count,
                        "anchor_count": projection.anchors.len(),
                        "budget_exceeded": projection.budget_exceeded,
                    }),
                );
            }
            projection.messages
        } else {
            enforce_tool_pair_integrity(pack.messages)
        };

        let step_response = match driver.step(
            config.system_prompt.as_deref(),
            &projected_messages,
            &step_tools,
        ) {
            Ok(resp) => resp,
            Err(err) => {
                session.status = SessionStatus::Stop;
                let _ = store.save_state(session, Some(&config.turn_id));
                emit(
                    "turn/failed",
                    json!({
                        "session_id": config.session_id,
                        "turn_id": config.turn_id,
                        "step": step,
                        "error": err,
                    }),
                );
                return Ok(TurnOutcome {
                    session_id: config.session_id.clone(),
                    turn_id: config.turn_id.clone(),
                    status: TurnStatus::Failed,
                    answer: final_answer,
                    steps: steps_completed,
                    tool_calls: total_tool_calls,
                    usage: total_usage,
                    closeout_status: guard.metrics().closeout_status,
                    missing_artifacts: Vec::new(),
                    warnings: guard.warnings().to_vec(),
                    folded_artifacts,
                    guard_metrics: guard.metrics(),
                    compactions,
                    error: Some(err),
                });
            }
        };

        total_usage.input_tokens = total_usage
            .input_tokens
            .saturating_add(step_response.usage.input_tokens);
        total_usage.output_tokens = total_usage
            .output_tokens
            .saturating_add(step_response.usage.output_tokens);
        total_usage.cost += step_response.usage.cost;

        if !step_response.text.is_empty() {
            final_answer = step_response.text.clone();
            emit(
                "item/agentMessage/delta",
                json!({
                    "session_id": config.session_id,
                    "turn_id": config.turn_id,
                    "step": step,
                    "delta": step_response.text,
                }),
            );
        }

        // Persist assistant message (with tool_calls metadata when present).
        let mut assistant_msg = ChatMessage::new(Role::Assistant, step_response.text.clone());
        if !step_response.tool_calls.is_empty() {
            let calls_json: Vec<Value> = step_response
                .tool_calls
                .iter()
                .map(|c| {
                    json!({
                        "call_id": c.call_id,
                        "name": c.name,
                        "input": c.input,
                    })
                })
                .collect();
            assistant_msg
                .metadata
                .insert("tool_calls".to_string(), Value::Array(calls_json));
        }
        let assistant_index = session.messages.len() as u64;
        session.add(assistant_msg.clone());
        let _ = store.append_message(session, &assistant_msg, &config.turn_id, assistant_index);

        // If the model emitted no tool calls, verify closeout deliverables before finishing (Issue #3).
        if step_response.tool_calls.is_empty() {
            let closeout = guard.check_closeout(&config.workspace);
            if !closeout.is_complete() {
                if !final_text_only && guard.remaining_tool_steps(step) > 0 {
                    if let Some(instruction) = closeout.follow_up_instruction() {
                        steering_messages.push(instruction);
                    }
                    continue;
                }
                let warn = guard.record_closeout_incomplete_warning(step, &closeout);
                emit("guard/warning", json!(warn));
                let mut missing = closeout.missing_files.clone();
                missing.extend(closeout.missing_commands.clone());
                session.status = SessionStatus::Stop;
                let _ = store.save_state(session, Some(&config.turn_id));
                emit(
                    "turn/completed",
                    json!({
                        "session_id": config.session_id,
                        "turn_id": config.turn_id,
                        "status": TurnStatus::Incomplete.as_str(),
                        "closeout_status": closeout.status.as_str(),
                        "missing_artifacts": missing,
                        "answer": final_answer,
                        "steps": steps_completed,
                        "tool_calls": total_tool_calls,
                    }),
                );
                return Ok(TurnOutcome {
                    session_id: config.session_id.clone(),
                    turn_id: config.turn_id.clone(),
                    status: TurnStatus::Incomplete,
                    answer: final_answer,
                    steps: steps_completed,
                    tool_calls: total_tool_calls,
                    usage: total_usage,
                    closeout_status: closeout.status,
                    missing_artifacts: missing,
                    warnings: guard.warnings().to_vec(),
                    folded_artifacts,
                    guard_metrics: guard.metrics(),
                    compactions,
                    error: None,
                });
            }

            session.status = SessionStatus::Stop;
            let _ = store.save_state(session, Some(&config.turn_id));
            emit(
                "turn/completed",
                json!({
                    "session_id": config.session_id,
                    "turn_id": config.turn_id,
                    "status": TurnStatus::Completed.as_str(),
                    "closeout_status": closeout.status.as_str(),
                    "answer": final_answer,
                    "steps": steps_completed,
                    "tool_calls": total_tool_calls,
                }),
            );
            return Ok(TurnOutcome {
                session_id: config.session_id.clone(),
                turn_id: config.turn_id.clone(),
                status: TurnStatus::Completed,
                answer: final_answer,
                steps: steps_completed,
                tool_calls: total_tool_calls,
                usage: total_usage,
                closeout_status: closeout.status,
                missing_artifacts: Vec::new(),
                warnings: guard.warnings().to_vec(),
                folded_artifacts,
                guard_metrics: guard.metrics(),
                compactions,
                error: None,
            });
        }

        // Execute tool calls for this step with ExecutionGuard + Approval Gate + ContextPack Folding.
        let mut step_executed: Vec<(String, Value, bool)> = Vec::new();
        for call in &step_response.tool_calls {
            if cancel_flag.load(Ordering::SeqCst) {
                session.status = SessionStatus::Stop;
                let _ = store.save_state(session, Some(&config.turn_id));
                emit(
                    "turn/cancelled",
                    json!({
                        "session_id": config.session_id,
                        "turn_id": config.turn_id,
                        "step": step,
                    }),
                );
                return Ok(TurnOutcome {
                    session_id: config.session_id.clone(),
                    turn_id: config.turn_id.clone(),
                    status: TurnStatus::Cancelled,
                    answer: final_answer,
                    steps: steps_completed,
                    tool_calls: total_tool_calls,
                    usage: total_usage,
                    closeout_status: guard.metrics().closeout_status,
                    missing_artifacts: Vec::new(),
                    warnings: guard.warnings().to_vec(),
                    folded_artifacts,
                    guard_metrics: guard.metrics(),
                    compactions,
                    error: None,
                });
            }

            let decision = guard.before_tool_call(&call.name, &call.input);
            let tool_result = match decision {
                ToolCallGuardDecision::Allow => {
                    execute_guarded_tool(call, toolkit, &mut tool_ctx, step, &mut emit)
                }
                ToolCallGuardDecision::Deny { reason, .. } => {
                    emit(
                        "item/toolCall/failed",
                        json!({
                            "step": step,
                            "call_id": call.call_id,
                            "name": call.name,
                            "error": reason,
                        }),
                    );
                    ToolResult {
                        call_id: call.call_id.clone(),
                        output: String::new(),
                        error: Some(reason),
                        metadata: BTreeMap::from([("permission_denied".to_string(), json!(true))]),
                    }
                }
                ToolCallGuardDecision::BlockedRepeatLoop { message, .. } => {
                    emit(
                        "guard/warning",
                        json!({
                            "code": "repeat_tool_call_blocked",
                            "tool": call.name,
                            "message": message,
                            "step": step,
                        }),
                    );
                    steering_messages.push(format!("[EXECUTION GUARD] {message}"));
                    ToolResult {
                        call_id: call.call_id.clone(),
                        output: String::new(),
                        error: Some(message),
                        metadata: BTreeMap::from([(
                            "repeat_loop_blocked".to_string(),
                            json!(true),
                        )]),
                    }
                }
                ToolCallGuardDecision::Ask { tool, pattern } => {
                    let request_id = format!("apr_{}_{}", config.turn_id, call.call_id);
                    let approval_req = ApprovalRequestRecord {
                        request_id: request_id.clone(),
                        session_id: config.session_id.clone(),
                        turn_id: config.turn_id.clone(),
                        tool_call_id: call.call_id.clone(),
                        tool_name: tool.clone(),
                        pattern: pattern.clone(),
                        input: call.input.clone(),
                        created_at_ms: now_ms(),
                        decision: None,
                        reason: None,
                        resolved_at_ms: None,
                    };
                    session.status = SessionStatus::Paused;
                    let _ = store.save_state(session, Some(&config.turn_id));
                    emit("turn/approval_requested", json!(approval_req));

                    let outcome = approval_gate.request_approval(approval_req);
                    match outcome {
                        ApprovalOutcome::Approved => {
                            session.status = SessionStatus::Running;
                            let _ = store.save_state(session, Some(&config.turn_id));
                            emit(
                                "turn/approval_resolved",
                                json!({
                                    "request_id": request_id,
                                    "decision": ApprovalDecision::Approve.as_str(),
                                    "tool": tool,
                                }),
                            );
                            match guard.check_repeat_loop(&call.name, &call.input) {
                                ToolCallGuardDecision::Allow => execute_guarded_tool(
                                    call,
                                    toolkit,
                                    &mut tool_ctx,
                                    step,
                                    &mut emit,
                                ),
                                ToolCallGuardDecision::BlockedRepeatLoop { message, .. } => {
                                    steering_messages.push(format!("[EXECUTION GUARD] {message}"));
                                    ToolResult {
                                        call_id: call.call_id.clone(),
                                        output: String::new(),
                                        error: Some(message),
                                        metadata: BTreeMap::from([(
                                            "repeat_loop_blocked".to_string(),
                                            json!(true),
                                        )]),
                                    }
                                }
                                _ => ToolResult {
                                    call_id: call.call_id.clone(),
                                    output: String::new(),
                                    error: Some("unexpected guard state".to_string()),
                                    metadata: BTreeMap::new(),
                                },
                            }
                        }
                        ApprovalOutcome::Denied(reason) => {
                            session.status = SessionStatus::Running;
                            let _ = store.save_state(session, Some(&config.turn_id));
                            emit(
                                "turn/approval_resolved",
                                json!({
                                    "request_id": request_id,
                                    "decision": ApprovalDecision::Deny.as_str(),
                                    "tool": tool,
                                    "reason": reason,
                                }),
                            );
                            ToolResult {
                                call_id: call.call_id.clone(),
                                output: String::new(),
                                error: Some(format!("Approval denied: {reason}")),
                                metadata: BTreeMap::from([(
                                    "approval_denied".to_string(),
                                    json!(true),
                                )]),
                            }
                        }
                        ApprovalOutcome::Cancelled => {
                            session.status = SessionStatus::Stop;
                            let _ = store.save_state(session, Some(&config.turn_id));
                            emit(
                                "turn/cancelled",
                                json!({
                                    "session_id": config.session_id,
                                    "turn_id": config.turn_id,
                                    "step": step,
                                }),
                            );
                            return Ok(TurnOutcome {
                                session_id: config.session_id.clone(),
                                turn_id: config.turn_id.clone(),
                                status: TurnStatus::Cancelled,
                                answer: final_answer,
                                steps: steps_completed,
                                tool_calls: total_tool_calls,
                                usage: total_usage,
                                closeout_status: guard.metrics().closeout_status,
                                missing_artifacts: Vec::new(),
                                warnings: guard.warnings().to_vec(),
                                folded_artifacts,
                                guard_metrics: guard.metrics(),
                                compactions,
                                error: None,
                            });
                        }
                    }
                }
            };

            total_tool_calls += 1;
            let succeeded = tool_result.error.is_none();
            step_executed.push((call.name.clone(), call.input.clone(), succeeded));

            // Fold oversized tool outputs into durable session artifacts before adding to context.
            let raw_content = tool_result
                .error
                .as_ref()
                .map(|err| format!("ERROR: {err}"))
                .unwrap_or_else(|| tool_result.output.clone());
            let folded = fold_tool_output(
                store,
                &config.session_id,
                &config.turn_id,
                &call.call_id,
                &call.name,
                &raw_content,
                &config.fold,
            )?;

            let mut tool_msg = ChatMessage::new(Role::Tool, folded.projected_content.clone());
            tool_msg.name = Some(call.name.clone());
            tool_msg.tool_call_id = Some(call.call_id.clone());
            tool_msg
                .metadata
                .insert("original_bytes".to_string(), json!(folded.original_bytes));
            tool_msg
                .metadata
                .insert("original_lines".to_string(), json!(folded.original_lines));
            tool_msg
                .metadata
                .insert("folded".to_string(), json!(folded.folded));
            if let Some(artifact) = folded.artifact.clone() {
                tool_msg
                    .metadata
                    .insert("artifact_id".to_string(), json!(artifact.artifact_id));
                tool_msg
                    .metadata
                    .insert("artifact_path".to_string(), json!(artifact.path));
                emit(
                    "tool/output_folded",
                    json!({
                        "step": step,
                        "call_id": call.call_id,
                        "tool": call.name,
                        "artifact_id": artifact.artifact_id,
                        "original_bytes": folded.original_bytes,
                        "original_lines": folded.original_lines,
                        "projected_bytes": folded.projected_content.len(),
                    }),
                );
                folded_artifacts.push(artifact);
            }

            let tool_msg_index = session.messages.len() as u64;
            session.add(tool_msg.clone());
            let _ = store.append_message(session, &tool_msg, &config.turn_id, tool_msg_index);
            let _ = store.record_event(
                &config.session_id,
                &config.turn_id,
                if succeeded {
                    "tool.call.finished"
                } else {
                    "tool.call.failed"
                },
                SessionEventOptions {
                    kind: "tool".to_string(),
                    status: if succeeded { "ok" } else { "error" }.to_string(),
                    attributes: BTreeMap::from([
                        ("call_id".to_string(), json!(call.call_id)),
                        ("tool".to_string(), json!(call.name)),
                        ("pattern".to_string(), json!(pattern_for(&call.input))),
                        ("folded".to_string(), json!(folded.folded)),
                        ("original_bytes".to_string(), json!(folded.original_bytes)),
                    ]),
                    ..SessionEventOptions::default()
                },
            );
        }

        // Issue #4: Check read-heavy inspection loop streak after step tools finish.
        if let Some(warning) = guard.after_step_tools(step, &step_executed) {
            emit("guard/warning", json!(warning));
            if let Some(prompt) = warning.steering_prompt {
                steering_messages.push(prompt);
            }
        }

        // Issue #2: Emit remaining-step runtime warning before tool budget exhaustion.
        if let Some(warning) = guard.check_remaining_steps(step) {
            emit("guard/warning", json!(warning));
            if let Some(prompt) = warning.steering_prompt {
                steering_messages.push(prompt);
            }
        }
    }

    // Step budget exhausted without clean stop.
    let closeout = guard.check_closeout(&config.workspace);
    let mut missing = closeout.missing_files.clone();
    missing.extend(closeout.missing_commands.clone());
    let status = if closeout.is_complete() && !final_answer.is_empty() {
        TurnStatus::Completed
    } else {
        if !closeout.is_complete() {
            let warn = guard.record_closeout_incomplete_warning(steps_completed, &closeout);
            emit("guard/warning", json!(warn));
        }
        TurnStatus::Incomplete
    };
    session.status = SessionStatus::Stop;
    let _ = store.save_state(session, Some(&config.turn_id));
    emit(
        "turn/completed",
        json!({
            "session_id": config.session_id,
            "turn_id": config.turn_id,
            "status": status.as_str(),
            "closeout_status": closeout.status.as_str(),
            "missing_artifacts": missing,
            "answer": final_answer,
            "steps": steps_completed,
            "tool_calls": total_tool_calls,
        }),
    );

    Ok(TurnOutcome {
        session_id: config.session_id.clone(),
        turn_id: config.turn_id.clone(),
        status,
        answer: final_answer,
        steps: steps_completed,
        tool_calls: total_tool_calls,
        usage: total_usage,
        closeout_status: closeout.status,
        missing_artifacts: missing,
        warnings: guard.warnings().to_vec(),
        folded_artifacts,
        guard_metrics: guard.metrics(),
        compactions,
        error: None,
    })
}

fn execute_guarded_tool(
    call: &ToolCall,
    toolkit: &Toolkit,
    ctx: &mut ToolContext,
    step: u64,
    emit: &mut impl FnMut(&str, Value),
) -> ToolResult {
    emit(
        "item/toolCall/started",
        json!({
            "step": step,
            "call_id": call.call_id,
            "name": call.name,
            "input": call.input,
        }),
    );
    let result = toolkit.execute(&call.name, call.input.clone(), &call.call_id, ctx);
    if let Some(error) = &result.error {
        emit(
            "item/toolCall/failed",
            json!({
                "step": step,
                "call_id": call.call_id,
                "name": call.name,
                "error": error,
            }),
        );
    } else {
        emit(
            "item/toolCall/completed",
            json!({
                "step": step,
                "call_id": call.call_id,
                "name": call.name,
                "output_bytes": result.output.len(),
            }),
        );
    }
    result
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
