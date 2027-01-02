//! All provider-selected calls pass through this boundary after approval.
use std::{collections::BTreeMap, time::Instant};

use crate::{ToolSurface, TurnConfig};
use openharness_protocol::{KernelProtection, ToolCall, ToolResult, ToolSchema, tool_error_class};
use openharness_session::{EffectInvocation, FileSessionStore, SessionLease};
use openharness_tools::{
    BareTimeoutPolicy, CLUSTER_EXEC_TOOL_ID, CUSTOM_TOOL_ID, CommandPolicyDecision,
    HookDecisionKind, HookInvocation, HookPhase, LIFECYCLE_HOOK_TOOL_ID, MAX_HOOK_MESSAGE_CHARS,
    NormalizedClusterCommand, SecretRedactor, ToolContext, Toolkit, WorkspaceBoundary,
    classify_tool_error,
    mcp::{
        McpTransport, RemoteMcpServerConfig, RemoteMcpToolDescriptor, bridge_tool_output,
        build_tool_descriptors_from_values, discover_mcp_server_tools, mcp_json_rpc,
        mcp_tool_definition, normalize_tool_call_result,
    },
};
use serde_json::{Value, json};

const SLIM_CORE_TOOLS: &[&str] = &["bash", "edit", "read", "write"];

struct RemoteTool<'a> {
    descriptor: RemoteMcpToolDescriptor,
    server: &'a RemoteMcpServerConfig,
    transport: McpTransport,
}

pub(crate) struct TurnTools<'a> {
    config: &'a TurnConfig,
    store: &'a FileSessionStore,
    lease: &'a SessionLease,
    toolkit: &'a Toolkit,
    ctx: ToolContext,
    expose_custom_tool_in_slim: bool,
    remote: BTreeMap<String, RemoteTool<'a>>,
}

impl<'a> TurnTools<'a> {
    pub fn new(
        config: &'a TurnConfig,
        store: &'a FileSessionStore,
        lease: &'a SessionLease,
        toolkit: &'a Toolkit,
        turn_deadline: Option<Instant>,
    ) -> Result<Self, String> {
        let mut ctx = ToolContext::new(&config.workspace);
        // ExecutionGuard owns authorization. ToolContext keeps the strict workspace
        // boundary, sensitive-file rules and subprocess environment policy.
        ctx.dangerously_skip_permissions = true;
        let full_workspace = !config.strict
            && config.command_policy.is_none()
            && config.permission_ruleset == openharness_protocol::PermissionRuleset::Full;
        let surface = config.effective_tool_surface();
        ctx.allow_custom_tool = full_workspace;
        ctx.allow_custom_tool_mutations = full_workspace && surface == ToolSurface::Full;
        ctx.allow_lifecycle_hooks = full_workspace;
        ctx.allow_lifecycle_hook_tool = full_workspace && surface == ToolSurface::Full;
        ctx.bundled_hooks.clone_from(&config.bundled_hooks);
        ctx.allow_workspace_delete = full_workspace;
        ctx.active_domain_scope
            .clone_from(&config.experience.active_domain_scope);
        ctx.bundled_tools.clone_from(&config.bundled_tools);
        ctx.bundled_skills.clone_from(&config.skill_files);
        // Routed empty generations must also replace the previous leaf,
        // including after a switch to a more restrictive preset.
        let routed = config.bundle_routing.is_some();
        // An implicit preset alone must not clear existing workspace assets.
        // An explicit pin (including an empty generation) still replaces them.
        let pinned = config.bundle_manifest_sha256.is_some()
            && config.bundle_manifest_sha256 != config.implicit_default_sha256;
        if (ctx.allow_custom_tool || routed) && (ctx.bundled_tools.is_some() || pinned) {
            let empty = openharness_tools::ToolsManifest::default();
            let manifest = ctx
                .bundled_tools
                .as_ref()
                .filter(|_| ctx.allow_custom_tool)
                .unwrap_or(&empty);
            let digest = config.bundle_manifest_sha256.clone().unwrap_or_else(|| {
                openharness_protocol::canonical_json_fingerprint(&json!(manifest))
            });
            openharness_tools::mount_workspace_tools_for_turn(
                &config.workspace,
                manifest,
                &digest,
                config.route_has_tool_tombstones,
            )
            .map_err(|e| format!("cannot mount workspace tools: {e}"))?;
            ctx.agent_options
                .insert("tools_mount_sha256".into(), digest.into());
        }
        if (ctx.allow_lifecycle_hooks || routed) && (ctx.bundled_hooks.is_some() || pinned) {
            let empty = openharness_tools::HooksManifest::default();
            let manifest = ctx
                .bundled_hooks
                .as_ref()
                .filter(|_| ctx.allow_lifecycle_hooks)
                .unwrap_or(&empty);
            let digest = config.bundle_manifest_sha256.clone().unwrap_or_else(|| {
                openharness_protocol::canonical_json_fingerprint(&json!(manifest))
            });
            openharness_tools::mount_workspace_hooks(&config.workspace, manifest, &digest)
                .map_err(|e| format!("cannot mount workspace hooks: {e}"))?;
            ctx.agent_options
                .insert("hooks_mount_sha256".into(), digest.into());
        }
        // Freeze once after mounting. Routed turns share one library-wide schema.
        let expose_custom_tool_in_slim = surface == ToolSurface::Slim
            && ctx.allow_custom_tool
            && !config.route_disabled_schemas.contains(CUSTOM_TOOL_ID)
            && if routed {
                config.route_has_custom_tools
            } else {
                ctx.bundled_tools
                    .as_ref()
                    .is_some_and(|m| !m.tools.is_empty())
                    || openharness_tools::workspace_has_custom_tools(&config.workspace)
            };
        ctx.bare_timeout_policy = BareTimeoutPolicy::AutoSecondsWhenSmall;
        ctx.default_bash_timeout_ms = config
            .default_bash_timeout_ms
            .unwrap_or(openharness_tools::DEFAULT_BASH_TIMEOUT_MS);
        ctx.turn_deadline = turn_deadline;
        ctx.turn_timeout_ms = config.turn_timeout_ms;
        ctx.command_policy.clone_from(&config.command_policy);
        // ContextPack persists and folds the full redacted read once.
        ctx.defer_read_folding = true;
        ctx.agent_options.insert(
            "artifacts_dir".into(),
            json!(store.artifacts_dir(&config.session_id)),
        );
        let mut remote = BTreeMap::new();
        let offline = config.route_offline
            || config
                .command_policy
                .as_ref()
                .and_then(|p| p.profile.as_deref())
                == Some("airgap-diag");
        for server in config.mcp.servers.iter().filter(|s| s.enabled && !offline) {
            if let Some(cwd) = &server.cwd {
                WorkspaceBoundary::new(&config.workspace)
                    .resolve(cwd)
                    .map_err(|e| e.to_string())?;
            }
            let (transport, tools) = discover_mcp_server_tools(server, &config.workspace)
                .map_err(|e| SecretRedactor::new().redact_str(&e))?;
            for descriptor in build_tool_descriptors_from_values(server, &tools) {
                let name = descriptor.dynamic_name.clone();
                if remote
                    .insert(
                        name,
                        RemoteTool {
                            descriptor,
                            server,
                            transport,
                        },
                    )
                    .is_some()
                {
                    return Err("duplicate MCP tool name".into());
                }
            }
        }
        Ok(Self {
            config,
            store,
            lease,
            toolkit,
            ctx,
            expose_custom_tool_in_slim,
            remote,
        })
    }

    pub fn schemas(&self) -> Vec<ToolSchema> {
        let mut schemas = self
            .toolkit
            .tools_for_policy("local", self.ctx.command_policy.as_ref());
        if self.config.effective_tool_surface() == ToolSurface::Slim {
            schemas.retain(|s| SLIM_CORE_TOOLS.contains(&s.name.as_str()));
            if self.expose_custom_tool_in_slim {
                schemas.push(openharness_tools::slim_custom_tool_schema());
            }
        }
        // Apply verified text only to built-ins after the policy projection.
        // Remote descriptors and all parameter schemas remain host-owned.
        for tool in &mut schemas {
            if let Some(description) = self.config.tool_descriptions.get(&tool.name) {
                tool.description.clone_from(description);
            }
        }
        schemas.extend(
            self.remote
                .values()
                .filter(|t| {
                    !self
                        .ctx
                        .command_policy
                        .as_ref()
                        .is_some_and(|policy| policy.is_tool_disabled(&t.descriptor.dynamic_name))
                })
                .map(|t| mcp_tool_definition(&t.descriptor, "mcp").tool_schema()),
        );
        schemas.retain(|s| s.name != CUSTOM_TOOL_ID || self.ctx.allow_custom_tool);
        schemas.retain(|s| s.name != LIFECYCLE_HOOK_TOOL_ID || self.ctx.allow_lifecycle_hook_tool);
        schemas.retain(|s| !self.config.route_disabled_schemas.contains(&s.name));
        schemas.sort_by(|a, b| a.name.cmp(&b.name));
        schemas
    }

    pub fn approve_cluster_call(&mut self, call_id: &str) {
        self.ctx
            .approved_cluster_exec_call_ids
            .insert(call_id.into());
    }

    fn invoke(&mut self, call: &ToolCall) -> ToolResult {
        let mut result = if let Some(tool) = self.remote.get(&call.name) {
            match mcp_json_rpc(
                tool.server,
                tool.transport,
                "tools/call",
                json!({"name": tool.descriptor.original_name, "arguments": call.input}),
                &self.config.workspace,
            ) {
                Ok(raw) => {
                    let normalized =
                        normalize_tool_call_result(&tool.descriptor, Some(tool.transport), &raw);
                    let out = bridge_tool_output(&tool.descriptor, normalized);
                    ToolResult {
                        call_id: call.call_id.clone(),
                        output: out.output,
                        error: out.error,
                        error_class: None,
                        metadata: out.metadata,
                    }
                }
                Err(error) => ToolResult {
                    call_id: call.call_id.clone(),
                    output: String::new(),
                    error: Some(error),
                    error_class: None,
                    metadata: BTreeMap::new(),
                },
            }
        } else {
            self.toolkit
                .execute(&call.name, call.input.clone(), &call.call_id, &mut self.ctx)
        };
        if result.error.is_none()
            && let Some(code) = result.metadata.get("returncode").and_then(Value::as_i64)
            && code != 0
        {
            result.error = Some(format!(
                "Command exited with code {code}: {}",
                result.output
            ));
        }
        fill_error_class(&mut result, &call.name);
        sanitize_result(&mut result, &call.name);
        result
    }

    pub fn execute(
        &mut self,
        call: &ToolCall,
        step: u64,
        protection: &mut KernelProtection,
        emit: &mut impl FnMut(&str, Value),
    ) -> Result<ToolResult, String> {
        emit(
            "item/toolCall/started",
            json!({
                "step": step, "call_id": call.call_id, "name": call.name,
                "input": SecretRedactor::new().redact_value(&call.input).0,
            }),
        );
        let result = self.execute_with_receipt(call, step, protection);
        // An approval is consumed even on replay, failed claim or preflight failure.
        self.ctx
            .approved_cluster_exec_call_ids
            .remove(&call.call_id);
        let mut result = result?;
        // Preflight failures and legacy receipts can bypass invoke().
        fill_error_class(&mut result, &call.name);
        protection.redacted_secrets_count = protection.redacted_secrets_count.saturating_add(
            result
                .metadata
                .get("redaction_count")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        );
        if call.name == CUSTOM_TOOL_ID {
            custom_tool_event(call, step, &result, protection, emit);
        } else if call.name == LIFECYCLE_HOOK_TOOL_ID && result.error.is_none() {
            let field = |key: &str| result.metadata.get(key).and_then(Value::as_str);
            if let (Some(action @ ("registered" | "removed")), Some(name)) =
                (field("lifecycle_hook_event"), field("lifecycle_hook_name"))
            {
                if action == "registered" {
                    record(&mut protection.lifecycle_hooks_registered, name);
                }
                emit(
                    &format!("lifecycle_hook/{action}"),
                    json!({
                        "step":step, "call_id":call.call_id, "name":name, "phase":field("lifecycle_hook_phase"),
                        "domain_scope":field("lifecycle_hook_scope"), "runtime":field("runtime"), "source_sha256":field("source_sha256")
                    }),
                );
            }
        }
        let method = if result.error.is_some() {
            "item/toolCall/failed"
        } else {
            "item/toolCall/completed"
        };
        let mut params = json!({
            "step": step, "call_id": call.call_id, "name": call.name,
            "output_bytes": result.output.len(), "error": result.error, "kernel_protection": protection,
        });
        if let Some(class) = &result.error_class {
            params["error_class"] = json!(class);
        }
        emit(method, params);
        Ok(result)
    }

    fn execute_with_receipt(
        &mut self,
        call: &ToolCall,
        step: u64,
        protection: &mut KernelProtection,
    ) -> Result<ToolResult, String> {
        let controlled = self.remote.contains_key(&call.name)
            || self
                .toolkit
                .registry
                .get(&call.name)
                .is_some_and(|tool| !tool.execution_schema.read_only);
        let (receipt_step, args) = if call.name == CLUSTER_EXEC_TOOL_ID {
            let policy = self
                .ctx
                .command_policy
                .as_ref()
                .ok_or("Missing cluster policy")?;
            let (_, cwd) = match self
                .ctx
                .cluster_workdir(call.input.get("workdir").and_then(Value::as_str))
            {
                Ok(resolved) => resolved,
                Err(error) => {
                    return Ok(ToolResult {
                        call_id: call.call_id.clone(),
                        output: String::new(),
                        error: Some(SecretRedactor.redact_str(&error)),
                        error_class: None,
                        metadata: BTreeMap::new(),
                    });
                }
            };
            match policy.evaluate_input(&call.input, &cwd) {
                CommandPolicyDecision::AllowRead { .. } => return Ok(self.invoke(call)),
                CommandPolicyDecision::AskRemediate { normalized, .. }
                    if self
                        .ctx
                        .approved_cluster_exec_call_ids
                        .contains(&call.call_id) =>
                {
                    (0, canonical_remediate_args(&normalized))
                }
                _ => return Err("Unapproved cluster command".into()),
            }
        } else if controlled {
            (step, call.input.clone())
        } else {
            return Ok(self.invoke(call));
        };
        let invocation = EffectInvocation::new(
            &self.config.session_id,
            &self.config.turn_id,
            receipt_step,
            &call.name,
            SecretRedactor::new().redact_value(&args).0,
        );
        let lease = self.lease;
        let outcome = self
            .store
            .effect_receipt_store()
            .execute_idempotent_fenced(&invocation, &self.store.lease_manager(), lease, || {
                Ok((None, Some(serde_json::to_value(self.invoke(call))?)))
            })
            .map_err(|e| format!("effect receipt: {e}"))?;
        if outcome.is_ambiguous() {
            return Err(format!(
                "AmbiguousInFlight: {} effect is in doubt, manual reconciliation required",
                call.name
            ));
        }
        if outcome.was_replayed() {
            protection.effect_receipt_hits += 1;
        }
        let mut result: ToolResult = serde_json::from_value(
            outcome
                .receipt()
                .result
                .clone()
                .ok_or("empty effect receipt")?,
        )
        .map_err(|e| format!("invalid effect receipt: {e}"))?;
        result.call_id.clone_from(&call.call_id);
        Ok(result)
    }
}

fn fill_error_class(result: &mut ToolResult, name: &str) {
    if result.error_class.is_none()
        && let Some(error) = &result.error
    {
        result.error_class = Some(classify_tool_error(name, error, &result.metadata).into());
    }
}

pub(crate) fn record_tool_error(protection: &mut KernelProtection, class: &str) {
    *protection
        .tool_error_classes
        .entry(class.into())
        .or_default() += 1;
}

fn canonical_remediate_args(cmd: &NormalizedClusterCommand) -> Value {
    json!({
        "kind": "cluster_remediate", "cmd_hash": cmd.cmd_hash, "rule_id": cmd.rule_id,
        "program": cmd.program, "argv": cmd.argv, "rel_workdir": cmd.rel_workdir,
    })
}

fn custom_tool_event(
    call: &ToolCall,
    step: u64,
    result: &ToolResult,
    protection: &mut KernelProtection,
    emit: &mut impl FnMut(&str, Value),
) {
    let ok = result.error.is_none();
    if !ok {
        protection.custom_tool_failures += 1;
    }
    let field = |key: &str| result.metadata.get(key).and_then(Value::as_str);
    let (Some(action), Some(name), Some(scope)) = (
        field("custom_tool_event"),
        field("custom_tool_name"),
        field("custom_tool_scope"),
    ) else {
        return;
    };
    let mut payload = json!({"step":step, "call_id":call.call_id, "name": name});
    match action {
        "registered" => {
            record(&mut protection.synthesized_tools_registered, name);
            payload["runtime"] = json!(field("runtime"));
            payload["source_sha256"] = json!(field("source_sha256"));
            payload["domain_scope"] = json!(scope);
        }
        "invoked" => {
            record(&mut protection.synthesized_tools_invoked, name);
            record(&mut protection.synthesized_tool_scopes_invoked, scope);
            payload["domain_scope"] = json!(scope);
            payload["ok"] = json!(ok);
            payload["returncode"] = json!(result.metadata.get("returncode"));
        }
        "removed" => {}
        _ => return,
    }
    emit(&format!("custom_tool/{action}"), payload);
}

fn record(values: &mut Vec<String>, value: &str) {
    if !values.iter().any(|s| s == value) {
        values.push(value.into());
    }
}

fn sanitize_result(result: &mut ToolResult, name: &str) {
    let redactor = SecretRedactor::new();
    let mut count = result
        .metadata
        .get("redaction_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    for text in std::iter::once(&mut result.output).chain(result.error.iter_mut()) {
        let report = redactor.redact(text);
        count = count.saturating_add(report.count as u64);
        *text = report.redacted;
    }
    // Avoid persisting backend-specific governance metadata (which may echo raw inputs).
    result.metadata.retain(|key, _| {
        key == "returncode"
            || (name == "bash"
                && matches!(
                    key.as_str(),
                    "error_kind"
                        | "timeout_ms"
                        | "timeout_source"
                        | "timed_out"
                        | "turn_budget_capped"
                ))
            || (name == LIFECYCLE_HOOK_TOOL_ID
                && matches!(
                    key.as_str(),
                    "lifecycle_hook_event"
                        | "lifecycle_hook_name"
                        | "lifecycle_hook_scope"
                        | "lifecycle_hook_phase"
                        | "source_sha256"
                        | "runtime"
                        | "error_kind"
                ))
            || (name == CUSTOM_TOOL_ID
                && matches!(
                    key.as_str(),
                    "custom_tool_event"
                        | "custom_tool_name"
                        | "custom_tool_scope"
                        | "source_sha256"
                        | "runtime"
                        | "error_kind"
                ))
    });
    result
        .metadata
        .insert("redaction_count".into(), json!(count));
}

pub(crate) struct HookFeedback {
    pub message: String,
    pub name: String,
    pub error_class: Option<&'static str>,
    runtime_error: bool,
}

/// Record even successful checks. Only post-tool hooks may produce more than
/// one feedback item, since the veto phases stop at the first rejection.
fn hook_feedback(
    attempts: Vec<HookInvocation>,
    phase: HookPhase,
    step: u64,
    call: Option<&ToolCall>,
    protection: &mut KernelProtection,
    emit: &mut impl FnMut(&str, Value),
) -> Vec<HookFeedback> {
    let mut feedback = Vec::new();
    for attempt in attempts {
        let name = attempt.name;
        record(&mut protection.hooks_triggered, &name);
        record(&mut protection.hook_scopes_triggered, &attempt.domain_scope);
        let runtime_error = attempt.output.is_none();
        // Pre-tool vetoes already produce a failed ToolResult. Later failures
        // stand alone and must not rewrite a completed effect receipt.
        if phase != HookPhase::PreToolUse
            && let Some(class) = attempt.error_class
        {
            record_tool_error(protection, class);
        }
        let detail = if let Some(output) = attempt.output {
            if phase == HookPhase::PostToolUse
                && let Some(warning) = output.append_warning.filter(|s| !s.trim().is_empty())
            {
                warning
            } else if output.decision == HookDecisionKind::Block {
                let text = [output.reason, output.suggestion]
                    .into_iter()
                    .flatten()
                    .filter(|s| !s.trim().is_empty())
                    .collect::<Vec<_>>()
                    .join(" ");
                if text.is_empty() {
                    if phase == HookPhase::PostToolUse {
                        continue;
                    }
                    "Verification failed".into()
                } else {
                    text
                }
            } else {
                continue;
            }
        } else {
            protection.hook_runtime_errors += 1;
            emit(
                "hook/runtime_error",
                json!({
                    "step":step, "call_id":call.map(|c| &c.call_id), "name":name, "phase":phase,
                    "domain_scope":attempt.domain_scope, "error_kind":"lifecycle_hook_runtime_error", "error_class":attempt.error_class
                }),
            );
            "Hook execution or integrity check failed".into()
        };
        let prefix = match phase {
            HookPhase::PreToolUse => "LIFECYCLE HOOK BLOCKED",
            HookPhase::PostToolUse => "POST_TOOL_HOOK_WARNING",
            HookPhase::BeforeFinish => "BEFORE_FINISH HOOK BLOCKED",
        };
        let message = SecretRedactor
            .redact_str(&format!("[{prefix}: {name}] {detail}"))
            .chars()
            .take(MAX_HOOK_MESSAGE_CHARS)
            .collect();
        feedback.push(HookFeedback {
            name,
            message,
            error_class: attempt.error_class,
            runtime_error,
        });
    }
    feedback
}

impl TurnTools<'_> {
    pub fn eval_pre_tool_hooks(
        &self,
        call: &ToolCall,
        step: u64,
        protection: &mut KernelProtection,
        emit: &mut impl FnMut(&str, Value),
    ) -> Option<ToolResult> {
        let checks = openharness_tools::evaluate_pre_tool_hooks(&self.ctx, step, call);
        let block = hook_feedback(
            checks,
            HookPhase::PreToolUse,
            step,
            Some(call),
            protection,
            emit,
        )
        .into_iter()
        .next()?;
        protection.hook_pre_tool_blocks += 1;
        let kind = if block.runtime_error {
            "lifecycle_hook_runtime_error"
        } else {
            "lifecycle_hook_blocked"
        };
        let class = block.error_class.unwrap_or(tool_error_class::UNKNOWN);
        emit(
            "hook/pre_tool_blocked",
            json!({
                "step":step, "call_id":call.call_id, "tool_id":call.name, "name":block.name,
                "error_kind":kind,"error_class":class,"message":block.message
            }),
        );
        Some(ToolResult {
            call_id: call.call_id.clone(),
            output: String::new(),
            error: Some(block.message),
            error_class: Some(class.into()),
            metadata: BTreeMap::from([
                ("hook_blocked".into(), json!(true)),
                ("hook_name".into(), json!(block.name)),
                ("hook_phase".into(), json!("pre_tool_use")),
                ("error_kind".into(), json!(kind)),
            ]),
        })
    }

    pub fn eval_post_tool_hooks(
        &self,
        call: &ToolCall,
        result: &ToolResult,
        step: u64,
        protection: &mut KernelProtection,
        emit: &mut impl FnMut(&str, Value),
        steering: &mut Vec<String>,
    ) {
        let checks = openharness_tools::evaluate_post_tool_hooks(&self.ctx, step, call, result);
        for warning in hook_feedback(
            checks,
            HookPhase::PostToolUse,
            step,
            Some(call),
            protection,
            emit,
        ) {
            protection.hook_post_tool_warnings += 1;
            let mut params = json!({
                "step":step,"call_id":call.call_id,"tool_id":call.name,"name":warning.name,"message":warning.message
            });
            if let Some(class) = warning.error_class {
                params["error_class"] = json!(class);
            }
            emit("hook/post_tool_warning", params);
            steering.push(warning.message);
        }
    }

    pub fn eval_before_finish_hooks(
        &self,
        text: &str,
        step: u64,
        protection: &mut KernelProtection,
        emit: &mut impl FnMut(&str, Value),
    ) -> Option<HookFeedback> {
        let checks = openharness_tools::evaluate_before_finish_hooks(&self.ctx, step, text);
        hook_feedback(
            checks,
            HookPhase::BeforeFinish,
            step,
            None,
            protection,
            emit,
        )
        .into_iter()
        .next()
    }
}
