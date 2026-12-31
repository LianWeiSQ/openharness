//! Deterministic attribution for failed tools. Never classify successful output.
use std::collections::BTreeMap;

use openharness_protocol::tool_error_class::*;
use serde_json::Value;

/// Argument decoding can fail before CommandPolicy gets a well-formed request.
#[must_use]
pub fn policy_error_class(code: &str) -> &'static str {
    match code {
        "invalid_cluster_request" | "invalid_custom_tool_args" | "invalid_lifecycle_hook_args" => {
            INVALID_ARGS
        }
        "custom_tool_not_found" | "lifecycle_hook_not_found" => UNKNOWN,
        _ => POLICY_BLOCK,
    }
}

/// Use the original metadata before the runtime reduces it for storage. Never
/// let subprocess text (or a path supplied by the model) override a known cause.
#[must_use]
pub fn classify_tool_error(
    name: &str,
    message: &str,
    metadata: &BTreeMap<String, Value>,
) -> &'static str {
    let kind = metadata
        .get("error_kind")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let flag = |key: &str| metadata.get(key).and_then(Value::as_bool) == Some(true);
    match kind {
        "lifecycle_hook_runtime_error" => return UNKNOWN,
        "lifecycle_hook_blocked" => return HOOK_VETO,
        "workspace_boundary_denied"
        | "workspace_path_escape"
        | "workspace_symlink_escape"
        | "workspace_symlink_loop"
        | "sensitive_file_denied"
        | "git_push_denied"
        | "command_blocked"
        | "permission_denied"
        | "permission_required"
        | "approval_denied"
        | "skill_tool_restricted"
        | "tool_disabled_by_command_policy"
        | "shell_disabled_by_command_policy"
        | "command_policy_disabled" => return POLICY_BLOCK,
        "invalid_args"
        | "invalid_cluster_request"
        | "invalid_custom_tool_args"
        | "invalid_lifecycle_hook_args"
        | "invalid_workspace_path"
        | "tool_call_invalid_json"
        | "schema_validation_failed" => return INVALID_ARGS,
        "path_not_found" => return PATH_NOT_FOUND,
        "command_timeout" => return TIMEOUT,
        _ => {}
    }
    if flag("hook_blocked") {
        return HOOK_VETO;
    }
    if flag("permission_denied") || flag("approval_denied") || flag("repeat_loop_blocked") {
        return POLICY_BLOCK;
    }
    if flag("timed_out") {
        return TIMEOUT;
    }
    let code = metadata.get("returncode").and_then(Value::as_i64);
    match code {
        Some(124) => return TIMEOUT,
        Some(127) => return MISSING_DEPENDENCY,
        _ => {}
    }

    // Some legacy argument and filesystem helpers still return plain strings.
    if code.is_none() {
        if message.starts_with("Path escapes session root")
            || message.starts_with("Access to sensitive credential file denied")
            || message.starts_with("Must read existing file before")
        {
            return POLICY_BLOCK;
        }
        if message.starts_with("File not found:")
            || message.starts_with("Artifact not found:")
            || message.starts_with("working directory no longer exists")
            || message == "Invalid cluster working directory"
        {
            return PATH_NOT_FOUND;
        }
        if [
            "Missing required parameter:",
            "Expected string input for ",
            "Expected string item in ",
            "Expected boolean input for ",
            "Expected list input for ",
            "Expected non-negative integer input for ",
            "Invalid artifact_id:",
            "invalid web_fetch url:",
            "web_fetch only supports ",
            "regex parse error:",
            "old_string and new_string must be different",
            "Path is a directory, not a file:",
        ]
        .iter()
        .any(|prefix| message.starts_with(prefix))
        {
            return INVALID_ARGS;
        }
    }

    classify_diagnostic(name, kind, code, message)
}

fn classify_diagnostic(name: &str, kind: &str, code: Option<i64>, message: &str) -> &'static str {
    let text = message.to_ascii_lowercase();
    let contains = |markers: &[&str]| markers.iter().any(|m| text.contains(m));
    if contains(&[
        "sandbox-exec:",
        "operation not permitted",
        "sandbox: deny",
        "sandbox denied",
        "seatbelt denied",
    ]) {
        return SANDBOX_DENIED;
    }
    if contains(&[
        "command not found",
        "modulenotfounderror",
        "no module named",
        "cannot find module",
        "cannot find package",
        "bad interpreter",
        "required file not found",
    ]) {
        return MISSING_DEPENDENCY;
    }
    if contains(&[
        "no such file or directory",
        "os error 2)",
        "cannot find the file specified",
    ]) {
        if matches!(
            name,
            "read"
                | "edit"
                | "write"
                | "ls"
                | "glob"
                | "grep"
                | "code_search"
                | crate::READ_ARTIFACT_TOOL_ID
                | crate::LOG_WINDOW_TOOL_ID
        ) {
            return PATH_NOT_FOUND;
        }
        if kind == "command_spawn_failed"
            || contains(&[
                "failed to run command",
                "/usr/bin/env:",
                "exec:",
                "execvp",
                "spawn ",
            ])
        {
            return MISSING_DEPENDENCY;
        }
    }
    // A connection timing out is a network failure, not a command deadline.
    if contains(&[
        "could not resolve host",
        "could not resolve proxy",
        "failed to resolve host",
        "failed to resolve address",
        "name or service not known",
        "temporary failure in name resolution",
        "nodename nor servname provided",
        "failed to lookup address",
        "dns error",
        "dns resolution failed",
        "dns lookup failed",
        "no such host",
        "getaddrinfo",
        "enotfound",
        "connection refused",
        "connection reset",
        "connectionreset",
        "connectionrefused",
        "network is unreachable",
        "network unreachable",
        "no route to host",
        "connection timed out",
        "connection timeout",
        "connect timeout",
        "connect timed out",
        "eai_again",
        "econnrefused",
        "econnreset",
        "enetunreach",
        "etimedout",
    ]) {
        return NETWORK;
    }
    if contains(&[
        "timed out",
        "timedout",
        "tool timeout",
        "command timeout",
        "execution timeout",
        "timeout:",
        "deadline exceeded",
        "command_timeout",
    ]) {
        return TIMEOUT;
    }
    if code.is_none()
        && contains(&[
            "invalid arguments",
            "invalid params",
            "invalid json",
            "schema validation failed",
        ])
    {
        return INVALID_ARGS;
    }
    UNKNOWN
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ToolContext, Toolkit};
    use openharness_protocol::ToolResult;
    use serde_json::json;

    fn execute(name: &str, input: Value) -> ToolResult {
        let mut ctx = ToolContext::new(env!("CARGO_MANIFEST_DIR"));
        Toolkit::with_builtins().execute(name, input, "id", &mut ctx)
    }

    fn process_error(code: i32, text: &str) -> &'static str {
        classify_tool_error(
            "bash",
            text,
            &BTreeMap::from([("returncode".into(), json!(code))]),
        )
    }

    #[test]
    fn timeout_takes_priority_over_process_text() {
        assert_eq!(process_error(124, "connection refused"), "env.timeout");
        assert_eq!(
            classify_tool_error(
                "bash",
                "command not found",
                &BTreeMap::from([("error_kind".into(), json!("command_timeout")),])
            ),
            "env.timeout"
        );
    }

    #[test]
    fn network_includes_connection_timeouts_and_dns_errors() {
        for message in [
            "Could not resolve host: example.invalid",
            "Temporary failure in name resolution",
            "Connection refused",
            "Connection reset by peer",
            "Network is unreachable",
            "Connection timed out",
        ] {
            assert_eq!(process_error(1, message), "env.network", "{message}");
        }
    }

    #[test]
    fn missing_dependency_covers_executables_and_language_modules() {
        assert_eq!(process_error(127, ""), "env.missing_dependency");
        assert_eq!(
            classify_tool_error(
                "cluster_exec",
                "No such file or directory",
                &BTreeMap::from([("error_kind".into(), json!("command_spawn_failed")),])
            ),
            "env.missing_dependency"
        );
        for message in [
            "bash: xyz: command not found",
            "/usr/bin/env: 'python3': No such file or directory",
            "bad interpreter: No such file or directory",
            "ModuleNotFoundError: pkg",
            "No module named 'pkg'",
            "Cannot find module 'pkg'",
        ] {
            assert_eq!(
                process_error(1, message),
                "env.missing_dependency",
                "{message}"
            );
        }
    }

    #[test]
    fn sandbox_denial_is_distinct_from_runtime_policy() {
        assert_eq!(
            process_error(1, "sandbox-exec: sandbox_apply: Operation not permitted"),
            "env.sandbox_denied"
        );
        assert_eq!(
            process_error(1, "Operation not permitted"),
            "env.sandbox_denied"
        );
    }

    #[test]
    fn invalid_args_include_types_missing_keys_and_timeout_ranges() {
        for (name, input) in [
            ("read", json!({})),
            ("read", json!({"file_path":false})),
            ("read", json!({"file_path":"unused","offset":-1})),
            ("bash", json!({"command":"echo","timeout_ms":0})),
            ("log_window", json!({"file_path":"unused","max_windows":99})),
            ("ls", json!({"_raw":"{"})),
        ] {
            let result = execute(name, input);
            assert_eq!(
                result.error_class.as_deref(),
                Some("usage.invalid_args"),
                "{result:?}"
            );
        }
    }

    #[test]
    fn missing_targets_are_not_missing_executables() {
        let missing = "missing/command not found";
        for (name, input) in [
            ("read", json!({"file_path":missing})),
            (
                "edit",
                json!({"file_path":missing,"old_string":"a","new_string":"b"}),
            ),
            ("ls", json!({"path":missing})),
            ("glob", json!({"path":missing,"pattern":"*"})),
            ("grep", json!({"path":missing,"pattern":"a"})),
            ("code_search", json!({"path":missing,"query":"a"})),
            ("log_window", json!({"file_path":missing})),
        ] {
            let result = execute(name, input);
            assert_eq!(
                result.error_class.as_deref(),
                Some("usage.path_not_found"),
                "{result:?}"
            );
        }
        assert_eq!(
            classify_tool_error("write", "No such file or directory", &BTreeMap::new()),
            "usage.path_not_found"
        );
    }

    #[test]
    fn policy_block_takes_priority_over_untrusted_path_text() {
        let result = execute("read", json!({"file_path":"../Operation not permitted"}));
        assert_eq!(result.error_class.as_deref(), Some("guard.policy_block"));
        assert_eq!(policy_error_class("denied_program"), "guard.policy_block");
    }

    #[test]
    fn hook_veto_uses_the_decision_instead_of_the_message() {
        let metadata = BTreeMap::from([("error_kind".into(), json!("lifecycle_hook_blocked"))]);
        assert_eq!(
            classify_tool_error("write", "Connection refused", &metadata),
            "guard.hook_veto"
        );
    }

    #[test]
    fn unknown_is_the_fallback_for_unrecognized_errors() {
        assert_eq!(process_error(1, "test assertion failed"), "unknown");
        assert_eq!(
            process_error(1, "failed to resolve trait bounds"),
            "unknown"
        );
        assert_eq!(
            execute("absent_tool", json!({})).error_class.as_deref(),
            Some("unknown")
        );
    }

    #[test]
    fn success_has_no_error_class() {
        let result = execute("read", json!({"file_path":"Cargo.toml"}));
        assert!(result.error.is_none(), "{result:?}");
        assert_eq!(result.error_class, None);
        assert!(json!(result).get("error_class").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn toolkit_classifies_only_failed_exit_codes() {
        for (command, expected) in [
            ("printf 'Connection refused'", None),
            (
                "printf 'Connection refused' >&2; exit 1",
                Some("env.network"),
            ),
            ("exit 124", Some("env.timeout")),
            ("exit 127", Some("env.missing_dependency")),
        ] {
            let result = execute("bash", json!({"command":command}));
            assert_eq!(result.error_class.as_deref(), expected, "{result:?}");
            assert_eq!(result.error.is_some(), expected.is_some(), "{result:?}");
        }
    }
}
