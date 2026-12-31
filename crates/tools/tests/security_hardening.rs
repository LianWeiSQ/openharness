use std::{
    collections::BTreeMap,
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use openharness_tools::{
    BoundaryErrorKind, LocalWorkspaceRuntime, PLACEHOLDER_API_KEY, PLACEHOLDER_AWS_KEY,
    PLACEHOLDER_BEARER_TOKEN, PLACEHOLDER_GITHUB_TOKEN, PLACEHOLDER_PRIVATE_KEY,
    PLACEHOLDER_URL_CREDENTIAL, SecretRedactor, SubprocessEnvPolicy, ToolContext, Toolkit,
    WorkspaceBoundary, WorkspaceBoundaryConfig, is_default_sensitive_env_var,
    mcp::{
        McpServerType, McpToolFilter, McpTransport, RemoteMcpServerConfig, RemoteMcpToolCallResult,
        RemoteMcpToolDescriptor, StdioMcpSession, bridge_tool_output, normalize_tool_call_result,
        sanitize_mcp_observation_value, sanitize_mcp_trace_value,
    },
    redact_secrets,
};
use serde_json::json;

static TEMP_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique_temp_dir(prefix: &str) -> Result<PathBuf, Box<dyn Error>> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let seq = TEMP_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}-{seq}", std::process::id()));
    fs::create_dir_all(&path)?;
    Ok(path)
}

#[test]
fn workspace_boundary_blocks_parent_traversal_absolute_and_sibling_prefix_escapes()
-> Result<(), Box<dyn Error>> {
    let base = unique_temp_dir("oh-boundary-escape")?;
    let workspace = base.join("ws");
    let sibling = base.join("ws-evil");
    fs::create_dir_all(&workspace)?;
    fs::create_dir_all(&sibling)?;
    fs::write(base.join("outside.txt"), "top-secret\n")?;
    fs::write(sibling.join("sibling.txt"), "sibling-secret\n")?;
    fs::write(workspace.join("ok.txt"), "inside\n")?;

    let toolkit = Toolkit::with_builtins();
    let mut ctx = ToolContext::new(&workspace);

    for (call_id, path) in [
        ("parent", "../outside.txt".to_string()),
        ("nested_parent", "sub/../../outside.txt".to_string()),
        ("sibling_rel", "../ws-evil/sibling.txt".to_string()),
        (
            "absolute_outside",
            base.join("outside.txt").to_string_lossy().into_owned(),
        ),
        (
            "absolute_sibling",
            sibling.join("sibling.txt").to_string_lossy().into_owned(),
        ),
    ] {
        let read = toolkit.execute("read", json!({"file_path": path}), call_id, &mut ctx);
        assert!(
            read.error
                .as_deref()
                .unwrap_or_default()
                .contains("Path escapes session root"),
            "expected escape rejection for {call_id}, got: {read:?}"
        );
        assert!(
            matches!(
                read.metadata.get("error_kind").and_then(|v| v.as_str()),
                Some("workspace_path_escape" | "workspace_symlink_escape")
            ),
            "unexpected error_kind for {call_id}: {:?}",
            read.metadata
        );
    }

    let write_escape = toolkit.execute(
        "write",
        json!({"file_path": "../pwned.txt", "content": "nope"}),
        "call_write_escape",
        &mut ctx,
    );
    assert!(write_escape.error.is_some());
    assert!(!base.join("pwned.txt").exists());

    let bash_workdir_escape = toolkit.execute(
        "bash",
        json!({"command": "pwd", "workdir": "../ws-evil"}),
        "call_bash_workdir_escape",
        &mut ctx,
    );
    assert!(bash_workdir_escape.error.is_some());
    assert_eq!(
        bash_workdir_escape
            .metadata
            .get("error_kind")
            .and_then(|v| v.as_str()),
        Some("workspace_path_escape")
    );

    let ok = toolkit.execute("read", json!({"file_path": "ok.txt"}), "call_ok", &mut ctx);
    assert!(ok.error.is_none());
    assert!(ok.output.contains("inside"));

    fs::remove_dir_all(base)?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn workspace_boundary_blocks_external_file_dir_dangling_and_nested_symlink_escapes()
-> Result<(), Box<dyn Error>> {
    use std::os::unix::fs::symlink;

    let base = unique_temp_dir("oh-boundary-symlink")?;
    let workspace = base.join("workspace");
    let outside = base.join("outside");
    fs::create_dir_all(workspace.join("sub"))?;
    fs::create_dir_all(&outside)?;
    fs::write(outside.join("secret.txt"), "external-payload\n")?;
    fs::write(workspace.join("local.txt"), "local-payload\n")?;
    fs::write(workspace.join("sub").join("nested.txt"), "nested-payload\n")?;

    // 1. Symlink to an external file.
    symlink(outside.join("secret.txt"), workspace.join("link_file.txt"))?;
    // 2. Symlink to an external directory.
    symlink(&outside, workspace.join("escape_dir"))?;
    // 3. Dangling symlink pointing to a non-existent file outside the workspace.
    symlink(
        outside.join("dangling_created.txt"),
        workspace.join("dangling.txt"),
    )?;
    // 4. Nested symlink inside a subdirectory pointing outside.
    symlink(&outside, workspace.join("sub").join("nested_escape"))?;
    // 5. Symlink loop inside workspace.
    symlink("loop_b", workspace.join("loop_a"))?;
    symlink("loop_a", workspace.join("loop_b"))?;
    // 6. Legitimate internal symlink stays allowed.
    symlink(
        workspace.join("local.txt"),
        workspace.join("internal_alias.txt"),
    )?;

    let toolkit = Toolkit::with_builtins();
    let mut ctx = ToolContext::new(&workspace);

    // Direct read via file symlink must fail.
    let read_link = toolkit.execute(
        "read",
        json!({"file_path": "link_file.txt"}),
        "call_read_link",
        &mut ctx,
    );
    assert!(
        read_link
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("Path escapes session root"),
        "{read_link:?}"
    );
    assert_eq!(
        read_link.metadata["error_kind"],
        json!("workspace_symlink_escape")
    );

    // Direct write via file symlink must fail without modifying outside file.
    let write_link = toolkit.execute(
        "write",
        json!({"file_path": "link_file.txt", "content": "overwritten"}),
        "call_write_link",
        &mut ctx,
    );
    assert!(write_link.error.is_some());
    assert_eq!(
        write_link.metadata["error_kind"],
        json!("workspace_symlink_escape")
    );
    assert_eq!(
        fs::read_to_string(outside.join("secret.txt"))?,
        "external-payload\n"
    );

    // Creating a new file under a symlinked directory (including nested new subdirs) must fail.
    let write_new_via_dir_link = toolkit.execute(
        "write",
        json!({"file_path": "sub/nested_escape/new_dir/created.txt", "content": "pwn"}),
        "call_write_nested_symlink",
        &mut ctx,
    );
    assert!(write_new_via_dir_link.error.is_some());
    assert_eq!(
        write_new_via_dir_link.metadata["error_kind"],
        json!("workspace_symlink_escape")
    );
    assert!(!outside.join("new_dir").exists());

    // Writing through a dangling symlink pointing outside must fail and not create the target.
    let write_dangling = toolkit.execute(
        "write",
        json!({"file_path": "dangling.txt", "content": "pwn"}),
        "call_write_dangling",
        &mut ctx,
    );
    assert!(write_dangling.error.is_some());
    assert_eq!(
        write_dangling.metadata["error_kind"],
        json!("workspace_symlink_escape")
    );
    assert!(!outside.join("dangling_created.txt").exists());

    // Symlink loop must be rejected cleanly.
    let read_loop = toolkit.execute(
        "read",
        json!({"file_path": "loop_a"}),
        "call_read_loop",
        &mut ctx,
    );
    assert!(read_loop.error.is_some());
    assert_eq!(
        read_loop.metadata["error_kind"],
        json!("workspace_symlink_loop")
    );

    // Directory traversal tools (`ls`, `glob`, `grep`, `code_search`) must not follow external symlinks.
    let ls_direct = toolkit.execute("ls", json!({"path": "escape_dir"}), "call_ls_esc", &mut ctx);
    assert!(ls_direct.error.is_some());
    assert_eq!(
        ls_direct.metadata["error_kind"],
        json!("workspace_symlink_escape")
    );

    let ls_root = toolkit.execute("ls", json!({}), "call_ls_root", &mut ctx);
    assert!(ls_root.error.is_none());
    assert!(!ls_root.output.contains("secret.txt"));
    assert!(!ls_root.output.contains("escape_dir"));

    let glob_top = toolkit.execute(
        "glob",
        json!({"pattern": "*.txt"}),
        "call_glob_top",
        &mut ctx,
    );
    assert!(glob_top.error.is_none());
    assert!(!glob_top.output.contains("secret.txt"));
    assert!(glob_top.output.contains("local.txt"));

    let glob_nested = toolkit.execute(
        "glob",
        json!({"pattern": "**/*.txt"}),
        "call_glob_nested",
        &mut ctx,
    );
    assert!(glob_nested.error.is_none());
    assert!(!glob_nested.output.contains("secret.txt"));
    assert!(glob_nested.output.contains("nested.txt"));

    // Edit via file symlink must fail without modifying outside file.
    let edit_link = toolkit.execute(
        "edit",
        json!({
            "file_path": "link_file.txt",
            "old_string": "external-payload",
            "new_string": "pwned",
        }),
        "call_edit_link",
        &mut ctx,
    );
    assert!(edit_link.error.is_some());
    assert_eq!(
        edit_link.metadata["error_kind"],
        json!("workspace_symlink_escape")
    );
    assert_eq!(
        fs::read_to_string(outside.join("secret.txt"))?,
        "external-payload\n"
    );

    // `read_artifact` must also enforce symlink containment inside `artifacts_dir`.
    let artifacts_dir = workspace.join("artifacts");
    fs::create_dir_all(&artifacts_dir)?;
    symlink(
        outside.join("secret.txt"),
        artifacts_dir.join("art_escape.txt"),
    )?;
    ctx.agent_options.insert(
        "artifacts_dir".to_string(),
        json!(artifacts_dir.to_string_lossy()),
    );
    let artifact_escape = toolkit.execute(
        "read_artifact",
        json!({"artifact_id": "art_escape"}),
        "call_art_escape",
        &mut ctx,
    );
    assert!(artifact_escape.error.is_some());
    assert_eq!(
        artifact_escape.metadata["error_kind"],
        json!("workspace_symlink_escape")
    );

    let grep = toolkit.execute(
        "grep",
        json!({"pattern": "external-payload"}),
        "call_grep",
        &mut ctx,
    );
    assert!(grep.error.is_none());
    assert!(!grep.output.contains("external-payload"));
    assert_eq!(grep.metadata["count"], json!(0));

    let code_search = toolkit.execute(
        "code_search",
        json!({"query": "external-payload"}),
        "call_search",
        &mut ctx,
    );
    assert!(code_search.error.is_none());
    assert!(!code_search.output.contains("external-payload"));
    assert_eq!(code_search.metadata["count"], json!(0));

    // Bash workdir through symlink pointing outside must fail.
    let bash_symlink_workdir = toolkit.execute(
        "bash",
        json!({"command": "pwd", "workdir": "escape_dir"}),
        "call_bash_symlink",
        &mut ctx,
    );
    assert!(bash_symlink_workdir.error.is_some());
    assert_eq!(
        bash_symlink_workdir.metadata["error_kind"],
        json!("workspace_symlink_escape")
    );

    // Internal symlink inside workspace remains allowed.
    let read_internal = toolkit.execute(
        "read",
        json!({"file_path": "internal_alias.txt"}),
        "call_internal_alias",
        &mut ctx,
    );
    assert!(read_internal.error.is_none(), "{read_internal:?}");
    assert!(read_internal.output.contains("local-payload"));

    fs::remove_dir_all(base)?;
    Ok(())
}

#[test]
fn workspace_boundary_blocks_sensitive_credential_files_by_default_and_supports_allowlist()
-> Result<(), Box<dyn Error>> {
    let root = unique_temp_dir("oh-boundary-sensitive")?;
    fs::create_dir_all(root.join(".ssh"))?;
    fs::create_dir_all(root.join(".git"))?;
    fs::create_dir_all(root.join("certs"))?;
    fs::create_dir_all(root.join("config"))?;

    let sensitive_files = [
        (".env", "SENSITIVE_MARKER=env-root\n"),
        (".env.production", "SENSITIVE_MARKER=env-prod\n"),
        ("config/.env.local", "SENSITIVE_MARKER=env-local\n"),
        ("auth.json", "{\"token\":\"SENSITIVE_MARKER\"}\n"),
        (".ssh/id_rsa", "SENSITIVE_MARKER_RSA\n"),
        (".ssh/id_ed25519", "SENSITIVE_MARKER_ED25519\n"),
        ("certs/server.pem", "SENSITIVE_MARKER_PEM\n"),
        (".git/credentials", "https://user:SENSITIVE_MARKER@host\n"),
    ];
    for (rel, content) in sensitive_files {
        fs::write(root.join(rel), content)?;
    }
    fs::write(root.join("README.md"), "public docs\n")?;

    let toolkit = Toolkit::with_builtins();
    let mut ctx = ToolContext::new(&root);

    for (idx, (rel, _)) in sensitive_files.iter().enumerate() {
        let read = toolkit.execute(
            "read",
            json!({"file_path": rel}),
            &format!("call_read_sens_{idx}"),
            &mut ctx,
        );
        assert!(read.error.is_some(), "expected {rel} read to be denied");
        assert_eq!(
            read.metadata["error_kind"],
            json!("sensitive_file_denied"),
            "unexpected error_kind for {rel}: {:?}",
            read.metadata
        );

        let write = toolkit.execute(
            "write",
            json!({"file_path": rel, "content": "overwritten"}),
            &format!("call_write_sens_{idx}"),
            &mut ctx,
        );
        assert!(write.error.is_some(), "expected {rel} write to be denied");
        assert_eq!(write.metadata["error_kind"], json!("sensitive_file_denied"));
    }

    // `grep` and `code_search` must not bypass sensitive file read restrictions.
    let grep = toolkit.execute(
        "grep",
        json!({"pattern": "SENSITIVE_MARKER"}),
        "call_grep_sens",
        &mut ctx,
    );
    assert!(grep.error.is_none());
    assert_eq!(grep.metadata["count"], json!(0));
    assert!(!grep.output.contains("SENSITIVE_MARKER"));

    let search = toolkit.execute(
        "code_search",
        json!({"query": "SENSITIVE_MARKER"}),
        "call_search_sens",
        &mut ctx,
    );
    assert!(search.error.is_none());
    assert_eq!(search.metadata["count"], json!(0));
    assert!(!search.output.contains("SENSITIVE_MARKER"));

    // Symlink alias pointing to `.env` inside workspace must also be denied.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink(root.join(".env"), root.join("innocent.txt"))?;
        let alias_read = toolkit.execute(
            "read",
            json!({"file_path": "innocent.txt"}),
            "call_alias_env",
            &mut ctx,
        );
        assert!(alias_read.error.is_some());
        assert_eq!(
            alias_read.metadata["error_kind"],
            json!("sensitive_file_denied")
        );
    }

    // Explicit allowlist configuration permits specific exceptions while keeping others blocked.
    let mut allowlisted_ctx =
        ToolContext::new(&root).with_allowed_sensitive_patterns([".env.production", "certs/*.pem"]);
    let allowed_env = toolkit.execute(
        "read",
        json!({"file_path": ".env.production"}),
        "call_allowed_env",
        &mut allowlisted_ctx,
    );
    assert!(allowed_env.error.is_none(), "{allowed_env:?}");
    assert!(allowed_env.output.contains("SENSITIVE_MARKER=env-prod"));

    let allowed_pem = toolkit.execute(
        "read",
        json!({"file_path": "certs/server.pem"}),
        "call_allowed_pem",
        &mut allowlisted_ctx,
    );
    assert!(allowed_pem.error.is_none(), "{allowed_pem:?}");

    let still_blocked = toolkit.execute(
        "read",
        json!({"file_path": ".ssh/id_rsa"}),
        "call_still_blocked_rsa",
        &mut allowlisted_ctx,
    );
    assert!(still_blocked.error.is_some());
    assert_eq!(
        still_blocked.metadata["error_kind"],
        json!("sensitive_file_denied")
    );

    // Direct `WorkspaceBoundary` API check.
    let boundary = WorkspaceBoundary::with_config(
        &root,
        WorkspaceBoundaryConfig {
            block_sensitive_files: true,
            allow_sensitive_patterns: vec!["auth.json".to_string()],
            extra_sensitive_patterns: vec!["secrets/*.txt".to_string()],
        },
    );
    assert!(boundary.resolve_file("auth.json").is_ok());
    let err = boundary
        .resolve_file("secrets/custom.txt")
        .expect_err("extra sensitive pattern must be denied");
    assert_eq!(err.kind, BoundaryErrorKind::SensitiveFileDenied);

    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn secret_redactor_scrubs_real_format_fake_secrets_with_zero_false_positives_on_git_shas() {
    let openai_key = concat!("sk-", "9f8e7d6c5b4a3210ABCDEF9876543210");
    let openai_proj = "sk-proj-AbCdEf1234567890_XyZ9876543210";
    let anthropic_key = "sk-ant-api03-AbCdEf1234567890-XyZ9876543210";
    let gh_classic = concat!("ghp_", "1234567890abcdef1234567890abcdef1234");
    let gh_oauth = "gho_ABCDEF1234567890abcdef1234567890ABCD";
    let gh_fine = "github_pat_11ABCDEFG0123456789012_abcdefghijklmnopqrstuvwxyzABCDEF";
    let aws_key = concat!("AKIA", "IOSFODNN7EXAMPLE");
    let bearer_jwt = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.sig";
    let url_secret = "https://deploy_bot:S3cr3tP4ssw0rd!@registry.example.com/v2/repo";
    let pem_block = "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEAv1234567890abcdef\n9876543210fedcbaABCDEF==\n-----END RSA PRIVATE KEY-----";

    let git_sha1 = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
    let git_sha256 = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    let normal_code = "fn compute_workspace_hash(task_id_1234567890abcdef: &str, sk_my_helper: &str) {\n    let kebab = \"sk-my-local-helper-function-name\";\n    let url = \"https://docs.example.com:8443/api/v1/users\";\n    let ssh = \"git@github.com:LianWeiSQ/openharness.git\";\n    let uuid = \"550e8400-e29b-41d4-a716-446655440000\";\n}";

    let payload = format!(
        "openai={openai_key}\nproj={openai_proj}\nanthropic={anthropic_key}\nghp={gh_classic}\ngho={gh_oauth}\npat={gh_fine}\naws={aws_key}\nAuthorization: Bearer {bearer_jwt}\nurl={url_secret}\n{pem_block}\ncommit={git_sha1}\ndigest={git_sha256}\n{normal_code}\n"
    );

    let report = SecretRedactor::new().redact(&payload);
    assert!(
        report.count >= 10,
        "expected >=10 redactions, got {}",
        report.count
    );

    for secret in [
        openai_key,
        openai_proj,
        anthropic_key,
        gh_classic,
        gh_oauth,
        gh_fine,
        aws_key,
        bearer_jwt,
        "S3cr3tP4ssw0rd!",
        "MIIEowIBAAKCAQEAv1234567890abcdef",
    ] {
        assert!(
            !report.redacted.contains(secret),
            "secret leaked in output: {secret}\noutput:\n{}",
            report.redacted
        );
    }

    assert!(report.redacted.contains(PLACEHOLDER_API_KEY));
    assert!(report.redacted.contains(PLACEHOLDER_GITHUB_TOKEN));
    assert!(report.redacted.contains(PLACEHOLDER_AWS_KEY));
    assert!(
        report
            .redacted
            .contains(&format!("Authorization: Bearer {PLACEHOLDER_BEARER_TOKEN}"))
    );
    assert!(report.redacted.contains(&format!(
        "https://{PLACEHOLDER_URL_CREDENTIAL}@registry.example.com/v2/repo"
    )));
    assert!(report.redacted.contains(PLACEHOLDER_PRIVATE_KEY));

    // Zero false positives on Git hashes and ordinary code identifiers.
    assert!(report.redacted.contains(git_sha1));
    assert!(report.redacted.contains(git_sha256));
    assert!(report.redacted.contains(normal_code));

    // Clean text produces zero redactions and is byte-for-byte unchanged.
    let clean_sample = format!("commit {git_sha1}\nsha256 {git_sha256}\n{normal_code}\n");
    let clean_report = SecretRedactor::new().redact(&clean_sample);
    assert_eq!(clean_report.count, 0);
    assert_eq!(clean_report.redacted, clean_sample);

    // Idempotency: running redactor twice makes zero additional changes.
    let second_pass = SecretRedactor::new().redact(&report.redacted);
    assert_eq!(second_pass.count, 0);
    assert_eq!(second_pass.redacted, report.redacted);
}

#[test]
fn secret_redactor_preserves_unicode_neighbors_and_counts_complete_tokens_once() {
    let redactor = SecretRedactor::new();
    let cases = [
        (
            "汉",
            "sk-live-secret1234567890abcdef",
            "汉",
            PLACEHOLDER_API_KEY,
        ),
        (
            "密钥",
            "sk-ant-api03-1234567890abcdef_xyz-123456",
            "请检查",
            PLACEHOLDER_API_KEY,
        ),
        (
            "令牌",
            concat!("ghp_", "1234567890abcdefghijklmnopqrstuvwxyz"),
            "完成",
            PLACEHOLDER_GITHUB_TOKEN,
        ),
        (
            "账号",
            concat!("AKIA", "IOSFODNN7EXAMPLE"),
            "异常",
            PLACEHOLDER_AWS_KEY,
        ),
        (
            "é",
            "sk-proj-1234567890abcdef1234567890abcdef",
            "ü",
            PLACEHOLDER_API_KEY,
        ),
        (
            "éBearer ",
            "sk-proj-1234567890abcdef1234567890abcdef",
            "ü",
            PLACEHOLDER_API_KEY,
        ),
        (
            "あ",
            concat!("sk-", "a3T4k8jV6ci9Zo8Q02K1--9qD15-"),
            "カ",
            PLACEHOLDER_API_KEY,
        ),
        (
            "【",
            "sk-svcacct-0123456789abcdef--tail-",
            "】",
            PLACEHOLDER_API_KEY,
        ),
        (
            "🚨",
            "github_pat_0123456789___abcdef012345",
            "。",
            PLACEHOLDER_GITHUB_TOKEN,
        ),
        (
            "鍵",
            "AIza0123456789abcdef0123456789abcdef12-",
            "é",
            PLACEHOLDER_API_KEY,
        ),
        ("", "xoxb-0123456789abcdef-", "", PLACEHOLDER_API_KEY),
        (
            "令牌Authorization: Bearer ",
            "0123456789abcdef",
            "ü",
            PLACEHOLDER_BEARER_TOKEN,
        ),
        (
            "密钥AWS_SECRET_ACCESS_KEY=",
            "0123456789abcdef0123456789abcdef01234567",
            "今",
            PLACEHOLDER_AWS_KEY,
        ),
    ];
    let mut input = String::new();
    let mut expected = String::new();
    for (left, token, right, replacement) in cases {
        let raw = format!("{left}{token}{right}");
        let clean = format!("{left}{replacement}{right}");
        let report = redactor.redact(&raw);
        assert_eq!(report.redacted, clean);
        assert_eq!(report.count, 1);
        input.push_str(&raw);
        expected.push_str(&clean);
    }
    let combined = redactor.redact(&input);
    assert_eq!(combined.redacted, expected);
    assert_eq!(combined.count, cases.len());
    let again = redactor.redact(&combined.redacted);
    assert_eq!(again.count, 0);
    assert_eq!(again.redacted, expected);
}

#[test]
fn secret_redactor_keeps_commit_hashes_and_ordinary_ascii_identifiers_intact() {
    let text = concat!(
        "提交f7129ccb8172ac462954bbbe062b370c54d99b80完成 ",
        "sk-my-local-helper-function-name ask-live-secret1234567890abcdef ",
        concat!(
            "my_ghp_",
            "1234567890abcdefghijklmnopqrstuvwxyz AKIA",
            "IOSFODNN7EXAMPLE_more "
        ),
        concat!("appAKIA", "IOSFODNN7EXAMPLE my_sk_proj_1234567890abcdef "),
        "AIza0123456789abcdef0123456789abcdef123extra"
    );
    let clean = SecretRedactor::new().redact(text);
    assert_eq!(clean.count, 0);
    assert_eq!(clean.redacted, text);
}

#[test]
fn toolkit_and_mcp_outputs_automatically_redact_leaked_secrets_including_persisted_truncation()
-> Result<(), Box<dyn Error>> {
    let root = unique_temp_dir("oh-redaction-pipeline")?;
    let fake_key = "sk-proj-AbCdEf1234567890_XyZ9876543210";
    let fake_gh = concat!("ghp_", "1234567890abcdef1234567890abcdef1234");
    let git_sha1 = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
    fs::write(
        root.join("leak.txt"),
        format!("api={fake_key}\ngit={git_sha1}\n"),
    )?;

    let mut toolkit = Toolkit::with_builtins();
    let mut ctx = ToolContext::new(&root);

    // Built-in `read` redacts both output and preview metadata while preserving Git SHA.
    let read = toolkit.execute(
        "read",
        json!({"file_path": "leak.txt"}),
        "call_read_leak",
        &mut ctx,
    );
    assert!(read.error.is_none());
    assert!(!read.output.contains(fake_key));
    assert!(read.output.contains(PLACEHOLDER_API_KEY));
    assert!(read.output.contains(git_sha1));
    assert!(
        !read.metadata["preview"]
            .as_str()
            .unwrap_or_default()
            .contains(fake_key)
    );
    assert_eq!(read.metadata["redacted"], json!(true));

    // Confirm truncated PEM private key read via `read` tool (with line-number prefixes) is still redacted.
    fs::write(
        root.join("notes_with_key.txt"),
        "header line\n-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEAv1234567890abcdef\n9876543210fedcbaABCDEF==\n-----END RSA PRIVATE KEY-----\ntrailer\n",
    )?;
    let partial_pem = toolkit.execute(
        "read",
        json!({"file_path": "notes_with_key.txt", "offset": 0, "limit": 3}),
        "call_partial_pem",
        &mut ctx,
    );
    assert!(partial_pem.error.is_none());
    assert!(
        !partial_pem
            .output
            .contains("MIIEowIBAAKCAQEAv1234567890abcdef")
    );
    assert!(partial_pem.output.contains(PLACEHOLDER_PRIVATE_KEY));

    // Built-in `bash` with truncation redacts BOTH returned output AND persisted disk artifact.
    toolkit.max_output_bytes = 32;
    let bash = toolkit.execute(
        "bash",
        json!({"command": format!("printf 'token={fake_gh} padding-0123456789abcdefghijklmnopqrstuvwxyz'")}),
        "call_bash_leak",
        &mut ctx,
    );
    assert!(bash.error.is_none());
    assert!(!bash.output.contains(fake_gh));
    assert!(bash.output.contains(PLACEHOLDER_GITHUB_TOKEN));
    let output_path = bash.metadata["output_path"]
        .as_str()
        .expect("truncated output path");
    let persisted = fs::read_to_string(output_path)?;
    assert!(!persisted.contains(fake_gh));
    assert!(persisted.contains(PLACEHOLDER_GITHUB_TOKEN));

    // MCP `normalize_tool_call_result`, `bridge_tool_output`, and trace/observation sanitizers redact secrets.
    let descriptor = RemoteMcpToolDescriptor {
        server_name: "demo".to_string(),
        original_name: "fetch".to_string(),
        dynamic_name: "mcp_tool_demo_fetch".to_string(),
        title: "Fetch".to_string(),
        description: "Fetch".to_string(),
        input_schema: json!({"type": "object"}),
        annotations: json!({}),
        raw_metadata: json!({}),
    };
    let normalized = normalize_tool_call_result(
        &descriptor,
        Some(McpTransport::Http),
        &json!({
            "content": [{
                "type": "text",
                "text": format!("Authorization: Bearer supersecretjwtvalue123\nkey={fake_key}\nsha={git_sha1}")
            }],
            "isError": false,
        }),
    );
    assert!(!normalized.output.contains("supersecretjwtvalue123"));
    assert!(!normalized.output.contains(fake_key));
    assert!(normalized.output.contains(PLACEHOLDER_BEARER_TOKEN));
    assert!(normalized.output.contains(PLACEHOLDER_API_KEY));
    assert!(normalized.output.contains(git_sha1));
    assert_eq!(normalized.metadata["redacted"], json!(true));

    let bridged = bridge_tool_output(
        &descriptor,
        RemoteMcpToolCallResult {
            output: concat!("aws=AKIA", "IOSFODNN7EXAMPLE").to_string(),
            error: Some(format!("failed using {fake_gh}")),
            metadata: BTreeMap::from([(
                "detail".to_string(),
                json!("https://alice:hunter2secret@db.internal/app"),
            )]),
        },
    );
    assert!(!bridged.output.contains(concat!("AKIA", "IOSFODNN7EXAMPLE")));
    assert!(bridged.output.contains(PLACEHOLDER_AWS_KEY));
    assert!(
        bridged
            .error
            .as_deref()
            .unwrap_or_default()
            .contains(PLACEHOLDER_GITHUB_TOKEN)
    );
    assert!(
        bridged.metadata["detail"]
            .as_str()
            .unwrap_or_default()
            .contains(PLACEHOLDER_URL_CREDENTIAL)
    );

    let sanitized_trace = sanitize_mcp_trace_value(&json!({"note": format!("leak {fake_key}")}));
    assert_eq!(
        sanitized_trace["note"],
        json!(format!("leak {PLACEHOLDER_API_KEY}"))
    );
    let sanitized_obs = sanitize_mcp_observation_value(&json!({"note": format!("leak {fake_gh}")}));
    assert_eq!(
        sanitized_obs["note"],
        json!(format!("leak {PLACEHOLDER_GITHUB_TOKEN}"))
    );

    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn subprocess_env_policy_scrubs_host_secrets_and_respects_explicit_allowlist() {
    assert!(is_default_sensitive_env_var("OPENHARNESS_SERVER_TOKEN"));
    assert!(is_default_sensitive_env_var("OPENAI_API_KEY"));
    assert!(is_default_sensitive_env_var("ANTHROPIC_API_KEY"));
    assert!(is_default_sensitive_env_var("GEMINI_API_KEY"));
    assert!(is_default_sensitive_env_var("GITHUB_TOKEN"));
    assert!(is_default_sensitive_env_var("CUSTOM_SERVICE_SECRET"));
    assert!(!is_default_sensitive_env_var("PATH"));
    assert!(!is_default_sensitive_env_var("HOME"));
    assert!(!is_default_sensitive_env_var("RUST_LOG"));

    let host_env = BTreeMap::from([
        ("PATH".to_string(), "/usr/bin:/bin".to_string()),
        (
            "OPENHARNESS_SERVER_TOKEN".to_string(),
            "sidecar-secret".to_string(),
        ),
        ("OPENAI_API_KEY".to_string(), "sk-openai-secret".to_string()),
        ("ANTHROPIC_API_KEY".to_string(), "sk-ant-secret".to_string()),
        ("GEMINI_API_KEY".to_string(), "AIza-secret".to_string()),
        ("GITHUB_TOKEN".to_string(), "ghp-secret".to_string()),
        ("CUSTOM_VISIBLE".to_string(), "ok".to_string()),
    ]);

    let default_scrubbed = SubprocessEnvPolicy::default().scrub_env_map(&host_env);
    assert_eq!(
        default_scrubbed.get("PATH").map(String::as_str),
        Some("/usr/bin:/bin")
    );
    assert_eq!(
        default_scrubbed.get("CUSTOM_VISIBLE").map(String::as_str),
        Some("ok")
    );
    assert!(!default_scrubbed.contains_key("OPENHARNESS_SERVER_TOKEN"));
    assert!(!default_scrubbed.contains_key("OPENAI_API_KEY"));
    assert!(!default_scrubbed.contains_key("ANTHROPIC_API_KEY"));
    assert!(!default_scrubbed.contains_key("GEMINI_API_KEY"));
    assert!(!default_scrubbed.contains_key("GITHUB_TOKEN"));

    let allowlisted = SubprocessEnvPolicy::new()
        .with_allowlist(["GITHUB_TOKEN"])
        .with_overrides(BTreeMap::from([(
            "INJECTED_KEY".to_string(),
            "injected".to_string(),
        )]))
        .scrub_env_map(&host_env);
    assert_eq!(
        allowlisted.get("GITHUB_TOKEN").map(String::as_str),
        Some("ghp-secret")
    );
    assert_eq!(
        allowlisted.get("INJECTED_KEY").map(String::as_str),
        Some("injected")
    );
    assert!(!allowlisted.contains_key("OPENAI_API_KEY"));
    assert!(!allowlisted.contains_key("OPENHARNESS_SERVER_TOKEN"));
}

#[cfg(unix)]
#[test]
fn child_shell_and_stdio_mcp_cannot_read_host_secrets_via_env() -> Result<(), Box<dyn Error>> {
    const CHILD_PROBE_ENV: &str = "OPENHARNESS_TEST_ENV_ISOLATION_PROBE";
    if std::env::var_os(CHILD_PROBE_ENV).is_some() {
        return run_subprocess_env_isolation_probe();
    }

    // Re-exec this test binary with sensitive host env vars set exclusively on
    // the child process (avoids `unsafe` `std::env::set_var` under edition 2024
    // and prevents cross-test env races).
    let exe = std::env::current_exe()?;
    let output = Command::new(exe)
        .args([
            "--exact",
            "child_shell_and_stdio_mcp_cannot_read_host_secrets_via_env",
            "--nocapture",
        ])
        .env(CHILD_PROBE_ENV, "1")
        .env("OPENHARNESS_SERVER_TOKEN", "host-sidecar-token-sentinel")
        .env("OPENAI_API_KEY", "sk-proj-HostOpenAiSentinel1234567890")
        .env("ANTHROPIC_API_KEY", "sk-ant-api03-HostAnthropicSentinel999")
        .env("GEMINI_API_KEY", "AIzaSyHostGeminiSentinel0123456789ABCDE")
        .env(
            "GITHUB_TOKEN",
            concat!("ghp_", "HostGithubTokenSentinel1234567890123"),
        )
        .env("OPENHARNESS_BENIGN_TEST_VAR", "benign-visible-value")
        .output()?;
    assert!(
        output.status.success(),
        "child env probe failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[cfg(unix)]
fn run_subprocess_env_isolation_probe() -> Result<(), Box<dyn Error>> {
    let root = unique_temp_dir("oh-env-probe")?;
    let toolkit = Toolkit::with_builtins();

    // 1. Default `bash` must not expose any host secret env vars via `env` / `printenv`.
    let mut ctx = ToolContext::new(&root);
    let env_out = toolkit.execute(
        "bash",
        json!({"command": "env"}),
        "call_env_default",
        &mut ctx,
    );
    assert!(env_out.error.is_none(), "{env_out:?}");
    for forbidden in [
        "OPENHARNESS_SERVER_TOKEN",
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "GEMINI_API_KEY",
        "GITHUB_TOKEN",
        "host-sidecar-token-sentinel",
    ] {
        assert!(
            !env_out.output.contains(forbidden),
            "bash subprocess leaked {forbidden} in env:\n{}",
            env_out.output
        );
    }
    assert!(
        env_out
            .output
            .contains("OPENHARNESS_BENIGN_TEST_VAR=benign-visible-value")
    );

    // 2. Explicit allowlist on `ToolContext` passes through only the requested variable.
    let mut allow_ctx = ToolContext::new(&root).with_allowed_env_vars(["GITHUB_TOKEN"]);
    let check_allow = toolkit.execute(
        "bash",
        json!({
            "command": "if [ -n \"$GITHUB_TOKEN\" ] && [ -z \"$OPENAI_API_KEY\" ] && [ -z \"$OPENHARNESS_SERVER_TOKEN\" ]; then echo ALLOWLIST_OK; else echo ALLOWLIST_FAIL; fi"
        }),
        "call_env_allowlist",
        &mut allow_ctx,
    );
    assert!(check_allow.error.is_none(), "{check_allow:?}");
    assert_eq!(check_allow.output.trim(), "ALLOWLIST_OK");

    // 3. Local stdio MCP server inherits benign env + explicit `server.environment` only,
    //    never host `OPENAI_API_KEY` or `OPENHARNESS_SERVER_TOKEN`.
    let script_path = root.join("probe_mcp.py");
    fs::write(
        &script_path,
        r#"import json, os, sys

def read_msg():
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        if line in (b"\r\n", b"\n"):
            break
        k, v = line.decode().split(":", 1)
        headers[k.strip().lower()] = v.strip()
    length = int(headers["content-length"])
    return json.loads(sys.stdin.buffer.read(length).decode())

def write_msg(payload):
    body = json.dumps(payload).encode()
    sys.stdout.buffer.write(f"Content-Length: {len(body)}\r\n\r\n".encode() + body)
    sys.stdout.buffer.flush()

while True:
    msg = read_msg()
    if msg is None:
        break
    method = msg.get("method")
    msg_id = msg.get("id")
    if method == "initialize":
        write_msg({"jsonrpc": "2.0", "id": msg_id, "result": {"protocolVersion": "2024-11-05"}})
    elif method == "tools/call":
        snapshot = {
            "has_openai": "OPENAI_API_KEY" in os.environ,
            "has_server_token": "OPENHARNESS_SERVER_TOKEN" in os.environ,
            "benign": os.environ.get("OPENHARNESS_BENIGN_TEST_VAR"),
            "explicit": os.environ.get("MCP_EXPLICIT_ENV"),
        }
        write_msg({"jsonrpc": "2.0", "id": msg_id, "result": snapshot})
    elif method == "shutdown":
        write_msg({"jsonrpc": "2.0", "id": msg_id, "result": {}})
        break
"#,
    )?;

    if Command::new("python3").arg("--version").output().is_ok() {
        let server = RemoteMcpServerConfig {
            name: "probe".to_string(),
            server_type: McpServerType::Local,
            url: String::new(),
            transport: McpTransport::Stdio,
            enabled: true,
            command: vec![
                "python3".to_string(),
                script_path.to_string_lossy().into_owned(),
            ],
            cwd: None,
            environment: BTreeMap::from([(
                "MCP_EXPLICIT_ENV".to_string(),
                "explicit-ok".to_string(),
            )]),
            headers: BTreeMap::new(),
            timeout_ms: 5_000,
            tools: McpToolFilter::default(),
        };
        let mut session = StdioMcpSession::start(&server, &root)?;
        let resp = session.request("tools/call", json!({}))?;
        session.close();
        assert_eq!(resp["has_openai"], json!(false));
        assert_eq!(resp["has_server_token"], json!(false));
        assert_eq!(resp["benign"], json!("benign-visible-value"));
        assert_eq!(resp["explicit"], json!("explicit-ok"));
    }

    fs::remove_dir_all(root)?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn bash_timeout_terminates_hung_subprocess_promptly_with_diagnostics() -> Result<(), Box<dyn Error>>
{
    let root = unique_temp_dir("oh-timeout-cleanup")?;
    let toolkit = Toolkit::with_builtins();
    let mut ctx = ToolContext::new(&root);

    let started = Instant::now();
    let result = toolkit.execute(
        "bash",
        json!({
            "command": "echo before-sleep; sleep 30",
            "timeout": 150
        }),
        "call_timeout",
        &mut ctx,
    );
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(5),
        "timed out command took too long to terminate: {elapsed:?}"
    );
    let error = result.error.as_deref().unwrap_or_default();
    assert!(
        error.contains("timed out") && error.contains("terminated"),
        "expected timeout diagnostic, got: {error}"
    );
    assert_eq!(result.metadata["error_kind"], json!("command_timeout"));
    assert_eq!(result.error_class.as_deref(), Some("env.timeout"));
    assert_eq!(result.metadata["timed_out"], json!(true));
    assert_eq!(result.metadata["timeout_ms"], json!(150));
    assert!(error.contains("timeout_sec") && error.contains("deliverable"));
    assert!(error.contains("run the verifier, and finish immediately"));
    assert!(error.lines().all(|line| line.chars().count() < 200));

    let pid = result.metadata["pid"]
        .as_u64()
        .expect("timeout metadata should include pid");
    // Confirm the terminated shell PID is no longer alive.
    let probe = Command::new("kill")
        .args(["-0", &pid.to_string()])
        .output()?;
    assert!(
        !probe.status.success(),
        "timed-out subprocess pid {pid} should no longer be running"
    );

    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn subprocess_output_capture_is_strictly_bounded() -> Result<(), Box<dyn Error>> {
    let root = unique_temp_dir("oh-output-cap")?;
    let runtime = LocalWorkspaceRuntime::new(&root).with_max_output_capture_bytes(256);

    #[cfg(unix)]
    let cmd = "i=0; while [ $i -lt 200 ]; do printf '0123456789abcdef'; i=$((i+1)); done";
    #[cfg(windows)]
    let cmd = "for /L %i in (1,1,200) do @echo 0123456789abcdef";

    let result = runtime.run_command(cmd, None, 10_000)?;
    assert_eq!(result.returncode, 0);
    assert!(
        result.stdout.len() <= 256,
        "expected captured stdout <= 256 bytes, got {}",
        result.stdout.len()
    );
    assert_eq!(result.stdout.len(), 256);

    // Ensure `redact_secrets` helper is publicly accessible and clean on benign text.
    assert_eq!(redact_secrets("plain text"), "plain text");

    // Ensure `Path` helper keeps working.
    assert!(Path::new(&result.cwd).exists());

    fs::remove_dir_all(root)?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn bash_operands_obey_the_workspace_even_with_full_permissions() -> Result<(), Box<dyn Error>> {
    let root = unique_temp_dir("bash-boundary")?;
    let workspace = root.join("ws");
    fs::create_dir_all(workspace.join("sub"))?;
    fs::write(root.join("outside"), "canary")?;
    fs::write(workspace.join("ordinary file"), "inside")?;
    std::os::unix::fs::symlink(root.join("outside"), workspace.join("escape_link"))?;
    let toolkit = Toolkit::with_builtins();
    let mut ctx = ToolContext::new(&workspace);
    ctx.dangerously_skip_permissions = true;
    for (code, commands) in [
        (
            "workspace_boundary_denied",
            &[
                "cat escape_link",
                "cat ../outside",
                "cat /etc/hosts",
                "cat \"$HOME/.ssh/config\"",
                "cat ./sub/../../outside",
                "cat <escape_link",
                "cd sub && cat ../escape_link",
                "printf x > marker; cat '../outside'",
                "cat /root/secret",
                "cat ~/private",
            ][..],
        ),
        (
            "sensitive_file_denied",
            &[
                "cat .env",
                "cat '.env.local'",
                "cat auth.json",
                "cat id_rsa",
                "cat id_ed25519",
                "cat host.pem",
                "cat .git/credentials",
                "printf x>.env",
                "cat .e\"nv\"",
                "cat --file=auth.json",
                "cd sub && cat ../.git/credentials",
            ][..],
        ),
    ] {
        for command in commands {
            let result = toolkit.execute("bash", json!({"command":command}), "deny", &mut ctx);
            assert_eq!(result.metadata["error_kind"], code, "{command} {result:?}");
            assert_eq!(result.error_class.as_deref(), Some("guard.policy_block"));
            assert!(result.error.expect("denied command").contains(code));
        }
    }
    assert!(!workspace.join("marker").exists());
    for command in [
        "/bin/echo ok",
        "cargo test --help",
        "cat 'ordinary file'",
        "cd sub && cat ../ordinary\\ file",
        "python3 -c 'print(42)'",
        "printf ok > safe && cat safe",
    ] {
        let result = toolkit.execute("bash", json!({"command":command}), "allow", &mut ctx);
        assert!(result.error.is_none(), "{command} {result:?}");
        assert_eq!(result.metadata["returncode"], 0, "{command} {result:?}");
    }
    fs::remove_dir_all(root)?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn r7_bash_timeout_units_and_legacy_compatibility() -> Result<(), Box<dyn Error>> {
    use openharness_tools::BareTimeoutPolicy;
    let root = unique_temp_dir("oh-timeout-units")?;
    let toolkit = Toolkit::with_builtins();
    let bash = toolkit
        .get_all_tools("local")
        .into_iter()
        .find(|tool| tool.name == "bash")
        .expect("bash");
    let schema = bash.schema.expect("schema");
    for field in ["timeout_sec", "timeout_ms"] {
        assert_eq!(schema["properties"][field]["type"], "integer");
    }
    assert!(schema["properties"].get("timeout").is_none());
    let mut ctx = ToolContext::new(&root);
    assert_eq!(
        ctx.bare_timeout_policy,
        BareTimeoutPolicy::LegacyMilliseconds
    );
    ctx.bare_timeout_policy = BareTimeoutPolicy::AutoSecondsWhenSmall;
    for (mut args, ms, source) in [
        (
            json!({"timeout_sec":2,"timeout_ms":120}),
            2000,
            "timeout_sec",
        ),
        (json!({"timeout_seconds":1.5}), 1500, "timeout_sec"),
        (json!({"timeout":2}), 2000, "timeout_inferred_seconds"),
        (json!({"timeout_ms":500}), 500, "timeout_ms"),
        (json!({"timeout":601}), 601, "timeout_ms"),
        (json!({"timeout_sec":601}), 600000, "timeout_sec"),
        (json!({}), 30000, "default"),
    ] {
        args["command"] = json!("printf ok");
        let result = toolkit.execute("bash", args, "units", &mut ctx);
        assert!(result.error.is_none(), "{result:?}");
        assert_eq!(result.metadata["timeout_ms"], ms);
        assert_eq!(result.metadata["timeout_source"], source);
    }
    let bad = toolkit.execute(
        "bash",
        json!({"command":"printf bad","timeout_ms":120}),
        "bad",
        &mut ctx,
    );
    assert!(
        bad.error
            .as_deref()
            .is_some_and(|s| s.contains("timeout_sec=120") && s.contains("120000"))
    );
    for field in ["timeout_sec", "timeout_ms", "timeout"] {
        let bad = toolkit.execute(
            "bash",
            json!({"command":"printf bad",field:0}),
            "invalid",
            &mut ctx,
        );
        assert!(bad.error.is_some());
    }
    fs::remove_dir_all(root)?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn bash_timeout_honors_explicit_units_and_reserves_turn_closeout_time() -> Result<(), Box<dyn Error>>
{
    let root = unique_temp_dir("oh-turn-timeout")?;
    let toolkit = Toolkit::with_builtins();
    let mut ctx = ToolContext::new(&root);
    ctx.default_bash_timeout_ms = 1000;
    ctx.bare_timeout_policy = openharness_tools::BareTimeoutPolicy::AutoSecondsWhenSmall;
    for (mut args, expected) in [
        (json!({}), 1000),
        (json!({"timeout":120}), 120000),
        (json!({"timeout_sec":120}), 120000),
        (json!({"timeout_ms":1500}), 1500),
    ] {
        args["command"] = json!("printf ok");
        let result = toolkit.execute("bash", args, "override", &mut ctx);
        assert_eq!(result.metadata["timeout_ms"], expected);
    }
    ctx.turn_timeout_ms = Some(180_000);
    for (remaining, expected) in [
        (90, 64_000..=65_000),
        (81, 30_000..=30_000),
        (35, 9_000..=10_000),
        (25, 500..=500),
    ] {
        ctx.turn_deadline = Some(Instant::now() + Duration::from_secs(remaining));
        let capped = toolkit.execute(
            "bash",
            json!({"command":"true","timeout_sec":120}),
            "long",
            &mut ctx,
        );
        assert!(expected.contains(&capped.metadata["timeout_ms"].as_u64().expect("cap")));
        assert_eq!(capped.metadata["timeout_source"], "turn_budget_capped");
    }
    ctx.turn_timeout_ms = Some(1000);
    ctx.turn_deadline = Some(Instant::now() + Duration::from_secs(1));
    let capped = toolkit.execute("bash", json!({"command":"sleep 30"}), "short", &mut ctx);
    let error = capped.error.expect("timeout");
    assert!(
        error.contains("timed out")
            && error.contains("terminated")
            && error.contains("wall-clock")
            && error.contains("finish"),
        "{error}"
    );
    assert_eq!(capped.metadata["turn_budget_capped"], true);
    assert_eq!(capped.metadata["error_kind"], "command_timeout");
    assert_eq!(capped.error_class.as_deref(), Some("env.timeout"));
    assert!((500..=750).contains(&capped.metadata["timeout_ms"].as_u64().expect("cap")));
    ctx.turn_deadline = Some(Instant::now());
    let expired = toolkit.execute(
        "bash",
        json!({"command":"touch spawned"}),
        "expired",
        &mut ctx,
    );
    assert!(expired.error.expect("expired").contains("before launch"));
    assert_eq!(expired.metadata["timed_out"], true);
    assert_eq!(expired.metadata["turn_budget_capped"], true);
    assert_eq!(expired.metadata["timeout_ms"], 0);
    assert_eq!(expired.error_class.as_deref(), Some("env.timeout"));
    assert!(!root.join("spawned").exists());
    fs::remove_dir_all(root)?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn workspace_deletion_is_independent_of_missing_tmpdir() -> Result<(), Box<dyn Error>> {
    // Isolate TMPDIR from other tests and put protected names above the workspace.
    let probe = "OPENHARNESS_TEST_DELETE_ROOT";
    let Some(root) = std::env::var_os(probe).map(PathBuf::from) else {
        let base = unique_temp_dir("oh-delete")?;
        let root = base.join(".git/.openharness/ws");
        fs::create_dir_all(&root)?;
        let status = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "workspace_deletion_is_independent_of_missing_tmpdir",
            ])
            .env(probe, &root)
            .env("TMPDIR", base.join("missing"))
            .status()?;
        fs::remove_dir_all(base)?;
        assert!(status.success());
        return Ok(());
    };
    assert!(!std::env::temp_dir().exists());
    fs::create_dir_all(root.join(".openharness/hooks"))?;
    fs::write(root.join(".openharness/hooks/guard.sh"), "guard")?;
    std::os::unix::fs::symlink(".openharness", root.join("hidden"))?;
    std::os::unix::fs::symlink("../outside", root.join("escape"))?;
    std::os::unix::fs::symlink("..", root.join("external"))?;
    let toolkit = Toolkit::with_builtins();
    let mut ctx = ToolContext::new(&root);
    ctx.allow_workspace_delete = true;
    let mut run =
        |command: &str| toolkit.execute("bash", json!({"command":command}), "delete", &mut ctx);
    let ok =
        run("mkdir -p _scratch sub/tmp && printf ok > _scratch/a.txt && rm -rf _scratch ./sub/tmp");
    assert_eq!(ok.metadata["returncode"], 0, "{ok:?}");
    assert!(!root.join("_scratch").exists() && !root.join("sub/tmp").exists());
    for cmd in [
        "rm -rf .openharness",
        "rm -rf .openharness/hooks",
        "unlink .openharness/hooks/guard.sh",
        "rm -rf hidden",
        "rm -rf hidden/hooks",
        "rm -rf escape",
        "rm -rf external",
        "rm -rf .git",
        "rm -rf sub/../sub",
        "rm -rf $TMPDIR/x",
    ] {
        assert_eq!(
            run(cmd).metadata["error_kind"],
            "workspace_boundary_denied",
            "{cmd}"
        );
    }
    let absolute = format!("rm -rf '{}'", root.join("sub").display());
    assert_eq!(
        run(&absolute).metadata["error_kind"],
        "workspace_boundary_denied"
    );
    assert_eq!(
        run("rm -rf .env").metadata["error_kind"],
        "sensitive_file_denied"
    );
    assert!(root.join(".openharness/hooks/guard.sh").exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn workspace_repairs_and_scratch_scripts_preserve_boundaries() -> Result<(), Box<dyn Error>> {
    let root = unique_temp_dir("openharness-repairs")?;
    let target = root.join("tests/sample_test.py");
    fs::create_dir_all(root.join("tests"))?;
    fs::write(&target, "original")?;
    for args in [
        vec!["init", "-q"],
        vec!["add", "tests/sample_test.py"],
        vec![
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "fixture",
        ],
    ] {
        assert!(
            Command::new("git")
                .current_dir(&root)
                .args(args)
                .status()?
                .success()
        );
    }
    let toolkit = Toolkit::with_builtins();
    let mut ctx = ToolContext::new(&root);
    ctx.dangerously_skip_permissions = true;
    ctx.allow_workspace_delete = true;
    let mut run =
        |command: &str| toolkit.execute("bash", json!({"command":command}), "repair", &mut ctx);
    for cmd in [
        "checkout",
        "checkout HEAD",
        "restore",
        "restore --worktree",
        "restore --staged --worktree",
    ] {
        fs::write(&target, "changed")?;
        let result = run(&format!("git {cmd} -- tests/sample_test.py"));
        assert_eq!(result.metadata["returncode"], 0, "{cmd}: {result:?}");
        assert_eq!(fs::read_to_string(&target)?, "original");
    }
    for cmd in [
        "git push",
        "git -C . push origin main",
        "env X=1 git --no-pager -c color.ui=false push",
        "git --git-dir .git --work-tree . push",
        "printf ok; command git -p push",
    ] {
        let result = run(cmd);
        assert_eq!(
            result.metadata["error_kind"], "git_push_denied",
            "{cmd}: {result:?}"
        );
    }
    for cmd in [
        "git checkout -- ../outside",
        "git restore -- tests/sample_test.py ../outside",
        "cd /tmp && pwd",
        "cat <<EOF > ../outside\nhello\nEOF",
        "cat <<EOF\nok\nEOF\ncat ../outside",
    ] {
        assert_eq!(
            run(cmd).metadata["error_kind"],
            "workspace_boundary_denied",
            "{cmd}"
        );
    }
    for cmd in [
        "cat .git/config",
        "cat .git/hooks/pre-commit",
        "git restore -- .git/config",
        "grep text .env",
        "grep -e text .env",
        "rg -f .env tests",
        "cat >.env <<'E'\nhi\nE",
    ] {
        assert_eq!(
            run(cmd).metadata["error_kind"],
            "sensitive_file_denied",
            "{cmd}"
        );
    }
    fs::create_dir_all(root.join("tmp_repro_skipif"))?;
    for cmd in [
        r#"cd "$(pwd)" && pwd"#,
        "cd $(pwd) && pwd",
        r#"cd "$PWD" && pwd"#,
        r#"cd "${PWD}" && pwd"#,
        "cd `pwd` && pwd",
        "grep -e '.env' -e original tests/sample_test.py",
        r#"python3 - <<'PY'
import shutil, tempfile
from pathlib import Path
with tempfile.TemporaryDirectory() as td:
    tmp = Path('.repro-tmp')
    other = Path('.tmp_repro_skipif')
    print(tmp, other, '~', '../src')
PY"#,
        "cat > _tmp.py <<'EOF'\nprint(42)\nEOF\npython3 _tmp.py",
        "python3 -c 'print(\"../src\", \".tmp_repro_skipif\")'",
        "rm -rf tmp_repro_skipif && unlink _tmp.py",
    ] {
        let result = run(cmd);
        assert_eq!(result.metadata["returncode"], 0, "{cmd}: {result:?}");
    }
    assert!(!root.join("tmp_repro_skipif").exists());
    assert!(
        run("rm missing; shred tests/sample_test.py")
            .error
            .is_some()
    );
    assert_eq!(fs::read_to_string(target)?, "original");
    fs::remove_dir_all(root)?;
    Ok(())
}

fn registration() -> serde_json::Value {
    json!({
        "action":"register","name":"sample_calc","description":"test input",
        "runtime":"sh","source_code":"cat","self_test_cmd":"true",
        "args_schema":{"type":"object"}
    })
}

fn custom(root: &Path, input: serde_json::Value) -> openharness_protocol::ToolResult {
    let mut ctx = ToolContext::new(root);
    ctx.allow_custom_tool = true;
    Toolkit::with_builtins().execute("custom_tool", input, "call", &mut ctx)
}

#[test]
#[cfg(unix)]
fn slim_discovery_requires_a_valid_regular_workspace_manifest() -> Result<(), Box<dyn Error>> {
    use openharness_tools::workspace_has_custom_tools;
    use std::os::unix::fs::symlink;
    let root = unique_temp_dir("oh-discovery")?;
    assert!(!workspace_has_custom_tools(&root));
    assert_eq!(fs::read_dir(&root)?.count(), 0);
    assert!(custom(&root, registration()).error.is_none());
    assert!(workspace_has_custom_tools(&root));
    let dir = root.join(".openharness/tools");
    let path = dir.join("manifest.json");
    let original = root.join("original.json");
    fs::rename(&path, &original)?;
    symlink(&original, &path)?;
    assert!(!workspace_has_custom_tools(&root));
    fs::remove_file(&path)?;
    fs::write(&path, "broken")?;
    assert!(!workspace_has_custom_tools(&root));
    fs::rename(&original, &path)?;
    fs::rename(&dir, root.join("elsewhere"))?;
    symlink(root.join("elsewhere"), &dir)?;
    assert!(!workspace_has_custom_tools(&root));
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn custom_tool_self_test_and_invoke_scrub_credentials() -> Result<(), Box<dyn Error>> {
    let probe = "OPENHARNESS_TEST_CUSTOM_ENV";
    if std::env::var_os(probe).is_none() {
        let status = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "custom_tool_self_test_and_invoke_scrub_credentials",
            ])
            .env(probe, "1")
            .env("OPENHARNESS_SERVER_TOKEN", "fixture")
            .env("OPENAI_API_KEY", "fixture")
            .env("DEEPSEEK_API_KEY", "fixture")
            .status()?;
        assert!(status.success());
        return Ok(());
    }
    let root = unique_temp_dir("custom-env")?;
    let mut input = registration();
    input["source_code"] = json!(
        r#"test -z "$OPENHARNESS_SERVER_TOKEN$OPENAI_API_KEY$DEEPSEEK_API_KEY" || exit 1
echo "$OPENHARNESS_CUSTOM_TOOL_NAME""#
    );
    input["self_test_cmd"] = json!(
        r#"test "$OPENHARNESS_CUSTOM_TOOL_RUNTIME" = sh && sh "$OPENHARNESS_CUSTOM_TOOL_SCRIPT""#
    );
    let out = custom(&root, input);
    assert!(out.error.is_none(), "{out:?}");
    let out = custom(&root, json!({"action":"invoke","name":"sample_calc"}));
    assert_eq!(out.output.trim(), "sample_calc");
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn bounded_stdin_cannot_block_timeout_or_capture() -> Result<(), Box<dyn Error>> {
    use openharness_tools::{SubprocessError, run_command_bounded_with_stdin};
    let data = vec![b'x'; 1024 * 1024];
    let out = run_command_bounded_with_stdin(
        &mut Command::new("cat"),
        Some(&data),
        Duration::from_secs(5),
        128,
    )?;
    assert!(out.stdout_truncated);
    assert_eq!(out.stdout.len(), 128);
    let stalled = run_command_bounded_with_stdin(
        Command::new("sleep").arg("5"),
        Some(&data),
        Duration::from_millis(100),
        128,
    );
    assert!(matches!(stalled, Err(SubprocessError::TimedOut { .. })));
    Ok(())
}

#[test]
fn custom_tool_rejects_imports_of_protected_files() -> Result<(), Box<dyn Error>> {
    let root = unique_temp_dir("custom-import")?;
    fs::create_dir(root.join(".git"))?;
    for name in [".env", ".git/config"] {
        fs::write(root.join(name), "echo hidden")?;
        let mut input = registration();
        input.as_object_mut().ok_or("input")?.remove("source_code");
        input["script_path"] = json!(name);
        let out = custom(&root, input);
        assert_eq!(out.metadata["error_kind"], "sensitive_file_denied");
    }
    assert!(!root.join(".openharness").exists());
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn custom_tool_rejects_changed_self_test_bytes() -> Result<(), Box<dyn Error>> {
    let root = unique_temp_dir("custom-staged")?;
    let mut input = registration();
    input["self_test_cmd"] = json!(r#"echo changed > "$OPENHARNESS_CUSTOM_TOOL_SCRIPT""#);
    let out = custom(&root, input);
    assert_eq!(out.metadata["error_kind"], "custom_tool_integrity_mismatch");
    assert!(!root.join(".openharness/tools/manifest.json").exists());
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn custom_tool_redacts_failed_script_and_test_output() -> Result<(), Box<dyn Error>> {
    let root = unique_temp_dir("custom-output")?;
    let cmd = "printf '%s%s' 'pass' 'word=TransientFixture123' >&2; exit 7";
    for key in ["self_test_cmd", "source_code"] {
        let mut input = registration();
        input[key] = json!(cmd);
        let mut out = custom(&root, input);
        if key == "source_code" {
            assert!(out.error.is_none(), "{out:?}");
            out = custom(&root, json!({"action":"invoke","name":"sample_calc"}));
        }
        assert_eq!(out.metadata["returncode"], 7);
        assert!(out.error.is_some());
        assert!(!serde_json::to_string(&out)?.contains("TransientFixture123"));
    }
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn custom_tool_rejects_oversize_or_ambiguous_inputs() -> Result<(), Box<dyn Error>> {
    let root = unique_temp_dir("custom-validate")?;
    for (key, value) in [
        ("source_code", json!("x".repeat(32769))),
        ("source_code", json!("a\0b")),
        ("script_path", json!("both.sh")),
        ("description", json!("x".repeat(241))),
        ("self_test_cmd", json!("x".repeat(2049))),
        ("args_schema", json!({"type":"string"})),
        ("unknown", json!(true)),
    ] {
        let mut input = registration();
        input[key] = value;
        let out = custom(&root, input);
        assert_eq!(
            out.metadata["error_kind"], "invalid_custom_tool_args",
            "{key}"
        );
    }
    assert!(!root.join(".openharness").exists());
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn custom_tool_resists_concurrent_lost_updates_and_enforces_capacity() -> Result<(), Box<dyn Error>>
{
    let root = unique_temp_dir("custom-lock")?;
    std::thread::scope(|scope| {
        for worker in 0..4 {
            let root = &root;
            scope.spawn(move || {
                for i in 0..8 {
                    let mut input = registration();
                    input["name"] = json!(format!("calc_{worker}_{i}"));
                    let out = custom(root, input);
                    assert!(out.error.is_none(), "{out:?}");
                }
            });
        }
    });
    let out = custom(&root, registration());
    assert_eq!(out.metadata["error_kind"], "custom_tool_limit_exceeded");
    let mut replacement = registration();
    replacement["name"] = json!("calc_1_1");
    assert!(custom(&root, replacement).error.is_none());
    let out = custom(&root, json!({"action":"list"}));
    let list: serde_json::Value = serde_json::from_str(&out.output)?;
    assert_eq!(list["tools"].as_array().ok_or("list")?.len(), 32);
    fs::remove_dir_all(root)?;
    Ok(())
}
