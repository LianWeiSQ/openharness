//! Exercise the shipped CLI and sidecar against a local chat-completions wire.
use super::{model_server, scripted_server, temp_dir};
use openharness_core::{BundleLibrary, SkillRegistry, TurnConfig, VerifiedAssetBundle};
use openharness_protocol::canonical_json_fingerprint;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpStream,
    path::Path,
    process::{Child, Command, Stdio},
};

const SKILL: &str = "skills/review/SKILL.md";
const DESCRIPTION: &str = "Read one source with the audited reader.";

fn copy_bundle(dir: &Path) {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bundles/guarded-fix");
    fs::create_dir_all(dir).expect("create snapshot");
    for file in fs::read_dir(source).expect("default") {
        let file = file.expect("entry");
        fs::copy(file.path(), dir.join(file.file_name())).expect("copy");
    }
}

fn manifest(dir: &Path) -> Value {
    serde_json::from_slice(&fs::read(dir.join("manifest.json")).expect("manifest")).expect("json")
}

fn seal(dir: &Path, mut data: Value) {
    for file in data["files"].as_array_mut().expect("files") {
        let bytes = fs::read(dir.join(file["path"].as_str().expect("name"))).expect("file");
        file["bytes"] = json!(bytes.len());
        file["sha256"] = json!(format!("{:x}", Sha256::digest(bytes)));
    }
    data["bundle_sha256"] = json!(canonical_json_fingerprint(&data["files"]));
    fs::write(dir.join("manifest.json"), data.to_string()).expect("seal");
}

fn customize(dir: &Path) {
    let preset = dir.join("preset.toml");
    let mut data: toml::Table =
        toml::from_str(&fs::read_to_string(&preset).expect("preset")).expect("toml");
    for (key, value) in [
        ("max_steps", 17),
        ("context_token_budget", 29000),
        ("fold_max_bytes", 7000),
        ("fold_max_lines", 135),
        ("remaining_step_warn_threshold", 4),
        ("repeat_call_threshold", 6),
        ("inspection_loop_threshold", 7),
        ("max_output_tokens", 711),
        ("compaction_high_watermark_tokens", 27000),
        ("compaction_low_watermark_tokens", 16000),
    ] {
        data.insert(key.to_owned(), toml::Value::Integer(value));
    }
    data.insert("strict_disable_shell".into(), true.into());
    data.insert("check_git_hygiene".into(), true.into());
    fs::write(preset, toml::to_string(&data).expect("preset")).expect("update");
    fs::write(dir.join("system_prompt.txt"), "Snapshot prompt A").expect("prompt");
    fs::write(
        dir.join("tool_descriptions.json"),
        json!({"read":{"description":DESCRIPTION}}).to_string(),
    )
    .expect("description");
    fs::create_dir_all(dir.join("skills/review")).expect("skills");
    fs::write(
        dir.join(SKILL),
        "---\nname: review\ndescription: Check the changes\n---\nSKILL_BODY_731",
    )
    .expect("skill");
    let mut m = manifest(dir);
    m["files"].as_array_mut().expect("files").extend([
        json!({"path":SKILL,"role":"skills"}),
        json!({"path":"tool_descriptions.json","role":"tool_descriptions"}),
    ]);
    seal(dir, m);
}

fn read_schema(wire: &Value) -> Value {
    wire["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .find(|tool| tool["function"]["name"] == "read")
        .expect("read")["function"]
        .clone()
}

#[test]
fn same_binary_uses_embedded_then_disk_then_external_snapshot_on_the_wire() {
    let root = temp_dir("portable");
    let bin = root.join("openharness");
    fs::copy(env!("CARGO_BIN_EXE_openharness"), &bin).expect("standalone binary");
    let (url, server) = model_server(vec![(200, "offline"); 3]);
    let run = |id: &str, extra: &[&str]| {
        let out = Command::new(&bin)
            .current_dir(&root)
            .args([
                "run",
                "inspect",
                "--session",
                id,
                "--format",
                "json",
                "--model",
                "offline",
                "--provider",
                "openai",
                "--base-url",
                &url,
                "--wire-api",
                "chat_completions",
            ])
            .args(extra)
            .output()
            .expect("run");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).expect("turn")
    };
    assert_eq!(run("embedded", &[])["guard_metrics"]["max_steps"], 24);
    let dir = root.join("bundles/guarded-fix");
    copy_bundle(&dir);
    fs::write(dir.join("system_prompt.txt"), "Only the prompt changed").expect("prompt");
    seal(&dir, manifest(&dir));
    run("disk", &[]);
    let external = root.join("external");
    copy_bundle(&external);
    customize(&external);
    let result = run("snapshot", &["--bundle", "external"]);
    assert_eq!(result["guard_metrics"]["max_steps"], 17);
    assert_eq!(result["context_token_budget"], 29000);
    let wire = server.join().expect("mock");
    assert!(
        wire[0]["messages"][0]["content"]
            .as_str()
            .expect("prompt")
            .contains("Preserve the user")
    );
    assert_eq!(wire[1]["messages"][0]["content"], "Only the prompt changed");
    assert!(
        wire[2]["messages"][0]["content"]
            .as_str()
            .expect("prompt")
            .starts_with("Snapshot prompt A")
    );
    assert_eq!(wire[2]["max_tokens"], 711);
    let mut expected = read_schema(&wire[0]);
    expected["description"] = json!(DESCRIPTION);
    assert_eq!(read_schema(&wire[2]), expected);
    fs::write(dir.join("system_prompt.txt"), "invalid").expect("tamper");
    assert!(
        !Command::new(bin)
            .current_dir(&root)
            .arg("doctor")
            .output()
            .expect("doctor")
            .status
            .success()
    );
    fs::remove_dir_all(root).expect("cleanup");
}

struct Server(Child, String);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Server {
    fn start(root: &Path, url: &str, extra: &[&str]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_openharness"))
            .current_dir(root)
            .args([
                "serve",
                "--port",
                "0",
                "--provider",
                "openai",
                "--wire-api",
                "chat_completions",
                "--model",
                "offline",
                "--base-url",
                url,
            ])
            .args(extra)
            .env_remove("OPENHARNESS_SERVER_TOKEN")
            .stderr(Stdio::piped())
            .spawn()
            .expect("serve");
        let mut first = String::new();
        BufReader::new(child.stderr.take().expect("stderr"))
            .read_line(&mut first)
            .expect("ready");
        let addr = first
            .split_whitespace()
            .find_map(|s| s.strip_prefix("http://"))
            .unwrap_or_else(|| panic!("{first}"))
            .to_owned();
        Self(child, addr)
    }

    fn post(&self, path: &str, body: Value, status: u16) -> Value {
        let addr = &self.1;
        let mut socket = TcpStream::connect(addr).expect("connect");
        socket
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .expect("timeout");
        let body = body.to_string();
        write!(socket,"POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).expect("request");
        let mut output = String::new();
        socket.read_to_string(&mut output).expect("response");
        assert!(
            output.starts_with(&format!("HTTP/1.1 {status} ")),
            "{output}"
        );
        serde_json::from_str(output.split_once("\r\n\r\n").expect("body").1).expect("json")
    }
}

#[test]
fn verified_skill_catalog_and_read_use_only_the_pinned_generation() {
    let root = temp_dir("skill");
    let dir = root.join("snapshot");
    copy_bundle(&dir);
    customize(&dir);
    let bundle = VerifiedAssetBundle::load_and_verify(&dir).expect("verified");
    let registry = SkillRegistry::from_verified_files(bundle.snapshot.skills);
    assert_eq!(registry.search("review", None)[0].location, SKILL);
    assert_eq!(
        registry.get("review").expect("skill").content.trim(),
        "SKILL_BODY_731"
    );
    let first = json!({"choices":[{"finish_reason":"tool_calls","message":{
    "role":"assistant","content":"","tool_calls":[{"id":"s","type":"function","function":{
        "name":"read","arguments":json!({"file_path":format!("bundle://{SKILL}")}).to_string()
    }}]}}]});
    let (url, mock) = scripted_server(vec![(200, "offline"); 2], Some(first));
    let sidecar = Server::start(&root, &url, &["--bundle", "snapshot"]);
    fs::write(dir.join(SKILL), "FORGED_AFTER_STARTUP").expect("tamper");
    sidecar.post("/v1/sessions", json!({"session_id":"a"}), 201);
    let result = sidecar.post(
        "/v1/sessions/a/turns",
        json!({"prompt":"review","async":false}),
        200,
    );
    assert_eq!(result["tool_calls"], 1, "{result}");
    drop(sidecar);
    let wire = mock.join().expect("mock");
    let catalog = wire[0]["messages"][0]["content"].as_str().expect("catalog");
    assert!(
        catalog.contains("Check the changes")
            && catalog.contains("bundle://skills/review/SKILL.md")
    );
    assert!(!catalog.contains("SKILL_BODY_731"));
    assert!(wire[1]["messages"].to_string().contains("SKILL_BODY_731"));
    assert!(!wire[1].to_string().contains("FORGED_AFTER_STARTUP"));
    fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn doctor_inventory_matches_verified_bytes_and_rejects_tamper_and_schema_edits() {
    let dir = temp_dir("inventory");
    copy_bundle(&dir);
    customize(&dir);
    let check = |format| {
        Command::new(env!("CARGO_BIN_EXE_openharness"))
            .current_dir(&dir)
            .args(["doctor", "--bundle", ".", "--format", format])
            .output()
            .expect("doctor")
    };
    let output = check("json");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).expect("report");
    let text = String::from_utf8(check("text").stdout).expect("text");
    assert_eq!(report["bundle"]["verified"], true);
    assert_eq!(report["bundle"]["schema_version"], "openharness.bundle.v3");
    assert_eq!(report["bundle"]["files"], manifest(&dir)["files"]);
    assert!(text.contains("openharness.bundle.v3 verified=true"));
    assert_eq!(report["guard_defaults"]["max_steps"], 17);
    assert_eq!(report["command_policy"]["strict_disable_shell"], true);
    for file in manifest(&dir)["files"].as_array().expect("files") {
        let name = file["path"].as_str().expect("name");
        assert!(text.contains(&format!(
            "{} role={} bytes={} sha256={}",
            name,
            file["role"].as_str().expect("role"),
            file["bytes"],
            file["sha256"].as_str().expect("sha")
        )));
        let path = dir.join(name);
        let data = fs::read(&path).expect("original");
        fs::write(&path, "tampered").expect("tamper");
        let bad = check("json");
        assert_eq!(bad.status.code(), Some(2));
        assert_eq!(
            serde_json::from_slice::<Value>(&bad.stdout).expect("failure report")["bundle"]["verified"],
            false
        );
        assert!(String::from_utf8_lossy(&bad.stderr).contains("ChecksumMismatch"));
        fs::write(path, data).expect("restore");
    }
    let workspace = dir.join(".openharness.toml");
    fs::write(&workspace, "[command_policy]\ndisabled_tools=['read']\n").expect("host lock");
    let widened = check("text");
    assert_eq!(widened.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&widened.stderr)
            .contains("strict mode conflicts with bundle command policy")
    );
    fs::remove_file(workspace).expect("reset");
    for invalid in [
        json!({"unknown_tool":"fake"}),
        json!({"read":{"name":"write","description":"fake"}}),
        json!({"read":{"description":"fake","parameters":{}}}),
        json!({"read":{"description":"fake","required":[]}}),
        json!({"read":{"type":"integer"}}),
        json!({"read":["invalid"]}),
        json!({"read":""}),
    ] {
        fs::write(dir.join("tool_descriptions.json"), invalid.to_string()).expect("mutate");
        seal(&dir, manifest(&dir));
        assert!(
            VerifiedAssetBundle::load_and_verify(&dir).is_err(),
            "{invalid}"
        );
    }
    fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn skill_paths_are_canonical_and_inventory_is_closed() {
    let dir = temp_dir("paths");
    copy_bundle(&dir);
    customize(&dir);
    let original = manifest(&dir);
    for bad in [
        "skills/../preset.toml",
        "skills/./review/SKILL.md",
        "skills//review/SKILL.md",
        "skills\\review\\SKILL.md",
        "/skills/review/SKILL.md",
    ] {
        let mut data = original.clone();
        data["files"][3]["path"] = json!(bad);
        data["bundle_sha256"] = json!(canonical_json_fingerprint(&data["files"]));
        fs::write(dir.join("manifest.json"), data.to_string()).expect("manifest");
        assert!(VerifiedAssetBundle::load_and_verify(&dir).is_err(), "{bad}");
    }
    seal(&dir, original);
    let extra = dir.join("skills/review/extra.txt");
    fs::write(&extra, "undeclared").expect("extra");
    assert!(VerifiedAssetBundle::load_and_verify(&dir).is_err());
    fs::remove_file(extra).expect("remove");
    #[cfg(unix)]
    {
        let outside = dir.join("outside");
        fs::rename(dir.join("skills/review"), &outside).expect("move");
        std::os::unix::fs::symlink(&outside, dir.join("skills/review")).expect("symlink");
        assert!(VerifiedAssetBundle::load_and_verify(&dir).is_err());
    }
    fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn host_cli_session_and_turn_precedence_preserve_strict_locks() {
    let root = temp_dir("precedence");
    let dir = root.join("snapshot");
    copy_bundle(&dir);
    customize(&dir);
    let (url, mock) = model_server(vec![(200, "offline"); 5]);
    // No source tree or bundles in the working directory.
    let empty = root.join("empty");
    fs::create_dir_all(&empty).expect("cwd");
    let fallback = Server::start(&empty, &url, &[]);
    fallback.post("/v1/sessions", json!({"session_id":"base"}), 201);
    let base = fallback.post(
        "/v1/sessions/base/turns",
        json!({"prompt":"verify","async":false}),
        200,
    );
    assert_eq!(base["guard_metrics"]["max_steps"], 24);
    drop(fallback);
    let sidecar = Server::start(
        &root,
        &url,
        &[
            "--strict",
            "--bundle",
            "snapshot",
            "--max-steps",
            "15",
            "--context-budget",
            "25000",
            "--max-tokens",
            "615",
            "--system-prompt",
            "cli",
        ],
    );
    sidecar.post("/v1/sessions", json!({"session_id":"cli"}), 201);
    sidecar.post("/v1/sessions",json!({"session_id":"http","max_steps":13,"max_tokens":513,"context_budget":23000,"system_prompt":"session"}),201);
    for path in ["/v1/sessions", "/v1/sessions/http/turns"] {
        for mut patch in [
            json!({"permission":"full"}),
            json!({"preset":"sandbox"}),
            json!({"strict":false}),
            json!({"strict_disable_shell":false}),
            json!({"tool_descriptions":{}}),
        ] {
            patch["prompt"] = json!("verify");
            assert_eq!(
                sidecar.post(path, patch, 403)["code"],
                "policy_override_forbidden"
            );
        }
    }
    let mut summaries = Vec::new();
    for (id, steps, budget) in [("cli", 15, 25000), ("http", 13, 23000), ("http", 11, 21000)] {
        let mut body = json!({"prompt":"verify","async":false});
        if steps == 11 {
            body = json!({"prompt":"verify","async":false,"max_steps":11,"max_output_tokens":411,"context_token_budget":21000,"system_prompt":"turn"});
        }
        let result = sidecar.post(&format!("/v1/sessions/{id}/turns"), body, 200);
        assert_eq!(result["guard_metrics"]["max_steps"], steps, "{result}");
        assert_eq!(result["context_token_budget"], budget);
        let summary = &result["kernel_protection"]["harness_config_summary"];
        assert_eq!(summary["max_steps"], steps);
        assert_eq!(summary["context_token_budget"], budget);
        assert_eq!(summary["guard"]["repeat_call_threshold"], 6);
        summaries.push(summary.clone());
    }
    let guard = sidecar.post(
        "/v1/sessions/http/turns",
        json!({"prompt":"verify","async":false,"repeat_call_threshold":8}),
        200,
    );
    let protection = &guard["kernel_protection"];
    let mut expected = summaries[1].clone();
    expected["guard"]["repeat_call_threshold"] = json!(8);
    assert_eq!(protection["harness_config_summary"], expected);
    assert_eq!(
        protection["harness_config_sha256"],
        canonical_json_fingerprint(&expected)
    );
    assert_ne!(
        protection["harness_config_sha256"],
        canonical_json_fingerprint(&summaries[1])
    );
    drop(sidecar);
    let wire = mock.join().expect("wire");
    for (i, prompt, tokens) in [(1, "cli", 615), (2, "session", 513), (3, "turn", 411)] {
        assert_eq!(wire[i]["max_tokens"], tokens);
        let system = wire[i]["messages"][0]["content"].as_str().expect("system");
        assert_eq!(
            summaries[i - 1]["system_prompt_sha256"],
            format!("{:x}", Sha256::digest(system))
        );
        assert!(
            wire[i]["messages"][0]["content"]
                .as_str()
                .expect("prompt")
                .starts_with(prompt)
        );
        assert_eq!(read_schema(&wire[i])["description"], DESCRIPTION);
    }
    for command in ["run", "serve"] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_openharness"));
        cmd.current_dir(&root).args([
            command,
            "--strict",
            "--bundle",
            "snapshot",
            "--permission",
            "full",
        ]);
        if command == "run" {
            cmd.arg("verify");
        }
        let out = cmd.output().expect("rejected");
        assert_eq!(out.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&out.stderr).contains("strict mode conflicts"));
    }
    fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn v1_and_v2_global_bases_route_to_same_named_v3_presets() {
    for version in ["openharness.bundle.v1", "openharness.bundle.v2"] {
        let root = temp_dir("mixed");
        fs::create_dir_all(root.join("sessions")).expect("session root");
        let library = root.join("library");
        let base = library.join("base");
        copy_bundle(&base);
        let mut parent = manifest(&base);
        parent["bundle_id"] = json!("base");
        parent["domain_scope"] = json!("global");
        parent["domain"] = json!("global");
        parent["schema_version"] = json!(version);
        parent["files"]
            .as_array_mut()
            .expect("files")
            .retain(|f| f["role"] == "system_prompt");
        if version.ends_with("v1") {
            for field in ["domain_scope", "parent_sha256", "gate_summary"] {
                parent.as_object_mut().expect("map").remove(field);
            }
        }
        seal(&base, parent);
        let child = library.join("child");
        copy_bundle(&child);
        customize(&child);
        let mut data = manifest(&child);
        data["parent_sha256"] = manifest(&base)["bundle_sha256"].clone();
        data["files"]
            .as_array_mut()
            .expect("files")
            .push(json!({"path":"routing_manifest.json","role":"routing_manifest"}));
        fs::write(child.join("routing_manifest.json"),json!({"schema_version":"openharness.routing_manifest.v1","min_score":1,"prompt_signals":{"any_keywords":["review"]}}).to_string()).expect("route");
        seal(&child, data);
        let lib = BundleLibrary::load_and_verify(&library, true).expect("mixed library");
        for (prompt, steps) in [("fallback", 24), ("review", 17)] {
            let mut turn = TurnConfig::new(&root, "s", "t", prompt);
            lib.prepare_turn(&mut turn, &root.join("sessions"), None)
                .expect("route");
            assert_eq!(turn.guard.explicit_max_steps, Some(steps));
            if steps == 17 {
                assert_eq!(turn.system_prompt.as_deref(), Some("Snapshot prompt A"));
                assert_eq!(turn.guard.remaining_step_warn_threshold, 4);
                assert_eq!(turn.guard.repeat_call_threshold, 6);
                assert_eq!(turn.guard.inspection_loop_threshold, 7);
                assert_eq!((turn.fold.max_bytes, turn.fold.max_lines), (7000, 135));
                let budget = turn.compaction.expect("compaction");
                assert_eq!(
                    (
                        budget.effective_high_watermark(),
                        budget.effective_low_watermark()
                    ),
                    (27000, 16000)
                );
                assert!(turn.command_policy.expect("policy").strict_disable_shell);
                assert!(turn.handover_hygiene.check_git_hygiene);
            }
        }
        fs::remove_dir_all(root).expect("cleanup");
    }
}

#[test]
fn snapshot_permissions_surface_and_profile_are_validated_and_applied() {
    use openharness_core::{PermissionRuleset, ToolSurface};
    let dir = temp_dir("profile");
    copy_bundle(&dir);
    let path = dir.join("preset.toml");
    let mut data: toml::Table =
        toml::from_str(&fs::read_to_string(&path).expect("read")).expect("preset");
    data.insert("permission_ruleset".into(), "readonly".into());
    data.insert("command_policy_profile".into(), "airgap-diag".into());
    data.insert("tool_surface".into(), "slim".into());
    let update = |data: &toml::Table| {
        fs::write(&path, toml::to_string(data).expect("toml")).expect("write");
        seal(&dir, manifest(&dir));
        VerifiedAssetBundle::load_and_verify(&dir)
    };
    let snapshot = update(&data).expect("verified");
    let mut turn = TurnConfig::new(&dir, "s", "t", "inspect");
    turn.apply_snapshot(&snapshot.snapshot).expect("apply");
    let initial = turn.prepare_inputs(&turn.permissions(), 1);
    assert_eq!(
        initial.protection.harness_config_summary["bundle_sha256"],
        snapshot.manifest.bundle_sha256
    );
    assert_eq!(turn.permission_ruleset, PermissionRuleset::Readonly);
    assert_eq!(turn.effective_tool_surface(), ToolSurface::Slim);
    assert_eq!(turn.command_policy, snapshot.command_policy);
    assert!(
        turn.command_policy
            .as_ref()
            .expect("active profile")
            .is_tool_disabled("bash")
    );
    for (key, value) in [
        ("permission_ruleset", "full".into()),
        ("permission_ruleset", "unrecognized".into()),
        ("command_policy_profile", "unrecognized".into()),
        ("tool_surface", "unrecognized".into()),
        ("max_steps", 0.into()),
        ("compaction_high_watermark_tokens", 32001.into()),
        ("compaction_low_watermark_tokens", 0.into()),
        ("max_output_tokens", 0.into()),
    ] {
        let mut invalid = data.clone();
        invalid.insert(key.into(), value);
        assert!(update(&invalid).is_err(), "{key}");
    }
    fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn legacy_offline_policy_cannot_drop_a_disabled_tool() {
    let root = temp_dir("legacy-policy");
    copy_bundle(&root);
    fs::write(
        root.join("policy.toml"),
        "[command_policy]\nprofile='airgap-diag'\nstrict_disable_shell=true\n",
    )
    .expect("policy");
    let mut data = manifest(&root);
    data["files"]
        .as_array_mut()
        .expect("files")
        .retain(|f| f["role"] == "policy");
    let host = "[command_policy]\nprofile='gpu-doctor'\nallowed_namespace_regex='^prod-app$'\n";
    let check = || {
        Command::new(env!("CARGO_BIN_EXE_openharness"))
            .current_dir(&root)
            .args(["doctor", "--bundle", ".", "--strict"])
            .output()
            .expect("doctor")
    };
    for version in [
        "openharness.bundle.v1",
        "openharness.bundle.v2",
        "openharness.bundle.v3",
    ] {
        data["schema_version"] = json!(version);
        seal(&root, data.clone());
        fs::write(root.join(".openharness.toml"), host).expect("profile");
        assert!(check().status.success());
        fs::write(
            root.join(".openharness.toml"),
            format!("{host}disabled_tools=['read']\n"),
        )
        .expect("lock");
        let out = check();
        assert_eq!(out.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&out.stderr).contains("strict mode conflicts"));
    }
    fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn fingerprint_tracks_effective_cli_and_snapshot_changes_across_processes() {
    let root = temp_dir("fingerprint");
    let moved = root.join("relocated");
    for workspace in [&root, &moved] {
        let dir = workspace.join("snapshot");
        copy_bundle(&dir);
        customize(&dir);
        fs::write(dir.join("policy.toml"), "[experience]\nenabled = true\n").expect("opt in");
        let mut data = manifest(&dir);
        if workspace == &moved {
            data["created_at_ms"] = json!(1);
        }
        seal(&dir, data);
    }

    let run = |workspace: &Path, session: &str, url: &str, model: &str, extra: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_openharness"))
            .current_dir(workspace)
            .args([
                "run",
                "inspect",
                "--format",
                "json",
                "--bundle",
                "snapshot",
                "--provider",
                "openai",
                "--wire-api",
                "chat_completions",
                "--model",
                model,
                "--session",
                session,
                "--base-url",
                url,
            ])
            .args(extra)
            .output()
            .expect("run");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let turn: Value = serde_json::from_slice(&out.stdout).expect("turn");
        let rows = fs::read_to_string(
            workspace
                .join(".openharness/sessions")
                .join(session)
                .join("trajectory.jsonl"),
        )
        .expect("rows");
        let row: Value = serde_json::from_str(rows.lines().last().expect("latest")).expect("row");
        assert_eq!(row["schema_version"], "2.1");
        let p = &row["kernel_protection"];
        assert_eq!(p, &turn["kernel_protection"]);
        assert_eq!(p["tool_error_classes"], json!({}));
        let summary = &p["harness_config_summary"];
        assert_eq!(
            p["harness_config_sha256"],
            canonical_json_fingerprint(summary)
        );
        for private in [
            workspace.to_str().expect("path"),
            url,
            model,
            "Snapshot prompt A",
            "SKILL_BODY_731",
            DESCRIPTION,
        ] {
            assert!(!summary.to_string().contains(private));
        }
        summary.clone()
    };

    let stable: &[&[&str]] = &[
        &[],
        &["--temperature", "0.75"],
        &["--max-tokens", "213"],
        &["--thinking", "enabled"],
    ];
    let mut requests = vec![(200, "offline"); 3 + stable.len()];
    requests.push((200, "other-model"));
    let (url, server) = model_server(requests);
    let (endpoint, second_server) = model_server(vec![(200, "offline"); 6]);
    let base = run(&root, "s", &url, "offline", &[]);
    for args in stable {
        assert_eq!(run(&root, "s", &url, "offline", args), base);
    }
    assert_eq!(run(&root, "another", &url, "offline", &[]), base);
    assert_eq!(run(&moved, "s", &url, "offline", &[]), base);
    assert_eq!(run(&root, "s", &url, "other-model", &[]), base);
    let wire = server.join().expect("mock");
    let system = wire[0]["messages"][0]["content"].as_str().expect("system");
    assert_eq!(
        base["system_prompt_sha256"],
        format!("{:x}", Sha256::digest(system))
    );
    assert_eq!(
        base["tool_descriptions_sha256"],
        canonical_json_fingerprint(&json!({"read":DESCRIPTION}))
    );
    assert_eq!(
        base["bundle_sha256"],
        manifest(&root.join("snapshot"))["bundle_sha256"]
    );
    assert_eq!(base["max_steps"], 17);
    assert_eq!(base["experience"]["enabled"], true);

    assert_ne!(url, endpoint);
    let launch = |extra: &[&str]| run(&root, "s", &endpoint, "offline", extra);
    assert_eq!(launch(&[]), base);
    let changed = |summary: &Value, key: &str| {
        assert_ne!(summary.pointer(key), base.pointer(key), "{key}");
        assert_ne!(
            canonical_json_fingerprint(summary),
            canonical_json_fingerprint(&base)
        );
    };
    let steps = launch(&["--max-steps", "9"]);
    changed(&steps, "/max_steps");
    assert_eq!(steps["max_steps"], 9);
    changed(
        &launch(&["--system-prompt", "replacement"]),
        "/system_prompt_sha256",
    );
    changed(&launch(&["--no-experience"]), "/experience/enabled");
    let dir = root.join("snapshot");
    for (file, text, key) in [
        (
            SKILL,
            "---\nname: review\ndescription: Check the changes\n---\nUpdated body",
            "/skills_sha256",
        ),
        (
            "tool_descriptions.json",
            r#"{"read":"Another reader"}"#,
            "/tool_descriptions_sha256",
        ),
    ] {
        let path = dir.join(file);
        let original = fs::read(&path).expect("original");
        fs::write(&path, text).expect("change");
        seal(&dir, manifest(&dir));
        changed(&launch(&[]), key);
        fs::write(&path, original).expect("restore");
    }
    second_server.join().expect("mock");
    fs::remove_dir_all(root).expect("cleanup");
}
