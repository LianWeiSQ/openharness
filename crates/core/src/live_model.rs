use crate::runtime::{GenerationConfig, ModelDriver};
use openharness_protocol::{ChatMessage, ToolCallPolicy, ToolSchema, Usage};
use openharness_provider::{
    FailoverChain, NormalizedUsage, ProviderExecutionMetadata, ProviderRequestConfig,
    ProviderStepResponse, RetryPolicy,
};
use serde::{Deserialize, Serialize};

/// Short names inherit the primary endpoint. Full endpoint overrides may use a
/// different provider. Never persist per-request credentials in session metadata.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub enum FallbackModel {
    Name(String),
    Endpoint {
        model: String,
        provider: Option<String>,
        base_url: Option<String>,
        wire_api: Option<String>,
        #[serde(skip_serializing)]
        api_key: Option<String>,
    },
}

impl FallbackModel {
    pub fn resolve(&self, primary: &ProviderRequestConfig) -> ProviderRequestConfig {
        let mut config = primary.clone();
        match self {
            Self::Name(model) => config.model.clone_from(model),
            Self::Endpoint {
                model,
                provider,
                base_url,
                wire_api,
                api_key,
            } => {
                config.model.clone_from(model);
                apply_endpoint(
                    &mut config,
                    provider.as_deref(),
                    base_url.as_deref(),
                    wire_api.as_deref(),
                    api_key.as_deref(),
                );
            }
        }
        config
    }
}

/// Request-selected custom URLs must not inherit server or primary credentials.
pub fn apply_endpoint(
    config: &mut ProviderRequestConfig,
    provider: Option<&str>,
    base_url: Option<&str>,
    wire_api: Option<&str>,
    api_key: Option<&str>,
) {
    if let Some(provider) = provider
        && config.provider != provider
    {
        config.provider = provider.to_owned();
        config.base_url = None;
        config.api_key = None;
    }
    if let Some(url) = base_url
        && url.trim_end_matches('/') != config.resolved_base_url().trim_end_matches('/')
    {
        config.base_url = Some(url.to_owned());
        config.api_key = Some(String::new());
    }
    if let Some(key) = api_key {
        config.api_key = Some(key.to_owned());
    }
    if let Some(wire) = wire_api {
        config.wire_api = wire.to_owned();
    }
}

pub struct HttpModelDriver {
    pub config: ProviderRequestConfig,
    generation: GenerationConfig,
    fallbacks: Vec<FallbackModel>,
    last: Option<ProviderExecutionMetadata>,
}

impl HttpModelDriver {
    #[must_use]
    pub fn new(config: ProviderRequestConfig) -> Self {
        Self {
            config,
            generation: GenerationConfig::default(),
            fallbacks: Vec::new(),
            last: None,
        }
    }

    #[must_use]
    pub fn with_fallbacks(mut self, fallbacks: Vec<FallbackModel>) -> Self {
        self.fallbacks = fallbacks;
        self
    }
}

impl ModelDriver for HttpModelDriver {
    fn step(
        &mut self,
        system_prompt: Option<&str>,
        messages: &[ChatMessage],
        tools: &[ToolSchema],
    ) -> Result<ProviderStepResponse, String> {
        self.step_with_policy(system_prompt, messages, tools, &ToolCallPolicy::default())
    }

    fn configure_generation(&mut self, generation: &GenerationConfig) {
        self.generation.clone_from(generation);
    }

    fn step_with_policy(
        &mut self,
        system_prompt: Option<&str>,
        messages: &[ChatMessage],
        tools: &[ToolSchema],
        policy: &ToolCallPolicy,
    ) -> Result<ProviderStepResponse, String> {
        self.last = None;
        let mut config = self.config.clone();
        config.thinking = self.generation.thinking.clone().or(config.thinking);
        config.reasoning_effort = self
            .generation
            .reasoning_effort
            .clone()
            .or(config.reasoning_effort);
        config.temperature = self.generation.temperature.or(config.temperature);
        config.max_output_tokens = self
            .generation
            .max_output_tokens
            .or(config.max_output_tokens);
        let mut chain =
            FailoverChain::new(config.clone()).with_retry_policy(RetryPolicy::default());
        for fallback in &self.fallbacks {
            chain = chain.with_fallback(fallback.resolve(&config));
        }
        let result = chain
            .execute_with_policy(system_prompt, messages, tools, policy)
            .map_err(|err| err.to_string())?;
        self.last = Some(result.metadata);
        Ok(result.response)
    }

    fn execution_metadata(&self) -> Option<&ProviderExecutionMetadata> {
        self.last.as_ref()
    }
}

pub(crate) fn accumulate_usage(
    total: &mut NormalizedUsage,
    metadata: Option<&ProviderExecutionMetadata>,
    usage: &Usage,
) {
    let step = metadata.map(|m| &m.usage);
    let input = step.map_or(usage.input_tokens, |u| u.input_tokens);
    let output = step.map_or(usage.output_tokens, |u| u.output_tokens);
    total.input_tokens = total.input_tokens.saturating_add(input);
    total.output_tokens = total.output_tokens.saturating_add(output);
    total.uncached_input_tokens = total
        .uncached_input_tokens
        .saturating_add(step.map_or(input, |u| u.uncached_input_tokens));
    total.total_tokens = total.input_tokens.saturating_add(total.output_tokens);
    total.cost += step.map_or(usage.cost, |u| u.cost);
    if let Some(u) = step {
        total.cached_input_tokens = total
            .cached_input_tokens
            .saturating_add(u.cached_input_tokens);
        total.cache_creation_input_tokens = total
            .cache_creation_input_tokens
            .saturating_add(u.cache_creation_input_tokens);
        total.reasoning_tokens = total.reasoning_tokens.saturating_add(u.reasoning_tokens);
        if let Some(ms) = metadata.map(|m| m.latency_ms) {
            total.latency_ms = Some(total.latency_ms.unwrap_or_default().saturating_add(ms));
        }
    }
}
