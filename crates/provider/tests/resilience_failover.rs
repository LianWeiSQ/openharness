use std::{
    collections::{BTreeMap, VecDeque},
    io::{Read, Write},
    net::TcpListener,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use openharness_protocol::{ChatMessage, Role};
use openharness_provider::{
    FailoverChain, FailoverEndpoint, FailoverPolicy, FailoverProvider, JitterMode,
    ProviderErrorKind, ProviderRequestConfig, ProviderStreamEvent, RetryPolicy,
    call_provider_step_typed, call_provider_step_with_retry, classify_http_error_at,
    extract_anthropic_stream_usage, extract_anthropic_usage, extract_gemini_usage,
    extract_openai_chat_sse_usage, extract_openai_chat_usage, extract_openai_responses_usage,
    parse_retry_after_ms_at,
};
use serde_json::json;

#[derive(Clone, Debug)]
enum MockAction {
    Http {
        status: u16,
        reason: &'static str,
        headers: Vec<(String, String)>,
        body: String,
    },
    DropBeforeFirstByte,
    TruncatedBodyAfter200,
    DelayThenHttp {
        delay: Duration,
        status: u16,
        body: String,
    },
}

impl MockAction {
    fn json(status: u16, reason: &'static str, body: serde_json::Value) -> Self {
        Self::Http {
            status,
            reason,
            headers: vec![("Content-Type".to_string(), "application/json".to_string())],
            body: body.to_string(),
        }
    }

    fn json_with_headers(
        status: u16,
        reason: &'static str,
        headers: Vec<(&str, &str)>,
        body: serde_json::Value,
    ) -> Self {
        let mut all_headers = vec![("Content-Type".to_string(), "application/json".to_string())];
        for (k, v) in headers {
            all_headers.push((k.to_string(), v.to_string()));
        }
        Self::Http {
            status,
            reason,
            headers: all_headers,
            body: body.to_string(),
        }
    }

    fn sse(body: impl Into<String>) -> Self {
        Self::Http {
            status: 200,
            reason: "OK",
            headers: vec![("Content-Type".to_string(), "text/event-stream".to_string())],
            body: body.into(),
        }
    }
}

struct MockHttpServer {
    base_url: String,
    hits: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    addr: std::net::SocketAddr,
    handle: Option<JoinHandle<()>>,
}

impl MockHttpServer {
    fn start(actions: Vec<MockAction>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral tcp port");
        let addr = listener.local_addr().expect("read local addr");
        let base_url = format!("http://{addr}/v1");
        let queue = Arc::new(Mutex::new(VecDeque::from(actions)));
        let hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));

        let queue_bg = Arc::clone(&queue);
        let hits_bg = Arc::clone(&hits);
        let stop_bg = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            for incoming in listener.incoming() {
                if stop_bg.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut stream) = incoming else {
                    break;
                };
                if stop_bg.load(Ordering::SeqCst) {
                    break;
                }
                let action = {
                    let mut guard = queue_bg.lock().expect("lock action queue");
                    guard.pop_front().unwrap_or_else(|| {
                        MockAction::json(
                            500,
                            "Internal Server Error",
                            json!({"error": {"message": "mock server queue exhausted"}}),
                        )
                    })
                };
                let hits_conn = Arc::clone(&hits_bg);
                thread::spawn(move || {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

                    // Drain HTTP request headers + body so client does not receive a premature TCP RST.
                    read_http_request(&mut stream);
                    hits_conn.fetch_add(1, Ordering::SeqCst);

                    match action {
                        MockAction::Http {
                            status,
                            reason,
                            headers,
                            body,
                        } => {
                            write_http_response(&mut stream, status, reason, &headers, &body);
                        }
                        MockAction::DropBeforeFirstByte => {
                            // Drop immediately without sending any bytes (pre-first-byte reset).
                            drop(stream);
                        }
                        MockAction::TruncatedBodyAfter200 => {
                            let partial = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 500\r\nConnection: close\r\n\r\n{\"choices\":";
                            let _ = stream.write_all(partial.as_bytes());
                            let _ = stream.flush();
                            drop(stream);
                        }
                        MockAction::DelayThenHttp {
                            delay,
                            status,
                            body,
                        } => {
                            thread::sleep(delay);
                            let headers =
                                vec![("Content-Type".to_string(), "application/json".to_string())];
                            write_http_response(&mut stream, status, "OK", &headers, &body);
                        }
                    }
                });
            }
        });

        Self {
            base_url,
            hits,
            stop,
            addr,
            handle: Some(handle),
        }
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

impl Drop for MockHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = std::net::TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn read_http_request(stream: &mut std::net::TcpStream) {
    let mut buf = Vec::new();
    let mut tmp = [0_u8; 4096];
    let mut header_end = None;
    let mut content_length = 0_usize;

    loop {
        match stream.read(&mut tmp) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if header_end.is_none()
                    && let Some(pos) = find_header_end(&buf)
                {
                    header_end = Some(pos);
                    let headers_str = String::from_utf8_lossy(&buf[..pos]);
                    for line in headers_str.lines() {
                        if let Some((name, val)) = line.split_once(':')
                            && name.trim().eq_ignore_ascii_case("content-length")
                        {
                            content_length = val.trim().parse::<usize>().unwrap_or(0);
                        }
                    }
                }
                if let Some(end) = header_end
                    && buf.len() >= end + content_length
                {
                    break;
                }
            }
        }
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|pos| pos + 4)
}

fn write_http_response(
    stream: &mut std::net::TcpStream,
    status: u16,
    reason: &str,
    headers: &[(String, String)],
    body: &str,
) {
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
    let _ = stream.flush();
}

fn user_messages() -> Vec<ChatMessage> {
    vec![ChatMessage {
        role: Role::User,
        content: "Say hello".to_string(),
        name: None,
        tool_call_id: None,
        metadata: BTreeMap::new(),
    }]
}

fn openai_config(base_url: &str, model: &str) -> ProviderRequestConfig {
    ProviderRequestConfig {
        provider: "openai".to_string(),
        model: model.to_string(),
        base_url: Some(base_url.to_string()),
        api_key: Some("test-key".to_string()),
        wire_api: "chat_completions".to_string(),
        timeout_ms: 5_000,
        max_output_tokens: None,
        temperature: None,
        thinking: None,
        reasoning_effort: None,
        stream: false,
    }
}

fn anthropic_config(base_url: &str, model: &str) -> ProviderRequestConfig {
    ProviderRequestConfig {
        provider: "anthropic".to_string(),
        model: model.to_string(),
        base_url: Some(base_url.to_string()),
        api_key: Some("test-anthropic-key".to_string()),
        wire_api: "messages".to_string(),
        timeout_ms: 5_000,
        max_output_tokens: Some(256),
        temperature: None,
        thinking: None,
        reasoning_effort: None,
        stream: false,
    }
}

fn gemini_config(base_url: &str, model: &str) -> ProviderRequestConfig {
    ProviderRequestConfig {
        provider: "gemini".to_string(),
        model: model.to_string(),
        base_url: Some(base_url.to_string()),
        api_key: Some("test-gemini-key".to_string()),
        wire_api: "generate_content".to_string(),
        timeout_ms: 5_000,
        max_output_tokens: None,
        temperature: None,
        thinking: None,
        reasoning_effort: None,
        stream: false,
    }
}

fn openai_ok_body(text: &str) -> serde_json::Value {
    json!({
        "id": "chatcmpl-1",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": text},
            "finish_reason": "stop"
        }],
        "usage": {
            "prompt_tokens": 1000,
            "completion_tokens": 250,
            "total_tokens": 1250,
            "prompt_tokens_details": {"cached_tokens": 600},
            "completion_tokens_details": {"reasoning_tokens": 50}
        }
    })
}

#[test]
fn retry_after_429_respects_server_backoff_and_succeeds_on_second_attempt() {
    let server = MockHttpServer::start(vec![
        MockAction::json_with_headers(
            429,
            "Too Many Requests",
            vec![("Retry-After-Ms", "45")],
            json!({
                "error": {
                    "type": "rate_limit_error",
                    "code": "rate_limit_exceeded",
                    "message": "Rate limit reached for requests"
                }
            }),
        ),
        MockAction::json(200, "OK", openai_ok_body("Recovered after 429")),
    ]);

    let cfg = openai_config(&server.base_url, "gpt-4o-mini");
    let policy = RetryPolicy::deterministic(3, 10, 500);
    let started = Instant::now();
    let result = call_provider_step_with_retry(&cfg, &policy, None, &user_messages(), &[])
        .expect("second attempt should succeed");
    let elapsed = started.elapsed();

    assert_eq!(server.hits(), 2);
    assert_eq!(result.response.text, "Recovered after 429");
    assert!(!result.metadata.failover_occurred);
    assert_eq!(result.metadata.attempt_count, 2);
    assert_eq!(result.metadata.total_backoff_ms, 45);
    assert!(
        elapsed >= Duration::from_millis(40),
        "expected real sleep >= 40ms, got {elapsed:?}"
    );
    assert_eq!(result.metadata.retry_trace.len(), 1);
    assert_eq!(
        result.metadata.retry_trace[0].error_kind,
        ProviderErrorKind::RateLimited {
            retry_after_ms: Some(45)
        }
    );
    assert!(result.metadata.retry_trace[0].respected_retry_after);
    assert!(result.response.events.iter().any(|event| matches!(
        event,
        ProviderStreamEvent::Retry {
            attempt: 1,
            max_attempts: 3,
            delay_ms: 45,
            ..
        }
    )));
}

#[test]
fn retry_after_seconds_header_is_respected_and_capped_by_max_delay_ms() {
    let server = MockHttpServer::start(vec![
        MockAction::json_with_headers(
            429,
            "Too Many Requests",
            vec![("Retry-After", "86400")],
            json!({"error": {"code": "rate_limit_exceeded", "message": "slow down"}}),
        ),
        MockAction::json(200, "OK", openai_ok_body("Recovered with capped delay")),
    ]);

    let cfg = openai_config(&server.base_url, "gpt-4o-mini");
    let policy = RetryPolicy::deterministic(2, 5, 35);
    let started = Instant::now();
    let result = call_provider_step_with_retry(&cfg, &policy, None, &user_messages(), &[])
        .expect("should recover without stalling for 24h");
    let elapsed = started.elapsed();

    assert_eq!(server.hits(), 2);
    assert_eq!(result.response.text, "Recovered with capped delay");
    assert_eq!(result.metadata.total_backoff_ms, 35);
    assert_eq!(
        result.metadata.retry_trace[0].error_kind,
        ProviderErrorKind::RateLimited {
            retry_after_ms: Some(86_400_000)
        }
    );
    assert_eq!(result.metadata.retry_trace[0].delay_ms, 35);
    assert!(
        elapsed < Duration::from_secs(2),
        "Retry-After cap must prevent thread stall, took {elapsed:?}"
    );
}

#[test]
fn retry_after_exact_seconds_header_uses_exact_delay_with_injectable_sleeper() {
    let server = MockHttpServer::start(vec![
        MockAction::json_with_headers(
            429,
            "Too Many Requests",
            vec![("Retry-After", "2")],
            json!({"error": {"code": "rate_limit_exceeded", "message": "try again in 2s"}}),
        ),
        MockAction::json(200, "OK", openai_ok_body("Recovered after 2s hint")),
    ]);

    let cfg = openai_config(&server.base_url, "gpt-4o-mini");
    let chain =
        FailoverChain::new(cfg).with_retry_policy(RetryPolicy::deterministic(3, 100, 10_000));
    let mut slept = Vec::new();
    let result = chain
        .execute_with_sleeper(None, &user_messages(), &[], |duration| {
            slept.push(duration);
        })
        .expect("second attempt succeeds");

    assert_eq!(slept, vec![Duration::from_secs(2)]);
    assert_eq!(result.metadata.attempt_count, 2);
    assert_eq!(result.metadata.total_backoff_ms, 2_000);
    assert_eq!(result.response.text, "Recovered after 2s hint");
}

#[test]
fn repeated_503_on_primary_fails_over_transparently_to_fallback() {
    let primary = MockHttpServer::start(vec![
        MockAction::json(
            503,
            "Service Unavailable",
            json!({"error": {"message": "primary overloaded 1"}}),
        ),
        MockAction::json(
            503,
            "Service Unavailable",
            json!({"error": {"message": "primary overloaded 2"}}),
        ),
    ]);
    let fallback = MockHttpServer::start(vec![MockAction::json(
        200,
        "OK",
        openai_ok_body("Served by fallback"),
    )]);

    let chain: FailoverProvider =
        FailoverChain::new(openai_config(&primary.base_url, "primary-model"))
            .with_endpoint(
                FailoverEndpoint::new(openai_config(&fallback.base_url, "fallback-model"))
                    .with_label("secondary-gateway"),
            )
            .with_retry_policy(RetryPolicy::deterministic(2, 10, 100));

    let result = chain
        .execute(None, &user_messages(), &[])
        .expect("fallback should succeed");

    assert_eq!(primary.hits(), 2);
    assert_eq!(fallback.hits(), 1);
    assert_eq!(result.response.text, "Served by fallback");
    assert!(result.metadata.failover_occurred);
    assert_eq!(result.metadata.endpoint_index, 1);
    assert_eq!(
        result.metadata.endpoint_label.as_deref(),
        Some("secondary-gateway")
    );
    assert_eq!(result.metadata.primary_model, "primary-model");
    assert_eq!(result.metadata.provider, "openai");
    assert_eq!(result.metadata.model, "fallback-model");
    assert_eq!(result.metadata.attempt_count, 3);
    assert_eq!(result.metadata.endpoint_attempt_count, 1);
    assert_eq!(result.metadata.total_backoff_ms, 10);
    assert_eq!(result.metadata.retry_trace.len(), 2);
    assert!(result.response.events.iter().any(|event| matches!(
        event,
        ProviderStreamEvent::Fallback {
            from_model,
            to_model,
            ..
        } if from_model == "primary-model" && to_model == "fallback-model"
    )));
}

#[test]
fn three_tier_cross_vendor_failover_primary_to_fallback1_to_fallback2() {
    let primary_openai = MockHttpServer::start(vec![MockAction::json_with_headers(
        429,
        "Too Many Requests",
        vec![("x-ratelimit-reset-requests", "10ms")],
        json!({"error": {"code": "rate_limit_exceeded", "message": "openai busy"}}),
    )]);
    let fallback1_anthropic = MockHttpServer::start(vec![MockAction::json(
        529,
        "Overloaded",
        json!({"type": "error", "error": {"type": "overloaded_error", "message": "anthropic overloaded"}}),
    )]);
    let fallback2_gemini = MockHttpServer::start(vec![MockAction::json(
        200,
        "OK",
        json!({
            "candidates": [{
                "content": {
                    "role": "model",
                    "parts": [{"text": "Served by Gemini fallback 2"}]
                },
                "finishReason": "STOP"
            }],
            "usageMetadata": {
                "promptTokenCount": 1000,
                "cachedContentTokenCount": 600,
                "candidatesTokenCount": 200,
                "thoughtsTokenCount": 50
            }
        }),
    )]);

    let chain = FailoverChain::from_configs(vec![
        openai_config(&primary_openai.base_url, "gpt-4o-mini"),
        anthropic_config(&fallback1_anthropic.base_url, "claude-sonnet-4-5"),
        gemini_config(&fallback2_gemini.base_url, "gemini-2.5-pro"),
    ])
    .expect("valid chain")
    .with_retry_policy(RetryPolicy::deterministic(1, 5, 50));

    let result = chain
        .execute(None, &user_messages(), &[])
        .expect("tier 2 gemini fallback should succeed");

    assert_eq!(primary_openai.hits(), 1);
    assert_eq!(fallback1_anthropic.hits(), 1);
    assert_eq!(fallback2_gemini.hits(), 1);
    assert!(result.metadata.failover_occurred);
    assert_eq!(result.metadata.endpoint_index, 2);
    assert_eq!(result.metadata.primary_provider, "openai");
    assert_eq!(result.metadata.provider, "gemini");
    assert_eq!(result.metadata.model, "gemini-2.5-pro");
    assert_eq!(result.response.text, "Served by Gemini fallback 2");
    assert_eq!(result.metadata.usage.input_tokens, 1000);
    assert_eq!(result.metadata.usage.cached_input_tokens, 600);
    assert_eq!(result.metadata.usage.output_tokens, 250);
    assert_eq!(result.metadata.usage.reasoning_tokens, 50);
    assert_eq!(result.metadata.usage.total_tokens, 1250);
}

#[test]
fn auth_401_and_403_fail_fast_with_zero_retries_and_no_failover() {
    for (status, reason) in [(401_u16, "Unauthorized"), (403_u16, "Forbidden")] {
        let primary = MockHttpServer::start(vec![MockAction::json(
            status,
            reason,
            json!({
                "error": {
                    "type": "authentication_error",
                    "code": "invalid_api_key",
                    "message": "Incorrect API key provided"
                }
            }),
        )]);
        let fallback = MockHttpServer::start(vec![MockAction::json(
            200,
            "OK",
            openai_ok_body("Should never be called"),
        )]);

        let chain = FailoverChain::new(openai_config(&primary.base_url, "gpt-4o"))
            .with_fallback(openai_config(&fallback.base_url, "gpt-4o-mini"))
            .with_retry_policy(RetryPolicy::deterministic(4, 10, 100));

        let err = chain
            .execute(None, &user_messages(), &[])
            .expect_err("auth error must fail immediately");

        assert_eq!(err.kind, ProviderErrorKind::AuthenticationFailed);
        assert_eq!(err.status, Some(status));
        assert_eq!(err.attempt_count, 1);
        assert_eq!(err.total_backoff_ms, 0);
        assert_eq!(primary.hits(), 1, "must not retry HTTP {status}");
        assert_eq!(fallback.hits(), 0, "must not failover on HTTP {status}");
    }
}

#[test]
fn context_window_exceeded_fails_fast_with_zero_retries_across_all_three_vendors() {
    // OpenAI
    let openai_server = MockHttpServer::start(vec![MockAction::json(
        400,
        "Bad Request",
        json!({
            "error": {
                "message": "This model's maximum context length is 128000 tokens. However, your messages resulted in 135000 tokens.",
                "type": "invalid_request_error",
                "code": "context_length_exceeded"
            }
        }),
    )]);
    // Anthropic
    let anthropic_server = MockHttpServer::start(vec![MockAction::json(
        400,
        "Bad Request",
        json!({
            "type": "error",
            "error": {
                "type": "invalid_request_error",
                "message": "prompt is too long: 210432 tokens > 200000 maximum"
            }
        }),
    )]);
    // Gemini
    let gemini_server = MockHttpServer::start(vec![MockAction::json(
        400,
        "Bad Request",
        json!({
            "error": {
                "code": 400,
                "message": "The input token count (1500000) exceeds the maximum number of tokens allowed (1048576).",
                "status": "INVALID_ARGUMENT"
            }
        }),
    )]);
    let fallback = MockHttpServer::start(vec![MockAction::json(
        200,
        "OK",
        openai_ok_body("Should not run"),
    )]);

    let cases = [
        (
            openai_config(&openai_server.base_url, "gpt-4o"),
            &openai_server,
        ),
        (
            anthropic_config(&anthropic_server.base_url, "claude-sonnet-4-5"),
            &anthropic_server,
        ),
        (
            gemini_config(&gemini_server.base_url, "gemini-2.5-pro"),
            &gemini_server,
        ),
    ];

    for (cfg, server) in cases {
        let chain = FailoverChain::new(cfg)
            .with_fallback(openai_config(&fallback.base_url, "fallback"))
            .with_retry_policy(RetryPolicy::deterministic(3, 10, 100));

        let err = chain
            .execute(None, &user_messages(), &[])
            .expect_err("context window overflow must fail fast");

        assert_eq!(err.kind, ProviderErrorKind::ContextWindowExceeded);
        assert!(err.kind.should_compact_context());
        assert!(!err.is_retryable());
        assert_eq!(err.attempt_count, 1);
        assert_eq!(err.total_backoff_ms, 0);
        assert_eq!(server.hits(), 1);
    }
    assert_eq!(fallback.hits(), 0);
}

#[test]
fn invalid_request_does_not_retry_or_mask_contract_error_via_failover_by_default() {
    let primary = MockHttpServer::start(vec![MockAction::json(
        400,
        "Bad Request",
        json!({
            "error": {
                "type": "invalid_request_error",
                "code": "invalid_value",
                "message": "Invalid temperature: must be between 0 and 2"
            }
        }),
    )]);
    let fallback = MockHttpServer::start(vec![MockAction::json(
        200,
        "OK",
        openai_ok_body("Should not mask invalid request"),
    )]);

    let chain = FailoverChain::new(openai_config(&primary.base_url, "gpt-4o"))
        .with_fallback(openai_config(&fallback.base_url, "gpt-4o-mini"))
        .with_retry_policy(RetryPolicy::deterministic(3, 10, 100));

    let err = chain
        .execute(None, &user_messages(), &[])
        .expect_err("invalid request must not retry or failover by default");

    assert_eq!(err.kind, ProviderErrorKind::InvalidRequest);
    assert_eq!(err.attempt_count, 1);
    assert_eq!(primary.hits(), 1);
    assert_eq!(fallback.hits(), 0);

    // Explicit opt-in policy can allow failover if desired.
    let primary2 = MockHttpServer::start(vec![MockAction::json(
        400,
        "Bad Request",
        json!({"error": {"message": "unsupported parameter on primary"}}),
    )]);
    let fallback2 = MockHttpServer::start(vec![MockAction::json(
        200,
        "OK",
        openai_ok_body("Opt-in failover succeeded"),
    )]);
    let policy = FailoverPolicy {
        failover_on_invalid_request: true,
        ..FailoverPolicy::default()
    };
    let result = FailoverChain::new(openai_config(&primary2.base_url, "primary"))
        .with_fallback(openai_config(&fallback2.base_url, "fallback"))
        .with_retry_policy(RetryPolicy::deterministic(3, 5, 50))
        .with_failover_policy(policy)
        .execute(None, &user_messages(), &[])
        .expect("opt-in failover succeeds");
    assert_eq!(primary2.hits(), 1);
    assert_eq!(fallback2.hits(), 1);
    assert!(result.metadata.failover_occurred);
}

#[test]
fn pre_first_byte_reset_retries_while_mid_stream_corruption_fails_as_malformed_stream() {
    // 1. Pre-first-byte connection drop is retryable TransientUpstream { status: None }.
    let reset_server = MockHttpServer::start(vec![
        MockAction::DropBeforeFirstByte,
        MockAction::json(200, "OK", openai_ok_body("Recovered after reset")),
    ]);
    let reset_result = call_provider_step_with_retry(
        &openai_config(&reset_server.base_url, "gpt-4o-mini"),
        &RetryPolicy::deterministic(2, 5, 50),
        None,
        &user_messages(),
        &[],
    )
    .expect("pre-first-byte reset should retry and succeed");
    assert_eq!(reset_server.hits(), 2);
    assert_eq!(reset_result.response.text, "Recovered after reset");
    assert_eq!(
        reset_result.metadata.retry_trace[0].error_kind,
        ProviderErrorKind::TransientUpstream { status: None }
    );

    // 2. Corrupt SSE frame after 200 OK is MalformedStream and does not retry.
    let bad_sse_server = MockHttpServer::start(vec![MockAction::sse(
        "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\ndata: {\"choices\":[broken\n\n",
    )]);
    let sse_err = call_provider_step_with_retry(
        &openai_config(&bad_sse_server.base_url, "gpt-4o-mini"),
        &RetryPolicy::deterministic(3, 5, 50),
        None,
        &user_messages(),
        &[],
    )
    .expect_err("corrupt SSE frame must fail as MalformedStream");
    assert_eq!(sse_err.kind, ProviderErrorKind::MalformedStream);
    assert_eq!(sse_err.attempt_count, 1);
    assert_eq!(bad_sse_server.hits(), 1);

    // 3. Truncated body after 200 OK headers is MalformedStream and does not retry.
    let truncated_server = MockHttpServer::start(vec![MockAction::TruncatedBodyAfter200]);
    let truncated_err = call_provider_step_with_retry(
        &openai_config(&truncated_server.base_url, "gpt-4o-mini"),
        &RetryPolicy::deterministic(3, 5, 50),
        None,
        &user_messages(),
        &[],
    )
    .expect_err("truncated 200 body must fail as MalformedStream");
    assert_eq!(truncated_err.kind, ProviderErrorKind::MalformedStream);
    assert_eq!(truncated_err.attempt_count, 1);
    assert_eq!(truncated_server.hits(), 1);

    // 4. First-byte timeout is TransientUpstream { status: None } and retries.
    let slow_server = MockHttpServer::start(vec![
        MockAction::DelayThenHttp {
            delay: Duration::from_millis(500),
            status: 200,
            body: openai_ok_body("Too slow").to_string(),
        },
        MockAction::json(200, "OK", openai_ok_body("Fast retry succeeded")),
    ]);
    let mut slow_cfg = openai_config(&slow_server.base_url, "gpt-4o-mini");
    slow_cfg.timeout_ms = 150;
    let slow_result = call_provider_step_with_retry(
        &slow_cfg,
        &RetryPolicy::deterministic(2, 5, 50),
        None,
        &user_messages(),
        &[],
    )
    .expect("timeout before first byte should retry and succeed");
    assert_eq!(slow_result.response.text, "Fast retry succeeded");
    assert_eq!(
        slow_result.metadata.retry_trace[0].error_kind,
        ProviderErrorKind::TransientUpstream { status: None }
    );
}

#[test]
fn normalized_cached_and_reasoning_tokens_match_across_openai_anthropic_and_gemini_over_http() {
    // OpenAI Chat Completions (JSON)
    let openai_chat_server = MockHttpServer::start(vec![MockAction::json(
        200,
        "OK",
        openai_ok_body("openai chat ok"),
    )]);
    let openai_chat = call_provider_step_typed(
        &openai_config(&openai_chat_server.base_url, "gpt-4o"),
        None,
        &user_messages(),
        &[],
    )
    .expect("openai chat");

    // OpenAI Responses API (JSON)
    let openai_resp_server = MockHttpServer::start(vec![MockAction::json(
        200,
        "OK",
        json!({
            "id": "resp_1",
            "output_text": "openai responses ok",
            "usage": {
                "input_tokens": 1000,
                "output_tokens": 250,
                "total_tokens": 1250,
                "input_tokens_details": {"cached_tokens": 600},
                "output_tokens_details": {"reasoning_tokens": 50}
            }
        }),
    )]);
    let mut resp_cfg = openai_config(&openai_resp_server.base_url, "gpt-5.4");
    resp_cfg.wire_api = "responses".to_string();
    let openai_resp =
        call_provider_step_typed(&resp_cfg, None, &user_messages(), &[]).expect("openai responses");

    // Anthropic Messages (JSON + SSE)
    let anthropic_server = MockHttpServer::start(vec![
        MockAction::json(
            200,
            "OK",
            json!({
                "id": "msg_1",
                "type": "message",
                "role": "assistant",
                "content": [{"type": "text", "text": "anthropic ok"}],
                "stop_reason": "end_turn",
                "usage": {
                    "input_tokens": 300,
                    "cache_creation_input_tokens": 100,
                    "cache_read_input_tokens": 600,
                    "output_tokens": 250,
                    "thinking_tokens": 50
                }
            }),
        ),
        MockAction::sse(concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":300,\"cache_creation_input_tokens\":100,\"cache_read_input_tokens\":600}}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"anthropic sse\"}}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":250,\"thinking_tokens\":50}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n"
        )),
    ]);
    let anthropic_json = call_provider_step_typed(
        &anthropic_config(&anthropic_server.base_url, "claude-sonnet-4-5"),
        None,
        &user_messages(),
        &[],
    )
    .expect("anthropic json");
    let mut anthropic_sse_cfg = anthropic_config(&anthropic_server.base_url, "claude-sonnet-4-5");
    anthropic_sse_cfg.stream = true;
    let anthropic_sse = call_provider_step_typed(&anthropic_sse_cfg, None, &user_messages(), &[])
        .expect("anthropic sse");

    // Gemini generateContent (JSON)
    let gemini_server = MockHttpServer::start(vec![MockAction::json(
        200,
        "OK",
        json!({
            "candidates": [{
                "content": {
                    "role": "model",
                    "parts": [{"text": "gemini ok"}]
                },
                "finishReason": "STOP"
            }],
            "usageMetadata": {
                "promptTokenCount": 1000,
                "cachedContentTokenCount": 600,
                "candidatesTokenCount": 200,
                "thoughtsTokenCount": 50
            }
        }),
    )]);
    let gemini_json = call_provider_step_typed(
        &gemini_config(&gemini_server.base_url, "gemini-2.5-pro"),
        None,
        &user_messages(),
        &[],
    )
    .expect("gemini json");

    for (label, res) in [
        ("openai_chat", &openai_chat),
        ("openai_responses", &openai_resp),
        ("anthropic_json", &anthropic_json),
        ("anthropic_sse", &anthropic_sse),
        ("gemini_json", &gemini_json),
    ] {
        let u = &res.metadata.usage;
        assert_eq!(u.input_tokens, 1000, "{label} input_tokens");
        assert_eq!(u.cached_input_tokens, 600, "{label} cached_input_tokens");
        assert_eq!(u.output_tokens, 250, "{label} output_tokens");
        assert_eq!(u.reasoning_tokens, 50, "{label} reasoning_tokens");
        assert_eq!(u.total_tokens, 1250, "{label} total_tokens");
        assert!(u.latency_ms.is_some(), "{label} latency_ms must be set");
    }

    // Anthropic specifically tracks cache_creation_input_tokens separately from uncached input.
    assert_eq!(
        anthropic_json.metadata.usage.cache_creation_input_tokens,
        100
    );
    assert_eq!(anthropic_json.metadata.usage.uncached_input_tokens, 300);
    assert_eq!(openai_chat.metadata.usage.uncached_input_tokens, 400);
    assert_eq!(gemini_json.metadata.usage.uncached_input_tokens, 400);
}

#[test]
fn retry_after_header_parser_covers_all_standard_and_vendor_formats() {
    // 2026-12-24T00:00:00Z in Unix ms:
    // 2026-12-24 is 20811 days after 1970-01-01 -> 20811 * 86400 * 1000 = 1_798_070_400_000
    let now_ms = 1_798_070_400_000_u64;

    // 1. retry-after-ms takes precedence over retry-after and x-ratelimit-reset-*
    let headers = BTreeMap::from([
        ("Retry-After-Ms".to_string(), "350".to_string()),
        ("Retry-After".to_string(), "5".to_string()),
        ("x-ratelimit-reset-requests".to_string(), "10s".to_string()),
    ]);
    assert_eq!(parse_retry_after_ms_at(&headers, now_ms), Some(350));

    // 2. Standard Retry-After seconds (integer & fractional)
    let headers = BTreeMap::from([("retry-after".to_string(), "3".to_string())]);
    assert_eq!(parse_retry_after_ms_at(&headers, now_ms), Some(3_000));
    let headers = BTreeMap::from([("retry-after".to_string(), "1.5".to_string())]);
    assert_eq!(parse_retry_after_ms_at(&headers, now_ms), Some(1_500));

    // 3. RFC 7231 IMF-fixdate (5 seconds after now_ms)
    let headers = BTreeMap::from([(
        "retry-after".to_string(),
        "Thu, 24 Dec 2026 00:00:05 GMT".to_string(),
    )]);
    assert_eq!(parse_retry_after_ms_at(&headers, now_ms), Some(5_000));

    // 4. OpenAI Go-style x-ratelimit-reset-* duration strings (picks max of requests & tokens)
    let headers = BTreeMap::from([
        (
            "x-ratelimit-reset-requests".to_string(),
            "250ms".to_string(),
        ),
        ("x-ratelimit-reset-tokens".to_string(), "1m30s".to_string()),
    ]);
    assert_eq!(parse_retry_after_ms_at(&headers, now_ms), Some(90_000));

    // 5. Anthropic RFC 3339 timestamp reset header
    let headers = BTreeMap::from([(
        "anthropic-ratelimit-requests-reset".to_string(),
        "2026-12-24T00:00:04.250Z".to_string(),
    )]);
    assert_eq!(parse_retry_after_ms_at(&headers, now_ms), Some(4_250));

    // 6. Unix epoch seconds in x-ratelimit-reset
    let headers = BTreeMap::from([(
        "x-ratelimit-reset".to_string(),
        (now_ms / 1_000 + 7).to_string(),
    )]);
    assert_eq!(parse_retry_after_ms_at(&headers, now_ms), Some(7_000));
}

#[test]
fn retry_policy_backoff_bounds_and_jitter_modes() {
    let det = RetryPolicy::deterministic(5, 100, 500);
    assert_eq!(det.compute_delay_ms(1, None), 100);
    assert_eq!(det.compute_delay_ms(2, None), 200);
    assert_eq!(det.compute_delay_ms(3, None), 400);
    assert_eq!(det.compute_delay_ms(4, None), 500); // capped at max_delay_ms
    assert_eq!(det.compute_delay_ms(40, None), 500); // overflow safe
    assert_eq!(det.compute_delay_ms(1, Some(320)), 320); // respects Retry-After
    assert_eq!(det.compute_delay_ms(1, Some(999_999)), 500); // caps Retry-After

    let jittered = RetryPolicy {
        max_attempts: 5,
        base_delay_ms: 200,
        max_delay_ms: 1_000,
        jitter_mode: JitterMode::Bounded,
    };
    for _ in 0..32 {
        let d1 = jittered.compute_delay_ms(1, None);
        assert!((100..=200).contains(&d1), "d1={d1} out of [100, 200]");
        let d4 = jittered.compute_delay_ms(4, None);
        assert!((500..=1_000).contains(&d4), "d4={d4} out of [500, 1000]");
    }
}

#[test]
fn error_classifier_handles_vendor_specific_edge_cases() {
    let empty_headers = BTreeMap::new();
    let now_ms = 1_798_070_400_000_u64;

    // Gemini returns HTTP 400 with API_KEY_INVALID reason
    let gemini_auth = classify_http_error_at(
        "gemini",
        "gemini-2.5-pro",
        400,
        &empty_headers,
        r#"{"error":{"code":400,"message":"API key not valid. Please pass a valid API key.","status":"INVALID_ARGUMENT","details":[{"reason":"API_KEY_INVALID"}]}}"#,
        "application/json",
        now_ms,
    );
    assert_eq!(gemini_auth.kind, ProviderErrorKind::AuthenticationFailed);

    // Gemini 429 with retryDelay inside JSON details when headers are absent
    let gemini_rl = classify_http_error_at(
        "gemini",
        "gemini-2.5-pro",
        429,
        &empty_headers,
        r#"{"error":{"code":429,"message":"Quota exceeded","status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"4s"}]}}"#,
        "application/json",
        now_ms,
    );
    assert_eq!(
        gemini_rl.kind,
        ProviderErrorKind::RateLimited {
            retry_after_ms: Some(4_000)
        }
    );

    // Anthropic 529 Overloaded
    let anthropic_529 = classify_http_error_at(
        "anthropic",
        "claude-sonnet-4-5",
        529,
        &empty_headers,
        r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
        "application/json",
        now_ms,
    );
    assert_eq!(
        anthropic_529.kind,
        ProviderErrorKind::TransientUpstream { status: Some(529) }
    );

    // Generic 500/502/503/504 HTML gateway errors
    for status in [500_u16, 502, 503, 504] {
        let err = classify_http_error_at(
            "openai",
            "gpt-4o",
            status,
            &empty_headers,
            "<html><title>Bad Gateway</title></html>",
            "text/html",
            now_ms,
        );
        assert_eq!(
            err.kind,
            ProviderErrorKind::TransientUpstream {
                status: Some(status)
            }
        );
        assert!(err.message.contains("Bad Gateway"));
    }
}

#[test]
fn usage_extractors_handle_streaming_and_direct_payloads() {
    let chat_sse = extract_openai_chat_sse_usage(&[
        json!({"choices": [{"delta": {"content": "hi"}}]}),
        json!({
            "choices": [],
            "usage": {
                "prompt_tokens": 500,
                "completion_tokens": 80,
                "prompt_tokens_details": {"cached_tokens": 300},
                "completion_tokens_details": {"reasoning_tokens": 20}
            }
        }),
    ]);
    assert_eq!(chat_sse.input_tokens, 500);
    assert_eq!(chat_sse.cached_input_tokens, 300);
    assert_eq!(chat_sse.uncached_input_tokens, 200);
    assert_eq!(chat_sse.output_tokens, 80);
    assert_eq!(chat_sse.reasoning_tokens, 20);
    assert_eq!(chat_sse.total_tokens, 580);

    let deepseek_style = extract_openai_chat_usage(&json!({
        "usage": {
            "prompt_tokens": 400,
            "completion_tokens": 60,
            "prompt_cache_hit_tokens": 250,
            "reasoning_tokens": 15
        }
    }));
    assert_eq!(deepseek_style.cached_input_tokens, 250);
    assert_eq!(deepseek_style.reasoning_tokens, 15);

    let responses = extract_openai_responses_usage(&json!({
        "usage": {
            "input_tokens": 900,
            "output_tokens": 120,
            "input_tokens_details": {"cached_tokens": 450},
            "output_tokens_details": {"reasoning_tokens": 30}
        }
    }));
    assert_eq!(responses.cached_input_tokens, 450);
    assert_eq!(responses.reasoning_tokens, 30);

    let anthropic_direct = extract_anthropic_usage(&json!({
        "usage": {
            "input_tokens": 100,
            "cache_creation_input_tokens": 50,
            "cache_read_input_tokens": 200,
            "output_tokens": 75
        }
    }));
    assert_eq!(anthropic_direct.input_tokens, 350);
    assert_eq!(anthropic_direct.cached_input_tokens, 200);
    assert_eq!(anthropic_direct.cache_creation_input_tokens, 50);
    assert_eq!(anthropic_direct.uncached_input_tokens, 100);
    assert_eq!(anthropic_direct.total_tokens, 425);

    let anthropic_stream = extract_anthropic_stream_usage(&[
        json!({
            "type": "message_start",
            "message": {
                "usage": {
                    "input_tokens": 100,
                    "cache_read_input_tokens": 200,
                    "cache_creation_input_tokens": 50
                }
            }
        }),
        json!({
            "type": "message_delta",
            "usage": {"output_tokens": 75}
        }),
    ]);
    assert_eq!(anthropic_stream, anthropic_direct);

    let gemini = extract_gemini_usage(&[
        json!({"candidates": [{"content": {"parts": [{"text": "part 1"}]}}]}),
        json!({
            "candidates": [{"content": {"parts": [{"text": "part 2"}]}, "finishReason": "STOP"}],
            "usageMetadata": {
                "promptTokenCount": 700,
                "cachedContentTokenCount": 400,
                "candidatesTokenCount": 90,
                "thoughtsTokenCount": 30
            }
        }),
    ]);
    assert_eq!(gemini.input_tokens, 700);
    assert_eq!(gemini.cached_input_tokens, 400);
    assert_eq!(gemini.uncached_input_tokens, 300);
    assert_eq!(gemini.output_tokens, 120);
    assert_eq!(gemini.reasoning_tokens, 30);
    assert_eq!(gemini.total_tokens, 820);
}
