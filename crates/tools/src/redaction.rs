//! Deterministic, zero-heavy-dependency secret redactor for tool and MCP outputs.

use std::sync::{LazyLock, OnceLock};

use regex::{Captures, Regex};
use serde_json::{Map, Value};

pub const PLACEHOLDER_DB_PASSWORD: &str = "[REDACTED:DB_PASSWORD]";
pub const PLACEHOLDER_JWT: &str = "[REDACTED:JWT]";
pub const PLACEHOLDER_K8S_TOKEN: &str = "[REDACTED:K8S_TOKEN]";
pub const PLACEHOLDER_KUBECONFIG_CERT: &str = "[REDACTED:KUBECONFIG_CERT]";
pub const PLACEHOLDER_CLOUD_SECRET: &str = "[REDACTED:CLOUD_SECRET]";
pub const PLACEHOLDER_API_KEY: &str = "[REDACTED:API_KEY]";
pub const PLACEHOLDER_GITHUB_TOKEN: &str = "[REDACTED:GITHUB_TOKEN]";
pub const PLACEHOLDER_AWS_KEY: &str = "[REDACTED:AWS_KEY]";
pub const PLACEHOLDER_BEARER_TOKEN: &str = "[REDACTED:BEARER_TOKEN]";
pub const PLACEHOLDER_PRIVATE_KEY: &str = "[REDACTED:PRIVATE_KEY]";
pub const PLACEHOLDER_URL_CREDENTIAL: &str = "[REDACTED:URL_CREDENTIAL]";

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RedactionReport {
    pub redacted: String,
    pub count: usize,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SecretRedactor;

impl SecretRedactor {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    #[must_use]
    pub fn redact(&self, input: &str) -> RedactionReport {
        if input.is_empty() {
            return RedactionReport::default();
        }
        let mut current = input.to_string();
        let mut total = 0usize;

        // 1. Complete and truncated PEM private key blocks.
        (current, total) = apply_whole_match_replacement(
            &current,
            total,
            pem_block_regex(),
            PLACEHOLDER_PRIVATE_KEY,
        );
        (current, total) = apply_whole_match_replacement(
            &current,
            total,
            truncated_pem_block_regex(),
            PLACEHOLDER_PRIVATE_KEY,
        );

        (current, total) = assignment(&current, total, &CERT, PLACEHOLDER_KUBECONFIG_CERT);
        // URL-embedded user:password@ credentials (preserves scheme & host).
        (current, total) =
            apply_capture_replacement(&current, total, url_credential_regex(), |c| {
                format!("{}{PLACEHOLDER_URL_CREDENTIAL}{}", &c[1], &c[4])
            });

        // Authorization: Bearer <token> headers and key/value assignments.
        (current, total) = apply_capture_replacement(&current, total, bearer_token_regex(), |c| {
            format!("{}{PLACEHOLDER_BEARER_TOKEN}", &c[1])
        });

        (current, total) = redact_jwt(&current, total);
        // GitHub tokens (ghp_, gho_, ghu_, ghs_, ghr_, github_pat_).
        (current, total) = apply_whole_match_replacement(
            &current,
            total,
            github_token_regex(),
            PLACEHOLDER_GITHUB_TOKEN,
        );

        // AWS access key IDs and explicit AWS secret access key assignments.
        (current, total) =
            apply_whole_match_replacement(&current, total, aws_key_id_regex(), PLACEHOLDER_AWS_KEY);
        (current, total) =
            apply_capture_replacement(&current, total, aws_secret_assignment_regex(), |c| {
                format!("{}{PLACEHOLDER_AWS_KEY}{}", &c[1], &c[3])
            });

        // Explicit provider API key prefixes (Anthropic, OpenAI scoped, Stripe, Gemini, Slack, HF).
        (current, total) = apply_whole_match_replacement(
            &current,
            total,
            provider_api_key_regex(),
            PLACEHOLDER_API_KEY,
        );

        // Generic high-entropy `sk-...` API keys (guarded against low-entropy/kebab identifiers).
        (current, total) = apply_generic_sk_redaction(&current, total);

        (current, total) =
            apply_whole_match_replacement(&current, total, &CLOUD_ID, PLACEHOLDER_CLOUD_SECRET);
        (current, total) = assignment(&current, total, &CLOUD, PLACEHOLDER_CLOUD_SECRET);
        (current, total) = assignment(&current, total, &KUBE, PLACEHOLDER_K8S_TOKEN);
        (current, total) = assignment(&current, total, &YAML_TOKEN, PLACEHOLDER_K8S_TOKEN);
        (current, total) = assignment(&current, total, &PASSWORD, PLACEHOLDER_DB_PASSWORD);

        RedactionReport {
            redacted: current,
            count: total,
        }
    }

    #[must_use]
    pub fn redact_str(&self, input: &str) -> String {
        self.redact(input).redacted
    }

    #[must_use]
    pub fn redact_value(&self, value: &Value) -> (Value, usize) {
        match value {
            Value::String(text) => {
                let report = self.redact(text);
                (Value::String(report.redacted), report.count)
            }
            Value::Array(items) => {
                let mut count = 0usize;
                let mut redacted = Vec::with_capacity(items.len());
                for item in items {
                    let (next, item_count) = self.redact_value(item);
                    count += item_count;
                    redacted.push(next);
                }
                (Value::Array(redacted), count)
            }
            Value::Object(object) => {
                let mut count = 0usize;
                let mut redacted = Map::with_capacity(object.len());
                for (key, item) in object {
                    // A parsed JSON object separates assignment names from their
                    // values. Preserve that context for credential-bearing keys.
                    let (next, item_count) = if let Value::String(text) = item
                        && credential_field(key)
                    {
                        let prefix = format!("{key}: ");
                        let report = self.redact(&format!("{prefix}{text}"));
                        let value = report
                            .redacted
                            .strip_prefix(&prefix)
                            .unwrap_or(&report.redacted);
                        (Value::String(value.to_owned()), report.count)
                    } else {
                        self.redact_value(item)
                    };
                    count += item_count;
                    redacted.insert(key.clone(), next);
                }
                (Value::Object(redacted), count)
            }
            _ => (value.clone(), 0),
        }
    }
}

#[must_use]
pub fn redact_secrets(input: &str) -> String {
    SecretRedactor::new().redact_str(input)
}

#[must_use]
pub fn redact_secrets_with_report(input: &str) -> RedactionReport {
    SecretRedactor::new().redact(input)
}

fn apply_whole_match_replacement(
    input: &str,
    mut total: usize,
    regex: &Regex,
    placeholder: &str,
) -> (String, usize) {
    let mut replaced = 0usize;
    let output = regex.replace_all(input, |_captures: &Captures<'_>| {
        replaced += 1;
        placeholder
    });
    total += replaced;
    (output.into_owned(), total)
}

fn apply_capture_replacement<F>(
    input: &str,
    mut total: usize,
    regex: &Regex,
    mut formatter: F,
) -> (String, usize)
where
    F: FnMut(&Captures<'_>) -> String,
{
    let mut replaced = 0usize;
    let output = regex.replace_all(input, |captures: &Captures<'_>| {
        replaced += 1;
        formatter(captures)
    });
    total += replaced;
    (output.into_owned(), total)
}

fn apply_generic_sk_redaction(input: &str, mut total: usize) -> (String, usize) {
    let mut replaced = 0usize;
    let output = generic_sk_regex().replace_all(input, |captures: &Captures<'_>| {
        let token = &captures[0];
        let payload = token.strip_prefix("sk-").unwrap_or_default();
        if looks_like_high_entropy_key(payload) {
            replaced += 1;
            PLACEHOLDER_API_KEY.to_owned()
        } else {
            captures[0].to_string()
        }
    });
    total += replaced;
    (output.into_owned(), total)
}

fn looks_like_high_entropy_key(payload: &str) -> bool {
    if payload.len() < 20 {
        return false;
    }
    // Reject plain lowercase kebab-case identifiers such as `sk-my-local-helper-function`.
    if payload.contains('-')
        && payload
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte == b'-')
    {
        return false;
    }

    let mut has_lower = false;
    let mut has_upper = false;
    let mut has_digit = false;
    let mut counts = [0u32; 256];
    for byte in payload.bytes() {
        counts[usize::from(byte)] += 1;
        if byte.is_ascii_lowercase() {
            has_lower = true;
        } else if byte.is_ascii_uppercase() {
            has_upper = true;
        } else if byte.is_ascii_digit() {
            has_digit = true;
        }
    }
    let classes = usize::from(has_lower) + usize::from(has_upper) + usize::from(has_digit);
    let len = payload.len() as f64;
    let entropy = counts
        .iter()
        .filter(|&&count| count > 0)
        .map(|&count| {
            let p = f64::from(count) / len;
            -p * p.log2()
        })
        .sum::<f64>();

    (classes >= 2 && entropy >= 2.8) || (classes >= 1 && entropy >= 3.5 && !payload.contains('-'))
}

fn pem_block_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----[\s\S]*?-----END [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----",
        )
        .expect("valid PEM private key regex")
    })
}

fn truncated_pem_block_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----(?:\r?\n(?:\d+(?:>>>|  \||[|:])\s*)?(?:Proc-Type:[^\r\n]*|DEK-Info:[^\r\n]*|[A-Za-z0-9+/=_-]{16,}))+",
        )
        .expect("valid truncated PEM private key regex")
    })
}

fn url_credential_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"([a-zA-Z][a-zA-Z0-9+.-]{1,15}://)([^/\s:@"'<>\[\]?#]*):([^/\s@"'<>\[\]?#]+)(@)"#,
        )
        .expect("valid URL credential regex")
    })
}

fn bearer_token_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?-u:\b)((?i-u:authorization)["']?\s*[:=]\s*["']?\s*(?i-u:bearer)\s+)([A-Za-z0-9._~+/=-]{8,})"#)
            .expect("valid bearer token regex")
    })
}

// Secret formats use ASCII token alphabets. Keep Unicode enabled for surrounding
// text, but test boundaries against ASCII word characters, including at CJK edges.
fn github_token_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?-u:\b)(?:github_pat_[A-Za-z0-9_]{20,}|gh[pousr]_[A-Za-z0-9]{20,})(?-u:\b)")
            .expect("valid GitHub token regex")
    })
}

fn aws_key_id_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?-u:\b)(?:AKIA|ASIA|ABIA|ACCA)[0-9A-Z]{16}(?-u:\b)")
            .expect("valid AWS key ID regex")
    })
}

fn aws_secret_assignment_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?-u:\b)((?i-u:aws_secret_access_key)["']?\s*[:=]\s*["']?)([A-Za-z0-9/+=]{40})(["']?)"#,
        )
        .expect("valid AWS secret assignment regex")
    })
}

fn provider_api_key_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // Greedy variable-length tokens consume the entire ASCII run, including
        // trailing hyphens. A final word boundary would back up to an inner '-'.
        // A fixed-width Gemini key may end in either a word byte or a hyphen.
        Regex::new(concat!(
            r"(?-u:\b)(?:",
            r"sk-(?:ant|proj|svcacct|admin|live|test)-[A-Za-z0-9_-]{16,}",
            r"|xox[baprs]-[A-Za-z0-9-]{16,}",
            r"|(?:sk_(?:live|test)_[A-Za-z0-9]{16,}|hf_[A-Za-z0-9]{24,})(?-u:\b)",
            r"|AIza[0-9A-Za-z_-]{34}(?-u:\w\b|-\B)",
            r")",
        ))
        .expect("valid provider API key regex")
    })
}

fn generic_sk_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?-u:\b)sk-[A-Za-z0-9_-]{20,}").expect("valid generic sk key regex")
    })
}

fn credential_field(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    [
        "password",
        "passwd",
        "pwd",
        "passphrase",
        "token",
        "authorization",
        "-data",
        "key",
        "id",
        "secret",
    ]
    .iter()
    .any(|suffix| lower.ends_with(suffix))
}

fn assignment_regex(key: &str, value: &str) -> Regex {
    Regex::new(&format!(
        r#"(?-u:\b)((?i-u:{key})["']?\s*[:=]\s*["']?)({value})(["']?)"#
    ))
    .expect("static credential pattern")
}
static CERT: LazyLock<Regex> = LazyLock::new(|| {
    assignment_regex(
        "client-key-data|client-certificate-data|certificate-authority-data",
        "[A-Za-z0-9+/=_-]{32,}",
    )
});
static CLOUD_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?-u:\b)(?:LTAI[0-9A-Za-z]{12,24}|AKID[0-9A-Za-z]{32})(?-u:\b)")
        .expect("cloud key id")
});
static CLOUD: LazyLock<Regex> = LazyLock::new(|| {
    assignment_regex(
        "(?:(?:alibaba_?cloud|aliyun|oss|cos|obs|s3|tencent_?cloud|volc|cloud)_)?(?:access_?key_?(?:id|secret)|secret_?(?:access_?)?key|secret_?id|access_?key)",
        "[A-Za-z0-9/+=_-]{16,}",
    )
});
static KUBE: LazyLock<Regex> = LazyLock::new(|| {
    assignment_regex(
        "service_?account_?token|kube_?token|k8s_?token",
        "[A-Za-z0-9._~+/=-]{16,}",
    )
});
static YAML_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?m)^([ \t]*(?:[0-9]+(?:>>>|  \||[|:])\s*)?token\s*:\s*["']?)([A-Za-z0-9._~+/=-]{20,})(["']?)[ \t]*\r?$"#).expect("yaml token")
});
static PASSWORD: LazyLock<Regex> = LazyLock::new(|| {
    assignment_regex(
        "(?:[a-z0-9_.-]*_)?(?:password|passwd|pwd|passphrase)",
        r"[A-Za-z0-9!#$%&*+\-./:?@^_~|=]{4,}",
    )
});

fn assignment(
    input: &str,
    mut count: usize,
    pattern: &Regex,
    placeholder: &str,
) -> (String, usize) {
    let text = pattern.replace_all(input, |c: &Captures<'_>| {
        let value = &c[2];
        if (placeholder == PLACEHOLDER_DB_PASSWORD
            && (matches!(
                value.to_ascii_lowercase().as_str(),
                "true" | "false" | "null" | "none" | "nil" | "empty" | "required" | "optional"
            ) || value.bytes().all(|b| b == b'*')
                || value
                    .strip_prefix('$')
                    .is_some_and(|v| v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))))
            || (placeholder == PLACEHOLDER_CLOUD_SECRET
                && value.contains('-')
                && value.bytes().all(|b| b.is_ascii_lowercase() || b == b'-'))
        {
            return c[0].to_owned();
        }
        count += 1;
        format!("{}{placeholder}{}", &c[1], &c[3])
    });
    (text.into_owned(), count)
}

// Only decode enough untrusted base64url to recognize a header or issuer.
// This redactor makes no assertion about the token's authenticity.
fn decode_base64url_prefix(segment: &str) -> Option<String> {
    let mut out = Vec::new();
    let mut acc = 0u16;
    let mut bits = 0;
    for b in segment.bytes().take(16384) {
        let digit = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        };
        acc = acc << 6 | u16::from(digit);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    String::from_utf8(out).ok()
}

fn redact_jwt(input: &str, mut count: usize) -> (String, usize) {
    static JWT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?-u:\b)(eyJ[A-Za-z0-9_-]{10,})\.(e[yYwW][A-Za-z0-9_-]{10,})\.[A-Za-z0-9_-]{14,}(?-u:[A-Za-z0-9_]\b|-\B)").expect("JWT pattern")
    });
    let text = JWT.replace_all(input, |c: &Captures<'_>| {
        let valid = decode_base64url_prefix(&c[1])
            .filter(|s| s.starts_with("{\""))
            .and_then(|h| serde_json::from_str::<Value>(&h).ok())
            .is_some_and(|h| ["alg", "typ", "kid"].iter().any(|key| h.get(key).is_some()));
        if !valid {
            return c[0].to_owned();
        }
        count += 1;
        if decode_base64url_prefix(&c[2]).is_some_and(|p| {
            p.contains("kubernetes.io/serviceaccount")
                || p.contains("kubernetes/serviceaccount")
                || p.contains("\"kubernetes.io\"")
        }) {
            PLACEHOLDER_K8S_TOKEN.into()
        } else {
            PLACEHOLDER_JWT.into()
        }
    });
    (text.into_owned(), count)
}
