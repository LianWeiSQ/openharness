//! Blocking HTTP client for invoking OpenAI-compatible, Anthropic, and Gemini endpoints.

use std::{
    collections::BTreeMap,
    env,
    time::{Duration, Instant},
};

use openharness_protocol::{ChatMessage, ToolCall, ToolCallPolicy, ToolSchema, Usage};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    AnthropicLanguageModelConfig, FailoverChain, GeminiLanguageModelConfig, NormalizedUsage,
    OpenAiLanguageModelConfig, ProviderError, ProviderErrorKind, ProviderExecutionResult,
    ProviderStreamEvent, RetryPolicy, ToolCallAssemblyError, build_anthropic_payload_with_policy,
    build_gemini_payload, build_openai_chat_payload_with_policy,
    build_openai_responses_payload_with_policy, classify_http_error, extract_normalized_usage,
    normalize_anthropic_events, normalize_anthropic_response, normalize_gemini_events,
    normalize_openai_chat_response, normalize_openai_chat_sse_chunks,
    normalize_openai_responses_response, normalize_openai_responses_stream_events,
    normalize_provider, provider_default_base_url, provider_default_model,
    provider_requires_api_key, resilience::duration_to_ms,
};

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ProviderRequestConfig {
    pub provider: String,
    pub model: String,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default = "default_wire_api")]
    pub wire_api: String,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default)]
    pub max_output_tokens: Option<u64>,
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub stream: bool,
}

pub fn normalize_thinking_option(value: &Value) -> Result<Option<Value>, String> {
    let enabled = match value {
        Value::Null => return Ok(None),
        Value::Bool(enabled) => *enabled,
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "auto" | "default" | "" => return Ok(None),
            "enabled" | "on" | "true" => true,
            "disabled" | "off" | "false" => false,
            _ => {
                return Err(
                    "invalid thinking value (expected enabled, disabled, auto or an object)".into(),
                );
            }
        },
        Value::Object(map) => {
            if let Some(kind) = map.get("type")
                && kind.as_str().is_none_or(|s| s.trim().is_empty())
            {
                return Err("invalid thinking value (type must be a non-empty string)".into());
            }
            return Ok(Some(value.clone()));
        }
        _ => return Err("invalid thinking value (expected a boolean, string or object)".into()),
    };
    Ok(Some(
        json!({"type": if enabled { "enabled" } else { "disabled" }}),
    ))
}

fn default_wire_api() -> String {
    "chat_completions".to_string()
}

const fn default_timeout_ms() -> u64 {
    60_000
}

impl Default for ProviderRequestConfig {
    fn default() -> Self {
        Self::from_env()
    }
}

impl ProviderRequestConfig {
    #[must_use]
    pub fn from_env() -> Self {
        let provider = env::var("OPENHARNESS_PROVIDER")
            .or_else(|_| env::var("OPENAGENT_PROVIDER"))
            .ok()
            .and_then(|v| normalize_provider(Some(&v)).ok())
            .unwrap_or_else(|| "openai".to_string());
        let model = env::var("OPENHARNESS_MODEL")
            .or_else(|_| env::var("OPENAI_MODEL"))
            .or_else(|_| env::var("ANTHROPIC_MODEL"))
            .or_else(|_| env::var("GEMINI_MODEL"))
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| provider_default_model(&provider).ok().flatten())
            .unwrap_or_else(|| "gpt-4o-mini".to_string());
        let base_url = env::var("OPENHARNESS_BASE_URL")
            .or_else(|_| match provider.as_str() {
                "anthropic" => env::var("ANTHROPIC_BASE_URL"),
                "gemini" => env::var("GEMINI_BASE_URL"),
                _ => env::var("OPENAI_BASE_URL"),
            })
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| provider_default_base_url(&provider).ok().flatten());
        let api_key = resolve_api_key_from_env(&provider);
        let wire_api = env::var("OPENHARNESS_WIRE_API")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(default_wire_api);
        Self {
            provider,
            model,
            base_url,
            api_key,
            wire_api,
            timeout_ms: default_timeout_ms(),
            max_output_tokens: None,
            temperature: None,
            thinking: None,
            reasoning_effort: None,
            stream: false,
        }
    }

    /// Check configuration and credentials without opening a connection.
    pub fn preflight(&self) -> Result<(), ProviderError> {
        self.checked_endpoint().map(|_| ())
    }

    fn checked_endpoint(&self) -> Result<(String, String, Option<String>), ProviderError> {
        let provider = normalize_provider(Some(&self.provider)).map_err(|err| {
            ProviderError::new(
                ProviderErrorKind::InvalidRequest,
                &self.provider,
                &self.model,
                None,
                Some("invalid_provider".to_string()),
                err,
            )
        })?;
        let api_key = self.resolved_api_key();
        let requires_key = provider_requires_api_key(&provider).unwrap_or(true);
        let base_url = self.resolved_base_url().trim_end_matches('/').to_string();
        let url = reqwest::Url::parse(&base_url)
            .ok()
            .filter(|url| matches!(url.scheme(), "http" | "https") && url.host_str().is_some())
            .ok_or_else(|| {
                ProviderError::new(
                    ProviderErrorKind::InvalidRequest,
                    &provider,
                    &self.model,
                    None,
                    Some("invalid_base_url".into()),
                    "invalid provider base URL",
                )
            })?;
        let is_local_endpoint = url.scheme() == "http"
            && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
        if requires_key && api_key.is_none() && !is_local_endpoint {
            return Err(ProviderError::new(
                ProviderErrorKind::AuthenticationFailed,
                &provider,
                &self.model,
                None,
                Some("missing_api_key".to_string()),
                format!(
                    "missing API key for provider `{provider}` (set OPENAI_API_KEY / ANTHROPIC_API_KEY / GEMINI_API_KEY / OPENHARNESS_API_KEY)"
                ),
            ));
        }

        Ok((provider, base_url, api_key))
    }

    #[must_use]
    pub fn resolved_api_key(&self) -> Option<String> {
        match &self.api_key {
            // An explicit empty key opts out of ambient credentials for custom endpoints.
            Some(key) => (!key.trim().is_empty()).then(|| key.clone()),
            None => resolve_api_key_from_env(&self.provider),
        }
    }

    #[must_use]
    pub fn resolved_base_url(&self) -> String {
        self.base_url
            .clone()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| provider_default_base_url(&self.provider).ok().flatten())
            .unwrap_or_else(|| "https://api.openai.com/v1".to_string())
    }
}

#[must_use]
pub fn resolve_api_key_from_env(provider: &str) -> Option<String> {
    let candidates: &[&str] = match provider {
        "anthropic" => &["ANTHROPIC_API_KEY", "OPENHARNESS_API_KEY"],
        "gemini" => &["GEMINI_API_KEY", "GOOGLE_API_KEY", "OPENHARNESS_API_KEY"],
        "openrouter" => &["OPENROUTER_API_KEY", "OPENHARNESS_API_KEY"],
        "deepseek" => &["DEEPSEEK_API_KEY", "OPENHARNESS_API_KEY"],
        _ => &["OPENAI_API_KEY", "OPENHARNESS_API_KEY"],
    };
    for key in candidates {
        if let Ok(value) = env::var(key)
            && !value.trim().is_empty()
        {
            return Some(value);
        }
    }
    None
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct ProviderStepResponse {
    pub text: String,
    pub tool_calls: Vec<ToolCall>,
    pub finish_reason: String,
    pub usage: Usage,
    pub events: Vec<ProviderStreamEvent>,
}

impl ProviderStepResponse {
    #[must_use]
    pub fn reasoning_content(&self) -> Option<String> {
        let mut out = String::new();
        for event in &self.events {
            if let ProviderStreamEvent::ReasoningDelta { text } = event {
                out.push_str(text);
            }
        }
        (!out.is_empty()).then_some(out)
    }

    #[must_use]
    pub fn tool_call_errors(&self) -> Vec<&ToolCallAssemblyError> {
        self.events
            .iter()
            .filter_map(|event| match event {
                ProviderStreamEvent::ToolCallError { error } => Some(error),
                _ => None,
            })
            .collect()
    }
}

pub(crate) struct SingleAttemptOutput {
    pub response: ProviderStepResponse,
    pub usage: NormalizedUsage,
    pub latency_ms: u64,
    pub provider: String,
    pub model: String,
    pub base_url: String,
}

/// Executes one live model completion step over HTTP and returns normalized text, tool calls, and usage.
pub fn call_provider_step(
    config: &ProviderRequestConfig,
    system_prompt: Option<&str>,
    messages: &[ChatMessage],
    tools: &[ToolSchema],
) -> Result<ProviderStepResponse, String> {
    call_provider_step_typed(config, system_prompt, messages, tools)
        .map(|result| result.response)
        .map_err(|err| err.to_string())
}

/// Executes a single typed provider request with normalized usage and latency telemetry.
pub fn call_provider_step_typed(
    config: &ProviderRequestConfig,
    system_prompt: Option<&str>,
    messages: &[ChatMessage],
    tools: &[ToolSchema],
) -> Result<ProviderExecutionResult, ProviderError> {
    call_provider_step_with_retry(
        config,
        &RetryPolicy::no_retry(),
        system_prompt,
        messages,
        tools,
    )
}

/// Executes a typed provider request with bounded exponential backoff and `Retry-After` handling.
pub fn call_provider_step_with_retry(
    config: &ProviderRequestConfig,
    retry_policy: &RetryPolicy,
    system_prompt: Option<&str>,
    messages: &[ChatMessage],
    tools: &[ToolSchema],
) -> Result<ProviderExecutionResult, ProviderError> {
    FailoverChain::new(config.clone())
        .with_retry_policy(retry_policy.clone())
        .execute(system_prompt, messages, tools)
}

pub(crate) fn call_provider_step_once(
    config: &ProviderRequestConfig,
    system_prompt: Option<&str>,
    messages: &[ChatMessage],
    tools: &[ToolSchema],
) -> Result<SingleAttemptOutput, ProviderError> {
    call_provider_step_once_with_policy(
        config,
        system_prompt,
        messages,
        tools,
        &ToolCallPolicy::default(),
    )
}

pub(crate) fn call_provider_step_once_with_policy(
    config: &ProviderRequestConfig,
    system_prompt: Option<&str>,
    messages: &[ChatMessage],
    tools: &[ToolSchema],
    tool_policy: &ToolCallPolicy,
) -> Result<SingleAttemptOutput, ProviderError> {
    let (provider, base_url, api_key) = config.checked_endpoint()?;

    let effective_timeout_ms = if config.timeout_ms == 0 {
        default_timeout_ms()
    } else {
        config.timeout_ms
    };
    let client = Client::builder()
        .timeout(Duration::from_millis(effective_timeout_ms))
        .no_proxy()
        .build()
        .map_err(|err| {
            ProviderError::new(
                ProviderErrorKind::InvalidRequest,
                &provider,
                &config.model,
                None,
                Some("http_client_build_failed".to_string()),
                format!("failed to build HTTP client: {err}"),
            )
        })?;

    let mut options = BTreeMap::new();
    if let Some(value) = &config.thinking
        && let Some(thinking) = normalize_thinking_option(value).map_err(|err| {
            ProviderError::new(
                ProviderErrorKind::InvalidRequest,
                &provider,
                &config.model,
                None,
                Some("invalid_thinking".into()),
                err,
            )
        })?
    {
        options.insert("thinking".into(), thinking);
    }

    let (endpoint, payload, mut headers) = match provider.as_str() {
        "anthropic" => {
            let endpoint = if base_url.ends_with("/v1") {
                format!("{base_url}/messages")
            } else {
                format!("{base_url}/v1/messages")
            };
            let mut cfg = AnthropicLanguageModelConfig::new(
                api_key.clone().unwrap_or_default(),
                config.model.clone(),
            );
            cfg.base_url = Some(base_url.clone());
            let mut body = build_anthropic_payload_with_policy(
                &cfg,
                system_prompt,
                messages,
                tools,
                config.temperature,
                config.max_output_tokens,
                Some(&options),
                tool_policy,
            );
            body["stream"] = Value::Bool(config.stream);
            let mut headers = Vec::new();
            if let Some(key) = api_key.as_deref() {
                headers.push(("x-api-key".to_string(), key.to_string()));
            }
            headers.push(("anthropic-version".to_string(), "2023-06-01".to_string()));
            (endpoint, body, headers)
        }
        "gemini" => {
            let key = api_key.as_deref().unwrap_or_default();
            let mut cfg = GeminiLanguageModelConfig::new(key, config.model.clone());
            cfg.base_url = base_url.clone();
            let base_ep = cfg.endpoint(config.stream);
            let sep = if base_ep.contains('?') { '&' } else { '?' };
            let endpoint = if key.is_empty() {
                base_ep
            } else {
                format!("{base_ep}{sep}key={key}")
            };
            // Gemini maps generation options to a nested generationConfig.
            if let Some(max_tokens) = config.max_output_tokens {
                options.insert("max_output_tokens".into(), json!(max_tokens));
            }
            if let Some(temp) = config.temperature {
                options.insert("temperature".into(), json!(temp));
            }
            let body =
                build_gemini_payload(system_prompt, messages, tools, Some(&options), tool_policy);
            (endpoint, body, Vec::new())
        }
        _ => {
            let mut cfg = OpenAiLanguageModelConfig::new(
                api_key.clone().unwrap_or_default(),
                config.model.clone(),
            );
            cfg.base_url = base_url.clone();
            cfg.provider_id = provider.clone();
            cfg.reasoning_effort = config
                .reasoning_effort
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let (endpoint, mut body) = if config.wire_api == "responses" {
                let ep = format!("{base_url}/responses");
                let mut body = build_openai_responses_payload_with_policy(
                    &cfg,
                    system_prompt,
                    messages,
                    tools,
                    config.max_output_tokens,
                    None,
                    tool_policy,
                );
                if let Some(temp) = config.temperature {
                    body["temperature"] = json!(temp);
                }
                (ep, body)
            } else {
                let ep = format!("{base_url}/chat/completions");
                if let Some(effort) = &cfg.reasoning_effort {
                    options.insert("reasoning_effort".into(), json!(effort));
                }
                let body = build_openai_chat_payload_with_policy(
                    &cfg,
                    system_prompt,
                    messages,
                    tools,
                    config.temperature,
                    config.max_output_tokens,
                    Some(&options),
                    tool_policy,
                );
                (ep, body)
            };
            body["stream"] = Value::Bool(config.stream);
            let mut headers = Vec::new();
            if let Some(key) = api_key.as_deref() {
                headers.push(("Authorization".to_string(), format!("Bearer {key}")));
            }
            (endpoint, body, headers)
        }
    };

    headers.push(("Content-Type".to_string(), "application/json".to_string()));
    let mut request = client.post(&endpoint).json(&payload);
    for (name, value) in headers {
        request = request.header(&name, &value);
    }

    let started = Instant::now();
    let response = request.send().map_err(|err| {
        ProviderError::new(
            ProviderErrorKind::TransientUpstream { status: None },
            &provider,
            &config.model,
            None,
            Some(if err.is_timeout() {
                "request_timeout".to_string()
            } else if err.is_connect() {
                "connect_error".to_string()
            } else {
                "connection_reset_before_first_byte".to_string()
            }),
            format!("provider HTTP request failed ({endpoint}): {err}"),
        )
    })?;

    let status = response.status();
    let status_code = status.as_u16();
    let mut response_headers = BTreeMap::new();
    for (name, value) in response.headers() {
        if let Ok(text) = value.to_str() {
            response_headers.insert(name.as_str().to_ascii_lowercase(), text.to_string());
        }
    }
    let content_type = response_headers
        .get("content-type")
        .cloned()
        .unwrap_or_default();

    let raw_body = response.text().map_err(|err| {
        if status.is_success() {
            ProviderError::new(
                ProviderErrorKind::MalformedStream,
                &provider,
                &config.model,
                Some(status_code),
                Some("stream_read_interrupted".to_string()),
                format!("provider response stream interrupted after HTTP {status_code}: {err}"),
            )
        } else {
            classify_http_error(
                &provider,
                &config.model,
                status_code,
                &response_headers,
                &format!("failed to read error body: {err}"),
                &content_type,
            )
        }
    })?;

    if !status.is_success() {
        return Err(classify_http_error(
            &provider,
            &config.model,
            status_code,
            &response_headers,
            &raw_body,
            &content_type,
        ));
    }

    let is_sse = content_type
        .to_ascii_lowercase()
        .contains("text/event-stream")
        || raw_body.trim_start().starts_with("data:");

    let (events, usage) = if is_sse {
        let chunks = parse_sse_json_chunks_strict(&raw_body).map_err(|err| {
            ProviderError::new(
                ProviderErrorKind::MalformedStream,
                &provider,
                &config.model,
                Some(status_code),
                Some("malformed_sse_frame".to_string()),
                err,
            )
        })?;
        let events = match provider.as_str() {
            "anthropic" => normalize_anthropic_events(&chunks),
            "gemini" => normalize_gemini_events(&chunks),
            _ if config.wire_api == "responses" => {
                normalize_openai_responses_stream_events(&chunks)
            }
            _ => normalize_openai_chat_sse_chunks(&chunks),
        };
        let usage = extract_normalized_usage(&provider, &config.wire_api, &chunks, true);
        (events, usage)
    } else {
        let parsed: Value = serde_json::from_str(&raw_body).map_err(|err| {
            ProviderError::new(
                ProviderErrorKind::MalformedStream,
                &provider,
                &config.model,
                Some(status_code),
                Some("invalid_json_body".to_string()),
                format!("invalid JSON from provider: {err}"),
            )
        })?;
        let events = match provider.as_str() {
            "anthropic" => normalize_anthropic_response(&parsed),
            "gemini" => normalize_gemini_events(std::slice::from_ref(&parsed)),
            _ if config.wire_api == "responses" => normalize_openai_responses_response(&parsed),
            _ => normalize_openai_chat_response(&parsed),
        };
        let usage = extract_normalized_usage(
            &provider,
            &config.wire_api,
            std::slice::from_ref(&parsed),
            false,
        );
        (events, usage)
    };

    let latency_ms = duration_to_ms(started.elapsed());
    let response = assemble_provider_step(events);
    Ok(SingleAttemptOutput {
        response,
        usage: usage.with_latency_ms(latency_ms),
        latency_ms,
        provider,
        model: config.model.clone(),
        base_url,
    })
}

#[must_use]
pub fn assemble_provider_step(events: Vec<ProviderStreamEvent>) -> ProviderStepResponse {
    let mut text = String::new();
    let mut tool_calls = Vec::new();
    let mut finish_reason = "stop".to_string();
    let mut usage = Usage::default();
    for event in &events {
        match event {
            ProviderStreamEvent::TextDelta { text: delta } => text.push_str(delta),
            ProviderStreamEvent::ToolCall {
                name,
                input,
                call_id,
            } => tool_calls.push(ToolCall {
                name: name.clone(),
                input: input.clone(),
                call_id: call_id.clone(),
            }),
            ProviderStreamEvent::Finish {
                finish_reason: reason,
                usage: step_usage,
            } => {
                finish_reason = reason.clone();
                usage = step_usage.clone();
            }
            _ => {}
        }
    }
    if !tool_calls.is_empty() && finish_reason == "stop" {
        finish_reason = "tool_calls".to_string();
    }
    ProviderStepResponse {
        text,
        tool_calls,
        finish_reason,
        usage,
        events,
    }
}

fn parse_sse_json_chunks_strict(raw: &str) -> Result<Vec<Value>, String> {
    let mut chunks = Vec::new();
    let mut saw_done = false;
    for (line_idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        let Some(data) = trimmed.strip_prefix("data:") else {
            continue;
        };
        let payload = data.trim();
        if payload.is_empty() {
            continue;
        }
        if payload == "[DONE]" {
            saw_done = true;
            continue;
        }
        let value = serde_json::from_str::<Value>(payload).map_err(|err| {
            format!(
                "malformed JSON in SSE data frame at line {}: {err}",
                line_idx + 1
            )
        })?;
        chunks.push(value);
    }
    if chunks.is_empty() && !saw_done {
        return Err("SSE stream contained no valid JSON frames".to_string());
    }
    Ok(chunks)
}
