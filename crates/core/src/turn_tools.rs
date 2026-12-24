//! All provider-selected calls pass through this boundary after approval.
use std::collections::BTreeMap;

use crate::TurnConfig;
use openharness_protocol::{KernelProtection, ToolCall, ToolResult, ToolSchema};
use openharness_session::{EffectInvocation, FileSessionStore, SessionLease};
use openharness_tools::{
    SecretRedactor, ToolContext, Toolkit, WorkspaceBoundary,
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
        // ContextPack persists and folds the full redacted read once.
        ctx.defer_read_folding = true;
        ctx.agent_options.insert(
            "artifacts_dir".into(),
            json!(store.artifacts_dir(&config.session_id)),
        );
        let mut remote = BTreeMap::new();
        for server in config.mcp.servers.iter().filter(|s| s.enabled) {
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
        schemas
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
        if let Some(code) = result.metadata.get("returncode").and_then(Value::as_i64)
            && code != 0
        {
            result.error = Some(format!(
                "Command exited with code {code}: {}",
                result.output
            ));
        }
        sanitize_result(&mut result);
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
        let controlled = self.remote.contains_key(&call.name)
            || self
                .toolkit
                .registry
                .get(&call.name)
                .is_some_and(|tool| !tool.execution_schema.read_only);
        let result = if controlled {
            let invocation = EffectInvocation::new(
                &self.config.session_id,
                &self.config.turn_id,
                step,
                &call.name,
                call.input.clone(),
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
                    "{} effect is in doubt, manual reconciliation required",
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
            result
        } else {
            self.invoke(call)
        };
        protection.redacted_secrets_count = protection.redacted_secrets_count.saturating_add(
            result
                .metadata
                .get("redaction_count")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        );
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
}

fn sanitize_result(result: &mut ToolResult) {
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
    result.metadata.retain(|key, _| key == "returncode");
    result
        .metadata
        .insert("redaction_count".into(), json!(count));
}
