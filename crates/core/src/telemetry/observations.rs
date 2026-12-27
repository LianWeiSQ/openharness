//! Map one session to a trace, with a root span for each individual turn.
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use openharness_protocol::{ChatMessage, KernelProtection, ToolCall, ToolResult, TurnStopReason};
use openharness_provider::{NormalizedUsage, ProviderExecutionMetadata, ProviderStepResponse};
use serde_json::{Value, json};

use super::LangfuseExporter;
use crate::{FoldedToolOutput, TurnConfig, runtime::now_ms};

fn id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    format!(
        "oh-{:x}-{:x}-{:x}",
        now_ms(),
        std::process::id(),
        NEXT.fetch_add(1, Relaxed)
    )
}

// Gregorian civil date from Unix days, using a March-based 400-year cycle.
fn iso(ms: u64) -> String {
    let days = ms / 86_400_000 + 719_468;
    let era = days / 146097;
    let day = days % 146097;
    let year = (day - day / 1460 + day / 36524 - day / 146096) / 365;
    let ordinal = day - (365 * year + year / 4 - year / 100);
    let month = (5 * ordinal + 2) / 153;
    let date = ordinal - (153 * month + 2) / 5 + 1;
    let year = era * 400 + year + u64::from(month >= 10);
    let month = (month + 2) % 12 + 1;
    format!(
        "{year:04}-{month:02}-{date:02}T{:02}:{:02}:{:02}.{:03}Z",
        ms / 3_600_000 % 24,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

pub(crate) struct TurnTrace<'a> {
    exporter: &'a LangfuseExporter,
    config: &'a TurnConfig,
    trace_id: &'a str,
    root: String,
    start: u64,
    initial: KernelProtection,
    finished: bool,
}

impl LangfuseExporter {
    pub(crate) fn start<'a>(
        &'a self,
        config: &'a TurnConfig,
        initial: KernelProtection,
    ) -> Option<TurnTrace<'a>> {
        self.active.as_ref()?;
        let trace_id = config
            .trace_id
            .as_deref()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or(&config.session_id);
        Some(TurnTrace {
            exporter: self,
            config,
            trace_id,
            root: id(),
            start: now_ms(),
            initial,
            finished: false,
        })
    }
}

impl TurnTrace<'_> {
    fn send(&self, kind: &str, body: Value) {
        self.exporter.enqueue(
            json!({"id":id(),"timestamp":iso(now_ms()),"type":kind,"body":body}),
            kind == "trace-create",
        );
    }

    pub(crate) fn observe(&self, method: &str, params: &Value) {
        let name = match method {
            "policy/command_blocked" => method,
            "guard/warning" => params["code"].as_str().unwrap_or("guard/warning"),
            "turn/approval_resolved" => "approval_decision",
            _ => return,
        };
        self.send(
            "event-create",
            json!({
                "id": id(),
                "traceId": self.trace_id,
                "parentObservationId": self.root,
                "startTime": iso(now_ms()),
                "name": name,
                "metadata": params,
                "level": if matches!(method,"guard/warning"|"policy/command_blocked") { "WARNING" } else { "DEFAULT" },
            }),
        );
    }

    pub(crate) fn generation(
        &self,
        step: u64,
        start: u64,
        messages: &[ChatMessage],
        response: &Result<ProviderStepResponse, String>,
        metadata: Option<&ProviderExecutionMetadata>,
    ) {
        let end = now_ms().max(start);
        let mut usage = NormalizedUsage::default();
        let (output, tools) = match response {
            Ok(reply) => {
                if let Some(meta) = metadata {
                    usage = meta.usage.clone();
                } else {
                    crate::live_model::accumulate_usage(&mut usage, None, &reply.usage);
                }
                (
                    reply.text.as_str(),
                    reply
                        .tool_calls
                        .iter()
                        .map(|t| t.name.as_str())
                        .collect::<Vec<_>>(),
                )
            }
            Err(error) => (error.as_str(), Vec::new()),
        };
        let model = metadata.map_or(&self.config.model_id, |m| &m.model);
        self.send(
            "generation-create",
            json!({
                "id": id(),
                "traceId": self.trace_id,
                "parentObservationId": self.root,
                "name": "provider.step",
                "model": model,
                "startTime": iso(start),
                "endTime": iso(end),
                "input": {
                    "message_count": messages.len(),
                    "last_message": messages.last().map(|m| &m.content),
                },
                "output": output,
                "level": if response.is_err() { "ERROR" } else { "DEFAULT" },
                "usage": {
                    "input": usage.input_tokens,
                    "output": usage.output_tokens,
                    "total": usage.total_tokens,
                    "unit": "TOKENS",
                },
                "metadata": {
                    "step": step,
                    "cached_input_tokens": usage.cached_input_tokens,
                    "reasoning_tokens": usage.reasoning_tokens,
                    "tool_names": tools,
                    "duration_ms": end - start,
                }
            }),
        );
    }

    pub(crate) fn tool(
        &self,
        step: u64,
        call: &ToolCall,
        result: &ToolResult,
        folded: &FoldedToolOutput,
        start: u64,
        end: u64,
    ) {
        let success = result.error.is_none();
        self.send(
            "span-create",
            json!({
                "id": id(),
                "traceId": self.trace_id,
                "parentObservationId": self.root,
                "name": call.name,
                "startTime": iso(start),
                "endTime": iso(end.max(start)),
                "level": if success { "DEFAULT" } else { "ERROR" },
                "statusMessage": if success { "success" } else { "failed" },
                "metadata": {
                    "step": step,
                    "call_id": call.call_id,
                    "success": success,
                    "duration_ms": end.saturating_sub(start),
                    "folded": folded.folded,
                    "artifact_id": folded.artifact.as_ref().map(|a| &a.artifact_id),
                    "original_bytes": folded.original_bytes,
                    "projected_bytes": folded.projected_content.len(),
                }
            }),
        );
    }

    pub(crate) fn finish(
        &mut self,
        reason: TurnStopReason,
        answer: &str,
        protection: &KernelProtection,
    ) {
        self.finished = true;
        let cfg = self.config;
        let mut metadata = json!(protection);
        metadata["preset"] = json!(cfg.preset);
        metadata["stop_reason"] = json!(reason);
        metadata["turn_id"] = json!(cfg.turn_id);
        let mut ids = cfg.recalled_experience_ids.clone();
        for hit in &protection.recalled_experiences {
            if !ids.contains(&hit.exp_id) {
                ids.push(hit.exp_id.clone());
            }
        }
        metadata["recalled_experience_ids"] = json!(ids);
        let end = now_ms().max(self.start);
        self.send(
            "span-create",
            json!({
                "id": self.root,
                "traceId": self.trace_id,
                "name": "openharness.turn",
                "startTime": iso(self.start),
                "endTime": iso(end),
                "metadata": metadata,
                "level": if reason == TurnStopReason::Failed { "ERROR" } else { "DEFAULT" },
                "statusMessage": reason,
            }),
        );
        let mut tags = vec![json!(reason)];
        if let Some(preset) = &cfg.preset {
            tags.push(json!(preset));
        }
        self.send(
            "trace-create",
            json!({
                "id": self.trace_id,
                "sessionId": cfg.session_id,
                "name": "openharness.session",
                "input": cfg.prompt,
                "output": answer,
                "timestamp": iso(self.start),
                "tags": tags,
                "metadata": metadata,
            }),
        );
    }
}

impl Drop for TurnTrace<'_> {
    fn drop(&mut self) {
        // Persistence or tool setup may fail before the normal terminal event.
        if !self.finished {
            self.finish(TurnStopReason::Failed, "", &self.initial.clone());
        }
    }
}

#[cfg(test)]
#[test]
fn utc_timestamps_handle_leap_days_and_milliseconds() {
    assert_eq!(iso(0), "1970-01-01T00:00:00.000Z");
    assert_eq!(iso(951_782_400_123), "2000-02-29T00:00:00.123Z");
    assert_eq!(iso(1_704_067_199_999), "2023-12-31T23:59:59.999Z");
}
