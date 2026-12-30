//! All provider-selected calls pass through this boundary after approval.
use std::collections::BTreeMap;

use crate::TurnConfig;
use openharness_protocol::{KernelProtection, ToolCall, ToolResult, ToolSchema};
use openharness_session::{EffectInvocation, FileSessionStore, SessionLease};
use openharness_tools::{
    BareTimeoutPolicy, CLUSTER_EXEC_TOOL_ID, CUSTOM_TOOL_ID, CommandPolicyDecision,
    NormalizedClusterCommand, SecretRedactor, ToolContext, Toolkit, WorkspaceBoundary,
    mcp::{
        McpTransport, RemoteMcpServerConfig, RemoteMcpToolDescriptor, bridge_tool_output,
        build_tool_descriptors_from_values, discover_mcp_server_tools, mcp_json_rpc,
        mcp_tool_definition, normalize_tool_call_result,
    },
};
use serde_json::{Value, json};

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
    remote: BTreeMap<String, RemoteTool<'a>>,
}

impl<'a> TurnTools<'a> {
    pub fn new(
        config: &'a TurnConfig,
        store: &'a FileSessionStore,
        lease: &'a SessionLease,
        toolkit: &'a Toolkit,
    ) -> Result<Self, String> {
        let mut ctx = ToolContext::new(&config.workspace);
        // ExecutionGuard owns authorization. ToolContext keeps the strict workspace
        // boundary, sensitive-file rules and subprocess environment policy.
        ctx.dangerously_skip_permissions = true;
        let full_workspace = !config.strict
            && config.command_policy.is_none()
            && config.permission_ruleset == openharness_protocol::PermissionRuleset::Full;
        ctx.allow_custom_tool = full_workspace;
        ctx.allow_workspace_delete = full_workspace;
        ctx.active_domain_scope
            .clone_from(&config.experience.active_domain_scope);
        ctx.bundled_tools.clone_from(&config.bundled_tools);
        if ctx.allow_custom_tool
            && (ctx.bundled_tools.is_some() || config.bundle_manifest_sha256.is_some())
        {
            let empty = openharness_tools::ToolsManifest::default();
            let manifest = ctx.bundled_tools.as_ref().unwrap_or(&empty);
            let digest = config.bundle_manifest_sha256.clone().unwrap_or_else(|| {
                openharness_protocol::canonical_json_fingerprint(&json!(manifest))
            });
            openharness_tools::mount_workspace_tools(&config.workspace, manifest, &digest)
                .map_err(|e| format!("cannot mount workspace tools: {e}"))?;
        }
        ctx.bare_timeout_policy = BareTimeoutPolicy::AutoSecondsWhenSmall;
        ctx.command_policy.clone_from(&config.command_policy);
        // ContextPack persists and folds the full redacted read once.
        ctx.defer_read_folding = true;
        ctx.agent_options.insert(
            "artifacts_dir".into(),
            json!(store.artifacts_dir(&config.session_id)),
        );
        let mut remote = BTreeMap::new();
        let offline = config.preset.as_deref() == Some("airgap-diag")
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
            remote,
        })
    }

    pub fn schemas(&self) -> Vec<ToolSchema> {
        let mut schemas = self.toolkit.get_all_tools("local");
        schemas.extend(
            self.remote
                .values()
                .map(|t| mcp_tool_definition(&t.descriptor, "mcp").tool_schema()),
        );
        schemas.retain(|s| s.name != CUSTOM_TOOL_ID || self.ctx.allow_custom_tool);
        schemas.retain(|s| match &self.ctx.command_policy {
            Some(policy) => {
                !policy.is_tool_disabled(&s.name)
                    && (policy.enabled || s.name != CLUSTER_EXEC_TOOL_ID)
            }
            None => s.name != CLUSTER_EXEC_TOOL_ID,
        });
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
                        metadata: out.metadata,
                    }
                }
                Err(error) => ToolResult {
                    call_id: call.call_id.clone(),
                    output: String::new(),
                    error: Some(error),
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
        sanitize_result(&mut result, call.name == CUSTOM_TOOL_ID);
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
        let result = result?;
        protection.redacted_secrets_count = protection.redacted_secrets_count.saturating_add(
            result
                .metadata
                .get("redaction_count")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        );
        if call.name == CUSTOM_TOOL_ID {
            custom_tool_event(call, step, &result, protection, emit);
        }
        let method = if result.error.is_some() {
            "item/toolCall/failed"
        } else {
            "item/toolCall/completed"
        };
        emit(
            method,
            json!({
                "step": step, "call_id": call.call_id, "name": call.name,
                "output_bytes": result.output.len(), "error": result.error, "kernel_protection": protection,
            }),
        );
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
    let record = |values: &mut Vec<String>, v: &str| {
        if !values.iter().any(|s| s == v) {
            values.push(v.into());
        }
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

fn sanitize_result(result: &mut ToolResult, custom: bool) {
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
            || (custom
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
