//! Typed provider error taxonomy, bounded Retry-After exponential backoff,
//! ordered multi-endpoint failover, and normalized multi-vendor usage accounting.

use std::{
    collections::BTreeMap,
    fmt,
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use openharness_protocol::{ChatMessage, ToolCallPolicy, ToolSchema, Usage};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{
    ProviderRequestConfig, ProviderStepResponse, ProviderStreamEvent,
    client::{call_provider_step_once, call_provider_step_once_with_policy},
    normalize_provider, summarize_http_error_body,
};

static JITTER_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Structured classification of provider failures across OpenAI-compatible,
/// Anthropic, and Gemini endpoints.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProviderErrorKind {
    /// HTTP 429 or vendor rate-limit error with optional parsed retry window.
    RateLimited { retry_after_ms: Option<u64> },
    /// Retryable upstream failure (HTTP 500/502/503/504/529, 408, timeout, or pre-first-byte reset).
    TransientUpstream { status: Option<u16> },
    /// Prompt/messages exceed the model's context window; caller should compact rather than blindly retry.
    ContextWindowExceeded,
    /// HTTP 401/403 or invalid credential error; fail fast without retrying.
    AuthenticationFailed,
    /// Client/contract error (e.g. HTTP 400/404/422) unrelated to context length or credentials.
    InvalidRequest,
    /// Malformed JSON payload, corrupt SSE frame, or stream interrupted after response headers arrived.
    MalformedStream,
}

impl ProviderErrorKind {
    /// Returns `true` when the failure is safe to retry on the same endpoint before irreversible side effects.
    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::RateLimited { .. } | Self::TransientUpstream { .. }
        )
    }

    /// Returns `true` when upper layers should compact conversation context instead of retrying verbatim.
    #[must_use]
    pub const fn should_compact_context(&self) -> bool {
        matches!(self, Self::ContextWindowExceeded)
    }

    /// Returns the server-advised retry delay in milliseconds, if parsed from headers or body.
    #[must_use]
    pub const fn retry_after_ms(&self) -> Option<u64> {
        match self {
            Self::RateLimited { retry_after_ms } => *retry_after_ms,
            _ => None,
        }
    }

    /// Stable machine-readable label for logging and metrics.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::RateLimited { .. } => "rate_limited",
            Self::TransientUpstream { .. } => "transient_upstream",
            Self::ContextWindowExceeded => "context_window_exceeded",
            Self::AuthenticationFailed => "authentication_failed",
            Self::InvalidRequest => "invalid_request",
            Self::MalformedStream => "malformed_stream",
        }
    }
}

/// Trace entry recorded for each failed attempt during retry and failover execution.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RetryAttemptRecord {
    pub endpoint_index: usize,
    pub provider: String,
    pub model: String,
    pub attempt: u32,
    pub error_kind: ProviderErrorKind,
    pub status: Option<u16>,
    pub delay_ms: u64,
    pub respected_retry_after: bool,
    pub message: String,
}

/// Rich typed error returned by provider requests, retries, and failover chains.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProviderError {
    pub kind: ProviderErrorKind,
    pub provider: Box<str>,
    pub model: Box<str>,
    pub status: Option<u16>,
    pub code: Option<Box<str>>,
    pub message: Box<str>,
    pub attempt_count: u32,
    pub total_backoff_ms: u64,
    pub retry_trace: Box<[RetryAttemptRecord]>,
}

impl ProviderError {
    #[must_use]
    pub fn new(
        kind: ProviderErrorKind,
        provider: impl Into<String>,
        model: impl Into<String>,
        status: Option<u16>,
        code: Option<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            provider: provider.into().into_boxed_str(),
            model: model.into().into_boxed_str(),
            status,
            code: code.map(String::into_boxed_str),
            message: message.into().into_boxed_str(),
            attempt_count: 1,
            total_backoff_ms: 0,
            retry_trace: Vec::new().into_boxed_slice(),
        }
    }

    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        self.kind.is_retryable()
    }

    #[must_use]
    pub const fn retry_after_ms(&self) -> Option<u64> {
        self.kind.retry_after_ms()
    }

    #[must_use]
    pub fn with_execution_trace(
        mut self,
        attempt_count: u32,
        total_backoff_ms: u64,
        retry_trace: Vec<RetryAttemptRecord>,
    ) -> Self {
        self.attempt_count = attempt_count;
        self.total_backoff_ms = total_backoff_ms;
        self.retry_trace = retry_trace.into_boxed_slice();
        self
    }
}

impl fmt::Display for ProviderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "provider `{}` model `{}` failed ({}",
            self.provider,
            self.model,
            self.kind.as_str()
        )?;
        if let Some(status) = self.status {
            write!(f, ", HTTP {status}")?;
        }
        if let Some(code) = self.code.as_deref().filter(|value| !value.is_empty()) {
            write!(f, ", code={code}")?;
        }
        write!(
            f,
            ", attempts={}, backoff_ms={}): {}",
            self.attempt_count, self.total_backoff_ms, self.message
        )
    }
}

impl std::error::Error for ProviderError {}

/// Jitter strategy applied to exponential backoff delays.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JitterMode {
    /// Deterministic zero-jitter backoff (recommended for tests).
    None,
    /// Bounded jitter in `[50%, 100%]` of the capped exponential delay (production default).
    #[default]
    Bounded,
}

/// Configuration for bounded exponential backoff and `Retry-After` handling.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RetryPolicy {
    /// Total number of attempts including the initial attempt (minimum effective value: 1).
    pub max_attempts: u32,
    /// Base delay in milliseconds before the first retry (attempt 1 -> 2).
    pub base_delay_ms: u64,
    /// Hard upper bound in milliseconds for both exponential backoff and server `Retry-After`.
    pub max_delay_ms: u64,
    /// Jitter strategy applied when server `Retry-After` is absent.
    pub jitter_mode: JitterMode,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            base_delay_ms: 250,
            max_delay_ms: 30_000,
            jitter_mode: JitterMode::Bounded,
        }
    }
}

impl RetryPolicy {
    /// Policy that performs exactly one attempt with zero retries.
    #[must_use]
    pub const fn no_retry() -> Self {
        Self {
            max_attempts: 1,
            base_delay_ms: 0,
            max_delay_ms: 0,
            jitter_mode: JitterMode::None,
        }
    }

    /// Deterministic zero-jitter policy useful for tests and reproducible simulations.
    #[must_use]
    pub const fn deterministic(max_attempts: u32, base_delay_ms: u64, max_delay_ms: u64) -> Self {
        Self {
            max_attempts,
            base_delay_ms,
            max_delay_ms,
            jitter_mode: JitterMode::None,
        }
    }

    /// Effective attempt count (always at least 1).
    #[must_use]
    pub const fn effective_max_attempts(&self) -> u32 {
        if self.max_attempts == 0 {
            1
        } else {
            self.max_attempts
        }
    }

    /// Computes the delay in milliseconds before retrying after failed 1-based `attempt`.
    ///
    /// When `retry_after_ms` is present, the server hint takes precedence and is bounded by
    /// `self.max_delay_ms` to prevent absurd values from stalling the caller.
    #[must_use]
    pub fn compute_delay_ms(&self, attempt: u32, retry_after_ms: Option<u64>) -> u64 {
        if let Some(server_delay_ms) = retry_after_ms {
            return server_delay_ms.min(self.max_delay_ms);
        }
        let shift = attempt.saturating_sub(1).min(31);
        let exponential = self.base_delay_ms.saturating_mul(1_u64 << shift);
        let capped = exponential.min(self.max_delay_ms);
        match self.jitter_mode {
            JitterMode::None => capped,
            JitterMode::Bounded => apply_bounded_jitter(capped),
        }
    }

    /// Executes `operation` with retries according to this policy, delegating sleeps to `sleep_fn`.
    pub fn execute_with_sleeper<T, F, S>(
        &self,
        endpoint_index: usize,
        provider: &str,
        model: &str,
        mut operation: F,
        mut sleep_fn: S,
    ) -> Result<(T, RetryExecutionStats), ProviderError>
    where
        F: FnMut(u32) -> Result<T, ProviderError>,
        S: FnMut(Duration),
    {
        let max_attempts = self.effective_max_attempts();
        let mut attempt_count = 0_u32;
        let mut total_backoff_ms = 0_u64;
        let mut retry_trace = Vec::new();
        let mut events = Vec::new();

        for attempt in 1..=max_attempts {
            attempt_count = attempt;
            match operation(attempt) {
                Ok(value) => {
                    return Ok((
                        value,
                        RetryExecutionStats {
                            attempt_count,
                            total_backoff_ms,
                            retry_trace,
                            events,
                        },
                    ));
                }
                Err(error) => {
                    let can_retry = error.is_retryable() && attempt < max_attempts;
                    let retry_after = error.retry_after_ms();
                    let delay_ms = if can_retry {
                        self.compute_delay_ms(attempt, retry_after)
                    } else {
                        0
                    };
                    retry_trace.push(RetryAttemptRecord {
                        endpoint_index,
                        provider: provider.to_string(),
                        model: model.to_string(),
                        attempt,
                        error_kind: error.kind.clone(),
                        status: error.status,
                        delay_ms,
                        respected_retry_after: can_retry && retry_after.is_some(),
                        message: error.message.to_string(),
                    });
                    if can_retry {
                        total_backoff_ms = total_backoff_ms.saturating_add(delay_ms);
                        events.push(ProviderStreamEvent::Retry {
                            attempt: u64::from(attempt),
                            max_attempts: u64::from(max_attempts),
                            delay_ms,
                            model: model.to_string(),
                            reason: format!("{}: {}", error.kind.as_str(), error.message),
                        });
                        if delay_ms > 0 {
                            sleep_fn(Duration::from_millis(delay_ms));
                        }
                    } else {
                        return Err(error.with_execution_trace(
                            attempt_count,
                            total_backoff_ms,
                            retry_trace,
                        ));
                    }
                }
            }
        }

        Err(ProviderError::new(
            ProviderErrorKind::TransientUpstream { status: None },
            provider,
            model,
            None,
            None,
            "retry loop exhausted without a terminal result",
        )
        .with_execution_trace(attempt_count, total_backoff_ms, retry_trace))
    }
}

/// Summary of attempts and backoff delays observed during retry execution.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct RetryExecutionStats {
    pub attempt_count: u32,
    pub total_backoff_ms: u64,
    pub retry_trace: Vec<RetryAttemptRecord>,
    pub events: Vec<ProviderStreamEvent>,
}

/// Normalized token and latency accounting unified across OpenAI, Anthropic, and Gemini.
///
/// Accounting invariant across all vendors:
/// - `input_tokens` represents total input tokens (`uncached_input_tokens + cached_input_tokens + cache_creation_input_tokens`).
/// - `output_tokens` represents total output tokens including `reasoning_tokens`.
/// - `total_tokens` equals `input_tokens + output_tokens`.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct NormalizedUsage {
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub uncached_input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
    pub cost: f64,
    pub latency_ms: Option<u64>,
}

impl NormalizedUsage {
    #[must_use]
    pub const fn to_protocol_usage(&self) -> Usage {
        Usage {
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cost: self.cost,
        }
    }

    #[must_use]
    pub const fn with_latency_ms(mut self, latency_ms: u64) -> Self {
        self.latency_ms = Some(latency_ms);
        self
    }
}

/// Policy controlling which error classes trigger failover to the next endpoint in a chain.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct FailoverPolicy {
    pub failover_on_rate_limit: bool,
    pub failover_on_transient_upstream: bool,
    pub failover_on_auth_failed: bool,
    pub failover_on_context_window: bool,
    pub failover_on_invalid_request: bool,
    pub failover_on_malformed_stream: bool,
}

impl Default for FailoverPolicy {
    fn default() -> Self {
        Self {
            failover_on_rate_limit: true,
            failover_on_transient_upstream: true,
            failover_on_auth_failed: false,
            failover_on_context_window: false,
            failover_on_invalid_request: false,
            failover_on_malformed_stream: false,
        }
    }
}

impl FailoverPolicy {
    #[must_use]
    pub const fn should_failover(&self, kind: &ProviderErrorKind) -> bool {
        match kind {
            ProviderErrorKind::RateLimited { .. } => self.failover_on_rate_limit,
            ProviderErrorKind::TransientUpstream { .. } => self.failover_on_transient_upstream,
            ProviderErrorKind::AuthenticationFailed => self.failover_on_auth_failed,
            ProviderErrorKind::ContextWindowExceeded => self.failover_on_context_window,
            ProviderErrorKind::InvalidRequest => self.failover_on_invalid_request,
            ProviderErrorKind::MalformedStream => self.failover_on_malformed_stream,
        }
    }
}

/// One ordered endpoint entry inside a [`FailoverChain`].
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct FailoverEndpoint {
    pub config: ProviderRequestConfig,
    #[serde(default)]
    pub retry_policy: Option<RetryPolicy>,
    #[serde(default)]
    pub label: Option<String>,
}

impl FailoverEndpoint {
    #[must_use]
    pub fn new(config: ProviderRequestConfig) -> Self {
        Self {
            config,
            retry_policy: None,
            label: None,
        }
    }

    #[must_use]
    pub fn with_retry_policy(mut self, retry_policy: RetryPolicy) -> Self {
        self.retry_policy = Some(retry_policy);
        self
    }

    #[must_use]
    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }
}

/// Execution telemetry describing which endpoint served the request, retry/failover history,
/// normalized token usage, and wall-clock latency.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct ProviderExecutionMetadata {
    pub provider: String,
    pub model: String,
    pub base_url: String,
    pub endpoint_index: usize,
    pub endpoint_label: Option<String>,
    pub failover_occurred: bool,
    pub primary_provider: String,
    pub primary_model: String,
    pub attempt_count: u32,
    pub endpoint_attempt_count: u32,
    pub total_backoff_ms: u64,
    pub latency_ms: u64,
    pub winning_request_latency_ms: u64,
    pub usage: NormalizedUsage,
    pub retry_trace: Vec<RetryAttemptRecord>,
}

/// Combined response and resilience telemetry returned by typed provider execution.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct ProviderExecutionResult {
    pub response: ProviderStepResponse,
    pub metadata: ProviderExecutionMetadata,
}

/// Ordered multi-endpoint failover chain (`Primary -> Fallback 1 -> Fallback 2 -> ...`).
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct FailoverChain {
    endpoints: Vec<FailoverEndpoint>,
    default_retry_policy: RetryPolicy,
    failover_policy: FailoverPolicy,
}

/// Alias matching issue terminology (`FailoverProvider`).
pub type FailoverProvider = FailoverChain;

impl FailoverChain {
    #[must_use]
    pub fn new(primary: ProviderRequestConfig) -> Self {
        Self {
            endpoints: vec![FailoverEndpoint::new(primary)],
            default_retry_policy: RetryPolicy::default(),
            failover_policy: FailoverPolicy::default(),
        }
    }

    pub fn from_configs(configs: Vec<ProviderRequestConfig>) -> Result<Self, ProviderError> {
        let mut iter = configs.into_iter();
        let Some(primary) = iter.next() else {
            return Err(ProviderError::new(
                ProviderErrorKind::InvalidRequest,
                "unknown",
                "unknown",
                None,
                Some("empty_failover_chain".to_string()),
                "failover chain requires at least one endpoint",
            ));
        };
        let mut chain = Self::new(primary);
        for fallback in iter {
            chain.endpoints.push(FailoverEndpoint::new(fallback));
        }
        Ok(chain)
    }

    #[must_use]
    pub fn with_fallback(mut self, config: ProviderRequestConfig) -> Self {
        self.endpoints.push(FailoverEndpoint::new(config));
        self
    }

    #[must_use]
    pub fn with_endpoint(mut self, endpoint: FailoverEndpoint) -> Self {
        self.endpoints.push(endpoint);
        self
    }

    #[must_use]
    pub fn with_retry_policy(mut self, retry_policy: RetryPolicy) -> Self {
        self.default_retry_policy = retry_policy;
        self
    }

    #[must_use]
    pub fn with_failover_policy(mut self, failover_policy: FailoverPolicy) -> Self {
        self.failover_policy = failover_policy;
        self
    }

    #[must_use]
    pub fn endpoints(&self) -> &[FailoverEndpoint] {
        &self.endpoints
    }

    #[must_use]
    pub const fn retry_policy(&self) -> &RetryPolicy {
        &self.default_retry_policy
    }

    #[must_use]
    pub const fn failover_policy(&self) -> &FailoverPolicy {
        &self.failover_policy
    }

    /// Executes the turn against the ordered endpoint chain using real wall-clock sleep for backoff.
    pub fn execute(
        &self,
        system_prompt: Option<&str>,
        messages: &[ChatMessage],
        tools: &[ToolSchema],
    ) -> Result<ProviderExecutionResult, ProviderError> {
        self.execute_with_policy(system_prompt, messages, tools, &ToolCallPolicy::default())
    }

    pub fn execute_with_policy(
        &self,
        system_prompt: Option<&str>,
        messages: &[ChatMessage],
        tools: &[ToolSchema],
        tool_policy: &ToolCallPolicy,
    ) -> Result<ProviderExecutionResult, ProviderError> {
        self.execute_with_policy_and_sleeper(
            system_prompt,
            messages,
            tools,
            tool_policy,
            thread::sleep,
        )
    }

    /// Executes the turn against the ordered endpoint chain with an injectable sleep hook.
    pub fn execute_with_sleeper<S>(
        &self,
        system_prompt: Option<&str>,
        messages: &[ChatMessage],
        tools: &[ToolSchema],
        sleep_fn: S,
    ) -> Result<ProviderExecutionResult, ProviderError>
    where
        S: FnMut(Duration),
    {
        self.execute_with_policy_and_sleeper(
            system_prompt,
            messages,
            tools,
            &ToolCallPolicy::default(),
            sleep_fn,
        )
    }

    pub fn execute_with_policy_and_sleeper<S>(
        &self,
        system_prompt: Option<&str>,
        messages: &[ChatMessage],
        tools: &[ToolSchema],
        tool_policy: &ToolCallPolicy,
        mut sleep_fn: S,
    ) -> Result<ProviderExecutionResult, ProviderError>
    where
        S: FnMut(Duration),
    {
        let Some(primary) = self.endpoints.first() else {
            return Err(ProviderError::new(
                ProviderErrorKind::InvalidRequest,
                "unknown",
                "unknown",
                None,
                Some("empty_failover_chain".to_string()),
                "failover chain requires at least one endpoint",
            ));
        };
        let primary_provider = normalize_provider(Some(&primary.config.provider))
            .unwrap_or_else(|_| primary.config.provider.clone());
        let primary_model = primary.config.model.clone();

        let started_at = Instant::now();
        let mut total_attempts = 0_u32;
        let mut total_backoff_ms = 0_u64;
        let mut all_retry_trace = Vec::new();
        let mut lifecycle_events = Vec::new();

        for (endpoint_index, endpoint) in self.endpoints.iter().enumerate() {
            let policy = endpoint
                .retry_policy
                .as_ref()
                .unwrap_or(&self.default_retry_policy);
            let endpoint_provider = normalize_provider(Some(&endpoint.config.provider))
                .unwrap_or_else(|_| endpoint.config.provider.clone());
            let endpoint_model = endpoint.config.model.clone();

            match policy.execute_with_sleeper(
                endpoint_index,
                &endpoint_provider,
                &endpoint_model,
                |_| {
                    if tool_policy == &ToolCallPolicy::default() {
                        call_provider_step_once(&endpoint.config, system_prompt, messages, tools)
                    } else {
                        call_provider_step_once_with_policy(
                            &endpoint.config,
                            system_prompt,
                            messages,
                            tools,
                            tool_policy,
                        )
                    }
                },
                &mut sleep_fn,
            ) {
                Ok((mut output, stats)) => {
                    total_attempts = total_attempts.saturating_add(stats.attempt_count);
                    total_backoff_ms = total_backoff_ms.saturating_add(stats.total_backoff_ms);
                    all_retry_trace.extend(stats.retry_trace);
                    lifecycle_events.extend(stats.events);

                    if !lifecycle_events.is_empty() {
                        let mut merged_events = Vec::with_capacity(
                            lifecycle_events.len() + output.response.events.len(),
                        );
                        merged_events.extend(lifecycle_events);
                        merged_events.extend(output.response.events);
                        output.response.events = merged_events;
                    }

                    let total_latency_ms = duration_to_ms(started_at.elapsed());
                    let usage = output.usage.with_latency_ms(output.latency_ms);
                    return Ok(ProviderExecutionResult {
                        response: output.response,
                        metadata: ProviderExecutionMetadata {
                            provider: output.provider,
                            model: output.model,
                            base_url: output.base_url,
                            endpoint_index,
                            endpoint_label: endpoint.label.clone(),
                            failover_occurred: endpoint_index > 0,
                            primary_provider,
                            primary_model,
                            attempt_count: total_attempts,
                            endpoint_attempt_count: stats.attempt_count,
                            total_backoff_ms,
                            latency_ms: total_latency_ms,
                            winning_request_latency_ms: output.latency_ms,
                            usage,
                            retry_trace: all_retry_trace,
                        },
                    });
                }
                Err(error) => {
                    total_attempts = total_attempts.saturating_add(error.attempt_count);
                    total_backoff_ms = total_backoff_ms.saturating_add(error.total_backoff_ms);
                    all_retry_trace.extend(error.retry_trace.iter().cloned());

                    if let Some(next_endpoint) = self.endpoints.get(endpoint_index + 1)
                        && self.failover_policy.should_failover(&error.kind)
                    {
                        lifecycle_events.push(ProviderStreamEvent::Fallback {
                            from_model: endpoint_model,
                            to_model: next_endpoint.config.model.clone(),
                            reason: format!("{}: {}", error.kind.as_str(), error.message),
                        });
                        continue;
                    }

                    return Err(error.with_execution_trace(
                        total_attempts,
                        total_backoff_ms,
                        all_retry_trace,
                    ));
                }
            }
        }

        Err(ProviderError::new(
            ProviderErrorKind::TransientUpstream { status: None },
            primary_provider,
            primary_model,
            None,
            None,
            "all endpoints in failover chain failed",
        )
        .with_execution_trace(total_attempts, total_backoff_ms, all_retry_trace))
    }
}

/// Classifies an HTTP error response using current wall-clock time for date-based reset headers.
#[must_use]
pub fn classify_http_error(
    provider: &str,
    model: &str,
    status: u16,
    headers: &BTreeMap<String, String>,
    body: &str,
    content_type: &str,
) -> ProviderError {
    classify_http_error_at(
        provider,
        model,
        status,
        headers,
        body,
        content_type,
        current_unix_ms(),
    )
}

/// Deterministic HTTP error classifier accepting an explicit `now_unix_ms` clock.
#[must_use]
pub fn classify_http_error_at(
    provider: &str,
    model: &str,
    status: u16,
    headers: &BTreeMap<String, String>,
    body: &str,
    content_type: &str,
    now_unix_ms: u64,
) -> ProviderError {
    let parsed_json = serde_json::from_str::<Value>(body).ok();
    let extracted = extract_error_fields(parsed_json.as_ref());
    let summary = extracted
        .message
        .clone()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| summarize_http_error_body(body, content_type));

    let code_lower = extracted
        .code
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let type_lower = extracted
        .error_type
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let reason_lower = extracted
        .reason
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let message_lower = summary.to_ascii_lowercase();

    let kind = if is_authentication_error(
        status,
        &code_lower,
        &type_lower,
        &reason_lower,
        &message_lower,
    ) {
        ProviderErrorKind::AuthenticationFailed
    } else if is_context_window_error(&code_lower, &type_lower, &reason_lower, &message_lower) {
        ProviderErrorKind::ContextWindowExceeded
    } else if is_rate_limited_error(status, &code_lower, &type_lower, &reason_lower) {
        let retry_after_ms =
            parse_retry_after_ms_at(headers, now_unix_ms).or(extracted.retry_delay_ms);
        ProviderErrorKind::RateLimited { retry_after_ms }
    } else if is_transient_upstream_error(status, &code_lower, &type_lower) {
        ProviderErrorKind::TransientUpstream {
            status: Some(status),
        }
    } else if (400..500).contains(&status) {
        ProviderErrorKind::InvalidRequest
    } else if (500..600).contains(&status) {
        ProviderErrorKind::TransientUpstream {
            status: Some(status),
        }
    } else {
        ProviderErrorKind::InvalidRequest
    };

    let code = extracted.code.or(extracted.error_type).or(extracted.reason);
    ProviderError::new(kind, provider, model, Some(status), code, summary)
}

/// Parses retry delay hints from response headers using the system clock.
#[must_use]
pub fn parse_retry_after_ms(headers: &BTreeMap<String, String>) -> Option<u64> {
    parse_retry_after_ms_at(headers, current_unix_ms())
}

/// Deterministic header parser for `retry-after-ms`, `retry-after`, and `x-ratelimit-reset-*`.
#[must_use]
pub fn parse_retry_after_ms_at(
    headers: &BTreeMap<String, String>,
    now_unix_ms: u64,
) -> Option<u64> {
    let lower_headers: BTreeMap<String, &str> = headers
        .iter()
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim()))
        .collect();

    // 1. Explicit millisecond header (OpenAI, Azure OpenAI, gateways).
    if let Some(raw) = lower_headers.get("retry-after-ms")
        && let Some(ms) = parse_non_negative_ms(raw)
    {
        return Some(ms);
    }

    // 2. Standard HTTP Retry-After header (seconds or IMF-fixdate).
    if let Some(raw) = lower_headers.get("retry-after")
        && let Some(ms) = parse_retry_after_value(raw, now_unix_ms)
    {
        return Some(ms);
    }

    // 3. Vendor rate-limit reset headers (duration strings, RFC3339, or epoch timestamps).
    let mut best_reset_ms: Option<u64> = None;
    for key in [
        "x-ratelimit-reset-requests",
        "x-ratelimit-reset-tokens",
        "x-ratelimit-reset",
        "anthropic-ratelimit-requests-reset",
        "anthropic-ratelimit-tokens-reset",
    ] {
        if let Some(raw) = lower_headers.get(key)
            && let Some(ms) = parse_reset_header_value(raw, now_unix_ms)
        {
            best_reset_ms = Some(best_reset_ms.map_or(ms, |current| current.max(ms)));
        }
    }
    best_reset_ms
}

/// Extracts normalized usage from an OpenAI Chat Completions JSON response.
#[must_use]
pub fn extract_openai_chat_usage(value: &Value) -> NormalizedUsage {
    normalized_usage_from_openai_map(value.get("usage").and_then(Value::as_object))
}

/// Extracts normalized usage from OpenAI Chat Completions SSE chunks.
#[must_use]
pub fn extract_openai_chat_sse_usage(chunks: &[Value]) -> NormalizedUsage {
    let mut usage_map: Option<&Map<String, Value>> = None;
    for chunk in chunks {
        if let Some(usage) = chunk.get("usage").and_then(Value::as_object) {
            usage_map = Some(usage);
        }
    }
    normalized_usage_from_openai_map(usage_map)
}

/// Extracts normalized usage from an OpenAI Responses JSON payload.
#[must_use]
pub fn extract_openai_responses_usage(value: &Value) -> NormalizedUsage {
    normalized_usage_from_openai_map(value.get("usage").and_then(Value::as_object))
}

/// Extracts normalized usage from OpenAI Responses SSE events.
#[must_use]
pub fn extract_openai_responses_stream_usage(chunks: &[Value]) -> NormalizedUsage {
    let mut usage_map: Option<&Map<String, Value>> = None;
    for chunk in chunks {
        if let Some(usage) = chunk
            .get("response")
            .and_then(|resp| resp.get("usage"))
            .and_then(Value::as_object)
            .or_else(|| chunk.get("usage").and_then(Value::as_object))
        {
            usage_map = Some(usage);
        }
    }
    normalized_usage_from_openai_map(usage_map)
}

/// Extracts normalized usage from an Anthropic Messages JSON response.
#[must_use]
pub fn extract_anthropic_usage(value: &Value) -> NormalizedUsage {
    normalized_usage_from_anthropic_map(value.get("usage").and_then(Value::as_object))
}

/// Extracts normalized usage from Anthropic Messages SSE events.
#[must_use]
pub fn extract_anthropic_stream_usage(events: &[Value]) -> NormalizedUsage {
    let mut uncached_input = 0_u64;
    let mut cache_read = 0_u64;
    let mut cache_creation = 0_u64;
    let mut output_tokens = 0_u64;
    let mut reasoning_tokens = 0_u64;

    for event in events {
        let usage = match event
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
        {
            "message_start" => event
                .get("message")
                .and_then(|msg| msg.get("usage"))
                .and_then(Value::as_object),
            "message_delta" => event.get("usage").and_then(Value::as_object),
            _ => None,
        };
        let Some(usage) = usage else {
            continue;
        };
        if let Some(v) = map_u64(usage, "input_tokens") {
            uncached_input = v;
        }
        if let Some(v) = map_u64(usage, "cache_read_input_tokens") {
            cache_read = v;
        }
        if let Some(v) = map_u64(usage, "cache_creation_input_tokens") {
            cache_creation = v;
        }
        if let Some(v) = map_u64(usage, "output_tokens") {
            output_tokens = v;
        }
        if let Some(v) =
            map_u64(usage, "thinking_tokens").or_else(|| map_u64(usage, "reasoning_tokens"))
        {
            reasoning_tokens = v;
        }
    }

    build_anthropic_normalized_usage(
        uncached_input,
        cache_read,
        cache_creation,
        output_tokens,
        reasoning_tokens,
    )
}

/// Extracts normalized usage from Gemini `generateContent` / `streamGenerateContent` payloads.
#[must_use]
pub fn extract_gemini_usage(chunks: &[Value]) -> NormalizedUsage {
    let mut latest: Option<&Map<String, Value>> = None;
    for chunk in chunks {
        if let Some(metadata) = chunk.get("usageMetadata").and_then(Value::as_object) {
            latest = Some(metadata);
        }
    }
    let Some(metadata) = latest else {
        return NormalizedUsage::default();
    };
    let input_tokens = map_u64(metadata, "promptTokenCount").unwrap_or(0);
    let cached_input_tokens = map_u64(metadata, "cachedContentTokenCount").unwrap_or(0);
    let visible_output = map_u64(metadata, "candidatesTokenCount").unwrap_or(0);
    let reasoning_tokens = map_u64(metadata, "thoughtsTokenCount").unwrap_or(0);
    let output_tokens = visible_output.saturating_add(reasoning_tokens);
    let uncached_input_tokens = input_tokens.saturating_sub(cached_input_tokens);
    let total_tokens = input_tokens.saturating_add(output_tokens);

    NormalizedUsage {
        input_tokens,
        cached_input_tokens,
        cache_creation_input_tokens: 0,
        uncached_input_tokens,
        output_tokens,
        reasoning_tokens,
        total_tokens,
        cost: 0.0,
        latency_ms: None,
    }
}

/// Dispatches normalized usage extraction across OpenAI, Anthropic, and Gemini.
#[must_use]
pub fn extract_normalized_usage(
    provider: &str,
    wire_api: &str,
    payloads: &[Value],
    is_stream: bool,
) -> NormalizedUsage {
    let normalized_provider =
        normalize_provider(Some(provider)).unwrap_or_else(|_| provider.to_ascii_lowercase());
    match normalized_provider.as_str() {
        "anthropic" => {
            if is_stream {
                extract_anthropic_stream_usage(payloads)
            } else {
                payloads
                    .first()
                    .map_or_else(NormalizedUsage::default, extract_anthropic_usage)
            }
        }
        "gemini" => extract_gemini_usage(payloads),
        _ if wire_api == "responses" => {
            if is_stream {
                extract_openai_responses_stream_usage(payloads)
            } else {
                payloads
                    .first()
                    .map_or_else(NormalizedUsage::default, extract_openai_responses_usage)
            }
        }
        _ => {
            if is_stream {
                extract_openai_chat_sse_usage(payloads)
            } else {
                payloads
                    .first()
                    .map_or_else(NormalizedUsage::default, extract_openai_chat_usage)
            }
        }
    }
}

fn normalized_usage_from_openai_map(usage: Option<&Map<String, Value>>) -> NormalizedUsage {
    let Some(usage) = usage else {
        return NormalizedUsage::default();
    };
    let input_tokens = map_u64(usage, "prompt_tokens")
        .or_else(|| map_u64(usage, "input_tokens"))
        .unwrap_or(0);
    let output_tokens = map_u64(usage, "completion_tokens")
        .or_else(|| map_u64(usage, "output_tokens"))
        .unwrap_or(0);
    let cached_input_tokens = usage
        .get("prompt_tokens_details")
        .and_then(Value::as_object)
        .and_then(|details| map_u64(details, "cached_tokens"))
        .or_else(|| {
            usage
                .get("input_tokens_details")
                .and_then(Value::as_object)
                .and_then(|details| map_u64(details, "cached_tokens"))
        })
        .or_else(|| map_u64(usage, "prompt_cache_hit_tokens"))
        .or_else(|| map_u64(usage, "cached_tokens"))
        .unwrap_or(0);
    let reasoning_tokens = usage
        .get("completion_tokens_details")
        .and_then(Value::as_object)
        .and_then(|details| map_u64(details, "reasoning_tokens"))
        .or_else(|| {
            usage
                .get("output_tokens_details")
                .and_then(Value::as_object)
                .and_then(|details| map_u64(details, "reasoning_tokens"))
        })
        .or_else(|| map_u64(usage, "reasoning_tokens"))
        .unwrap_or(0);
    let uncached_input_tokens = input_tokens.saturating_sub(cached_input_tokens);
    let total_tokens = map_u64(usage, "total_tokens")
        .unwrap_or_else(|| input_tokens.saturating_add(output_tokens));

    NormalizedUsage {
        input_tokens,
        cached_input_tokens,
        cache_creation_input_tokens: 0,
        uncached_input_tokens,
        output_tokens,
        reasoning_tokens,
        total_tokens,
        cost: 0.0,
        latency_ms: None,
    }
}

fn normalized_usage_from_anthropic_map(usage: Option<&Map<String, Value>>) -> NormalizedUsage {
    let Some(usage) = usage else {
        return NormalizedUsage::default();
    };
    let uncached_input = map_u64(usage, "input_tokens").unwrap_or(0);
    let cache_read = map_u64(usage, "cache_read_input_tokens").unwrap_or(0);
    let cache_creation = map_u64(usage, "cache_creation_input_tokens").unwrap_or(0);
    let output_tokens = map_u64(usage, "output_tokens").unwrap_or(0);
    let reasoning_tokens = map_u64(usage, "thinking_tokens")
        .or_else(|| map_u64(usage, "reasoning_tokens"))
        .unwrap_or(0);

    build_anthropic_normalized_usage(
        uncached_input,
        cache_read,
        cache_creation,
        output_tokens,
        reasoning_tokens,
    )
}

const fn build_anthropic_normalized_usage(
    uncached_input_tokens: u64,
    cached_input_tokens: u64,
    cache_creation_input_tokens: u64,
    output_tokens: u64,
    reasoning_tokens: u64,
) -> NormalizedUsage {
    let input_tokens = uncached_input_tokens
        .saturating_add(cached_input_tokens)
        .saturating_add(cache_creation_input_tokens);
    let total_tokens = input_tokens.saturating_add(output_tokens);
    NormalizedUsage {
        input_tokens,
        cached_input_tokens,
        cache_creation_input_tokens,
        uncached_input_tokens,
        output_tokens,
        reasoning_tokens,
        total_tokens,
        cost: 0.0,
        latency_ms: None,
    }
}

#[derive(Default)]
struct ExtractedErrorFields {
    code: Option<String>,
    error_type: Option<String>,
    reason: Option<String>,
    message: Option<String>,
    retry_delay_ms: Option<u64>,
}

fn extract_error_fields(json: Option<&Value>) -> ExtractedErrorFields {
    let Some(value) = json else {
        return ExtractedErrorFields::default();
    };
    let error_obj = value.get("error").and_then(Value::as_object);
    let root_obj = value.as_object();

    let code = error_obj
        .and_then(|obj| obj.get("code"))
        .and_then(value_to_string)
        .or_else(|| {
            root_obj
                .and_then(|obj| obj.get("code"))
                .and_then(value_to_string)
        });
    let error_type = error_obj
        .and_then(|obj| obj.get("type").or_else(|| obj.get("status")))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            root_obj
                .and_then(|obj| obj.get("status"))
                .and_then(Value::as_str)
                .map(str::to_string)
        });
    let message = error_obj
        .and_then(|obj| obj.get("message"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            root_obj
                .and_then(|obj| obj.get("message"))
                .and_then(Value::as_str)
                .map(str::to_string)
        });

    let mut reason = None;
    let mut retry_delay_ms = None;
    if let Some(details) = error_obj
        .and_then(|obj| obj.get("details"))
        .and_then(Value::as_array)
    {
        for detail in details {
            if reason.is_none()
                && let Some(r) = detail.get("reason").and_then(Value::as_str)
            {
                reason = Some(r.to_string());
            }
            if retry_delay_ms.is_none()
                && let Some(raw_delay) = detail.get("retryDelay").and_then(Value::as_str)
            {
                retry_delay_ms = parse_duration_string_ms(raw_delay);
            }
        }
    }

    ExtractedErrorFields {
        code,
        error_type,
        reason,
        message,
        retry_delay_ms,
    }
}

fn value_to_string(value: &Value) -> Option<String> {
    match value {
        Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn is_authentication_error(
    status: u16,
    code_lower: &str,
    type_lower: &str,
    reason_lower: &str,
    message_lower: &str,
) -> bool {
    if matches!(status, 401 | 403) {
        return true;
    }
    if matches!(
        type_lower,
        "authentication_error" | "permission_error" | "unauthenticated" | "permission_denied"
    ) {
        return true;
    }
    if matches!(
        code_lower,
        "invalid_api_key"
            | "authentication_error"
            | "permission_denied"
            | "api_key_invalid"
            | "unauthorized"
    ) {
        return true;
    }
    if reason_lower == "api_key_invalid"
        || message_lower.contains("api key not valid")
        || message_lower.contains("invalid api key")
        || message_lower.contains("incorrect api key")
    {
        return true;
    }
    false
}

fn is_context_window_error(
    code_lower: &str,
    type_lower: &str,
    reason_lower: &str,
    message_lower: &str,
) -> bool {
    if matches!(
        code_lower,
        "context_length_exceeded"
            | "context_window_exceeded"
            | "prompt_too_long"
            | "max_tokens_exceeded"
            | "token_limit_exceeded"
            | "input_too_long"
            | "string_above_max_length"
    ) || matches!(
        type_lower,
        "context_length_exceeded" | "context_window_exceeded"
    ) || matches!(reason_lower, "context_length_exceeded" | "prompt_too_long")
    {
        return true;
    }

    if message_lower.contains("context_length_exceeded")
        || message_lower.contains("maximum context length")
        || message_lower.contains("prompt is too long")
        || message_lower.contains("input is too long")
        || message_lower.contains("too many tokens")
        || message_lower.contains("exceeds the maximum number of tokens")
        || message_lower.contains("exceeds the context")
        || message_lower.contains("reduce the length of the messages")
        || (message_lower.contains("context window")
            && (message_lower.contains("exceed")
                || message_lower.contains("limit")
                || message_lower.contains("too long")))
        || (message_lower.contains("input token count") && message_lower.contains("exceed"))
        || (message_lower.contains("token limit")
            && (message_lower.contains("exceed") || message_lower.contains("reach")))
        || (message_lower.contains("request too large") && message_lower.contains("token"))
    {
        return true;
    }

    false
}

fn is_rate_limited_error(
    status: u16,
    code_lower: &str,
    type_lower: &str,
    reason_lower: &str,
) -> bool {
    status == 429
        || matches!(
            type_lower,
            "rate_limit_error" | "resource_exhausted" | "rate_limit_exceeded"
        )
        || matches!(
            code_lower,
            "rate_limit_exceeded" | "rate_limited" | "resource_exhausted" | "too_many_requests"
        )
        || matches!(reason_lower, "rate_limit_exceeded" | "resource_exhausted")
}

fn is_transient_upstream_error(status: u16, code_lower: &str, type_lower: &str) -> bool {
    matches!(status, 408 | 500 | 502 | 503 | 504 | 520..=529)
        || matches!(
            type_lower,
            "overloaded_error"
                | "server_error"
                | "api_error"
                | "unavailable"
                | "internal"
                | "deadline_exceeded"
        )
        || matches!(
            code_lower,
            "server_error"
                | "service_unavailable"
                | "overloaded"
                | "model_overloaded"
                | "bad_gateway"
                | "gateway_timeout"
        )
}

fn map_u64(map: &Map<String, Value>, key: &str) -> Option<u64> {
    map.get(key).and_then(|value| {
        value
            .as_u64()
            .or_else(|| value.as_i64().and_then(|n| u64::try_from(n).ok()))
    })
}

fn parse_non_negative_ms(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(int_ms) = trimmed.parse::<u64>() {
        return Some(int_ms);
    }
    let float_ms = trimmed.parse::<f64>().ok()?;
    if !float_ms.is_finite() || float_ms < 0.0 {
        return None;
    }
    float_to_u64_ceil(float_ms)
}

fn parse_retry_after_value(raw: &str, now_unix_ms: u64) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(secs) = trimmed.parse::<u64>() {
        return Some(secs.saturating_mul(1_000));
    }
    if let Ok(secs_f) = trimmed.parse::<f64>()
        && secs_f.is_finite()
        && secs_f >= 0.0
    {
        return float_to_u64_ceil(secs_f * 1_000.0);
    }
    if let Some(target_ms) = parse_imf_fixdate_unix_ms(trimmed) {
        return Some(target_ms.saturating_sub(now_unix_ms));
    }
    if let Some(target_ms) = parse_rfc3339_unix_ms(trimmed) {
        return Some(target_ms.saturating_sub(now_unix_ms));
    }
    parse_duration_string_ms(trimmed)
}

fn parse_reset_header_value(raw: &str, now_unix_ms: u64) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(duration_ms) = parse_duration_string_ms(trimmed) {
        return Some(duration_ms);
    }
    if let Some(target_ms) = parse_rfc3339_unix_ms(trimmed) {
        return Some(target_ms.saturating_sub(now_unix_ms));
    }
    if let Some(target_ms) = parse_imf_fixdate_unix_ms(trimmed) {
        return Some(target_ms.saturating_sub(now_unix_ms));
    }
    if let Ok(num) = trimmed.parse::<u64>() {
        return Some(if num >= 1_000_000_000_000 {
            num.saturating_sub(now_unix_ms)
        } else if num >= 1_000_000_000 {
            num.saturating_mul(1_000).saturating_sub(now_unix_ms)
        } else {
            num.saturating_mul(1_000)
        });
    }
    if let Ok(num_f) = trimmed.parse::<f64>()
        && num_f.is_finite()
        && num_f >= 0.0
    {
        return float_to_u64_ceil(num_f * 1_000.0);
    }
    None
}

/// Parses Go/OpenAI/Protobuf style duration strings such as `"250ms"`, `"1.5s"`, `"1m30s"`, `"2h3m4s"`.
fn parse_duration_string_ms(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut total_ms = 0_u64;
    let mut matched_any = false;

    while i < bytes.len() {
        let num_start = i;
        let mut saw_dot = false;
        while i < bytes.len() && (bytes[i].is_ascii_digit() || (bytes[i] == b'.' && !saw_dot)) {
            if bytes[i] == b'.' {
                saw_dot = true;
            }
            i += 1;
        }
        if i == num_start {
            return None;
        }
        let num_str = &s[num_start..i];
        let val = num_str.parse::<f64>().ok()?;
        if !val.is_finite() || val < 0.0 {
            return None;
        }

        let unit_start = i;
        while i < bytes.len() && !bytes[i].is_ascii_digit() && bytes[i] != b'.' {
            i += 1;
        }
        let unit = &s[unit_start..i];
        let multiplier_ms = match unit {
            "ns" => 1e-6,
            "us" | "µs" | "μs" => 1e-3,
            "ms" => 1.0,
            "s" => 1_000.0,
            "m" => 60_000.0,
            "h" => 3_600_000.0,
            _ => return None,
        };
        let segment_ms = float_to_u64_ceil(val * multiplier_ms)?;
        total_ms = total_ms.saturating_add(segment_ms);
        matched_any = true;
    }

    matched_any.then_some(total_ms)
}

/// Parses an RFC 7231 IMF-fixdate such as `"Wed, 21 Oct 2015 07:28:00 GMT"`.
fn parse_imf_fixdate_unix_ms(raw: &str) -> Option<u64> {
    let parts: Vec<&str> = raw.split_whitespace().collect();
    if parts.len() != 6 || !parts[5].eq_ignore_ascii_case("GMT") {
        return None;
    }
    let day = parts[1].parse::<u32>().ok()?;
    let month = match parts[2].to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    };
    let year = parts[3].parse::<i64>().ok()?;
    let (hour, minute, second) = parse_hms(parts[4])?;
    civil_datetime_to_unix_ms(year, month, day, hour, minute, second, 0)
}

/// Parses an RFC 3339 UTC timestamp such as `"2026-12-24T00:00:05Z"` or `"2026-12-24T00:00:05.250Z"`.
fn parse_rfc3339_unix_ms(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    let without_z = trimmed
        .strip_suffix('Z')
        .or_else(|| trimmed.strip_suffix('z'))?;
    let (date_part, time_part) = without_z
        .split_once('T')
        .or_else(|| without_z.split_once('t'))?;
    let mut date_iter = date_part.split('-');
    let year = date_iter.next()?.parse::<i64>().ok()?;
    let month = date_iter.next()?.parse::<u32>().ok()?;
    let day = date_iter.next()?.parse::<u32>().ok()?;
    if date_iter.next().is_some() {
        return None;
    }
    let (hms_part, frac_ms) = match time_part.split_once('.') {
        Some((hms, frac)) => {
            let mut digits = frac.chars().take(3).collect::<String>();
            while digits.len() < 3 {
                digits.push('0');
            }
            let ms = digits.parse::<u64>().ok()?;
            (hms, ms)
        }
        None => (time_part, 0),
    };
    let (hour, minute, second) = parse_hms(hms_part)?;
    civil_datetime_to_unix_ms(year, month, day, hour, minute, second, frac_ms)
}

fn parse_hms(raw: &str) -> Option<(u32, u32, u32)> {
    let mut iter = raw.split(':');
    let hour = iter.next()?.parse::<u32>().ok()?;
    let minute = iter.next()?.parse::<u32>().ok()?;
    let second = iter.next()?.parse::<u32>().ok()?;
    if iter.next().is_some() || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    Some((hour, minute, second))
}

fn civil_datetime_to_unix_ms(
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
    millis: u64,
) -> Option<u64> {
    let days = days_from_civil(year, month, day)?;
    let secs = days
        .checked_mul(86_400)?
        .checked_add(i64::from(hour) * 3_600 + i64::from(minute) * 60 + i64::from(second))?;
    let secs_u64 = u64::try_from(secs).ok()?;
    Some(secs_u64.saturating_mul(1_000).saturating_add(millis))
}

fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = i64::from(month);
    let d = i64::from(day);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn float_to_u64_ceil(value: f64) -> Option<u64> {
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    let ceiled = value.ceil();
    if ceiled >= u64::MAX as f64 {
        Some(u64::MAX)
    } else {
        Some(ceiled as u64)
    }
}

fn apply_bounded_jitter(capped_ms: u64) -> u64 {
    if capped_ms <= 1 {
        return capped_ms;
    }
    let half = capped_ms / 2;
    let span = capped_ms - half;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.subsec_nanos() as u64);
    let seq = JITTER_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mixed = splitmix64(nanos ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    half.saturating_add(mixed % (span + 1))
}

const fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, duration_to_ms)
}

pub(crate) fn duration_to_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}
