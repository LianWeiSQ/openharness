//! Blocking HTTP client for invoking OpenAI-compatible, Anthropic, and Gemini endpoints.

use std::{collections::BTreeMap, env, time::Duration};

use openharness_protocol::{ChatMessage, ToolCall, ToolCallPolicy, ToolSchema, Usage};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    AnthropicLanguageModelConfig, GeminiLanguageModelConfig, OpenAiLanguageModelConfig,
    ProviderStreamEvent, build_anthropic_payload, build_gemini_payload, build_openai_chat_payload,
    build_openai_responses_payload, normalize_anthropic_events, normalize_anthropic_response,
    normalize_gemini_events, normalize_openai_chat_response, normalize_openai_chat_sse_chunks,
    normalize_openai_responses_response, normalize_openai_responses_stream_events,
    normalize_provider, provider_default_base_url, provider_default_model,
    provider_requires_api_key, summarize_http_error_body,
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
    #[serde(default)]
    pub stream: bool,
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
            stream: false,
        }
    }

    #[must_use]
    pub fn resolved_api_key(&self) -> Option<String> {
        self.api_key
            .clone()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| resolve_api_key_from_env(&self.provider))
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

/// Executes one live model completion step over HTTP and returns normalized text, tool calls, and usage.
pub fn call_provider_step(
    config: &ProviderRequestConfig,
    system_prompt: Option<&str>,
    messages: &[ChatMessage],
    tools: &[ToolSchema],
) -> Result<ProviderStepResponse, String> {
    let provider = normalize_provider(Some(&config.provider))?;
    let api_key = config.resolved_api_key();
    let requires_key = provider_requires_api_key(&provider).unwrap_or(true);
    let base_url = config.resolved_base_url().trim_end_matches('/').to_string();
    let is_local_endpoint = base_url.starts_with("http://127.0.0.1")
        || base_url.starts_with("http://localhost")
        || base_url.starts_with("http://[::1]");
    if requires_key && api_key.is_none() && !is_local_endpoint {
        return Err(format!(
            "missing API key for provider `{provider}` (set OPENAI_API_KEY / ANTHROPIC_API_KEY / GEMINI_API_KEY / OPENHARNESS_API_KEY)"
        ));
    }

    let client = Client::builder()
        .timeout(Duration::from_millis(config.timeout_ms.max(1_000)))
        .no_proxy()
        .build()
        .map_err(|err| format!("failed to build HTTP client: {err}"))?;

    let mut options = BTreeMap::new();
    if let Some(max_tokens) = config.max_output_tokens {
        options.insert("max_output_tokens".to_string(), json!(max_tokens));
    }
    if let Some(temp) = config.temperature {
        options.insert("temperature".to_string(), json!(temp));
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
            let mut body = build_anthropic_payload(
                &cfg,
                system_prompt,
                messages,
                tools,
                config.temperature,
                config.max_output_tokens,
                Some(&options),
            );
            if config.stream {
                body["stream"] = Value::Bool(true);
            }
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
            let body = build_gemini_payload(
                system_prompt,
                messages,
                tools,
                Some(&options),
                &ToolCallPolicy::default(),
            );
            (endpoint, body, Vec::new())
        }
        _ => {
            let mut cfg = OpenAiLanguageModelConfig::new(
                api_key.clone().unwrap_or_default(),
                config.model.clone(),
            );
            cfg.base_url = base_url.clone();
            cfg.provider_id = provider.clone();
            let (endpoint, mut body) = if config.wire_api == "responses" {
                let ep = format!("{base_url}/responses");
                let body = build_openai_responses_payload(
                    &cfg,
                    system_prompt,
                    messages,
                    tools,
                    config.max_output_tokens,
                    Some(&options),
                );
                (ep, body)
            } else {
                let ep = format!("{base_url}/chat/completions");
                let body = build_openai_chat_payload(
                    &cfg,
                    system_prompt,
                    messages,
                    tools,
                    config.temperature,
                    config.max_output_tokens,
                    Some(&options),
                );
                (ep, body)
            };
            if config.stream {
                body["stream"] = Value::Bool(true);
            }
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

    let response = request
        .send()
        .map_err(|err| format!("provider HTTP request failed ({endpoint}): {err}"))?;
    let status = response.status();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let raw_body = response
        .text()
        .map_err(|err| format!("failed to read provider response body: {err}"))?;

    if !status.is_success() {
        let summary = summarize_http_error_body(&raw_body, &content_type);
        return Err(format!(
            "provider returned HTTP {}: {summary}",
            status.as_u16()
        ));
    }

    let events = if content_type.contains("text/event-stream") || raw_body.starts_with("data:") {
        let chunks = parse_sse_json_chunks(&raw_body);
        match provider.as_str() {
            "anthropic" => normalize_anthropic_events(&chunks),
            "gemini" => normalize_gemini_events(&chunks),
            _ if config.wire_api == "responses" => {
                normalize_openai_responses_stream_events(&chunks)
            }
            _ => normalize_openai_chat_sse_chunks(&chunks),
        }
    } else {
        let parsed: Value = serde_json::from_str(&raw_body)
            .map_err(|err| format!("invalid JSON from provider: {err}"))?;
        match provider.as_str() {
            "anthropic" => normalize_anthropic_response(&parsed),
            "gemini" => normalize_gemini_events(&[parsed]),
            _ if config.wire_api == "responses" => normalize_openai_responses_response(&parsed),
            _ => normalize_openai_chat_response(&parsed),
        }
    };

    Ok(assemble_provider_step(events))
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

fn parse_sse_json_chunks(raw: &str) -> Vec<Value> {
    let mut chunks = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        let Some(data) = trimmed.strip_prefix("data:") else {
            continue;
        };
        let payload = data.trim();
        if payload.is_empty() || payload == "[DONE]" {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<Value>(payload) {
            chunks.push(value);
        }
    }
    chunks
}
