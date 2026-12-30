//! Offline bundle verification and workspace rollback.
use openharness_core::{BundleLibrary, QuarantineLedger, VerifiedAssetBundle};
use serde_json::{Value, json};
use std::{fs, path::Path};

use crate::{CliOutput, flag_value, has_help, repeated_flag_values};

const HELP: &str = "Usage: openharness bundle verify --bundle <dir> [--strict] [--format text|json]
       openharness bundle resolve --library <dir> --bundle <dir_or_sha_or_id> [--strict] [--format text|json]
       openharness bundle route --library <dir> --workspace <ws> --prompt <text> [--domain-scope-hint <scope>] [--quarantine-file <path>] [--quarantined <sha>]... [--strict] [--format text|json]
       openharness bundle rollback --workspace <dir> --to-bundle <dir> [--expected-sha256 <sha>] [--format text|json]
";

pub(super) fn run(args: &[String]) -> CliOutput {
    if has_help(args) {
        return CliOutput::ok(HELP);
    }
    match execute(args) {
        Ok(receipt) if flag_value(args, "--format").as_deref() == Some("json") => {
            CliOutput::ok(format!("{receipt}\n"))
        }
        Ok(Value::Object(fields)) => {
            let mut text = String::new();
            for (key, value) in fields {
                text.push_str(&format!(
                    "{key} = {}\n",
                    value
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| value.to_string())
                ));
            }
            CliOutput::ok(text)
        }
        Ok(_) => CliOutput::err(2, HELP),
        Err(e) => CliOutput::err(
            2,
            format!("bundle: {}\n", openharness_tools::redact_secrets(&e)),
        ),
    }
}

fn execute(args: &[String]) -> Result<Value, String> {
    let required = |flag: &str| flag_value(args, flag).ok_or_else(|| format!("missing {flag}"));
    let strict = args.iter().any(|s| s == "--strict");
    if matches!(args[0].as_str(), "resolve" | "route") {
        let library = BundleLibrary::load_and_verify(Path::new(&required("--library")?), strict)
            .map_err(|e| e.to_string())?;
        if args[0] == "resolve" {
            let b = library
                .resolve(&required("--bundle")?)
                .map_err(|e| e.to_string())?;
            return Ok(json!({
                "resolved":true,"bundle_id":b.leaf.manifest.bundle_id,"bundle_sha256":b.leaf.manifest.bundle_sha256,
                "effective_sha256":b.effective_sha256,"domain_scope":b.domain_scope,"depth":b.depth,
                "inheritance_chain_sha256s":b.inheritance_chain_sha256s,"inheritance_chain_ids":b.inheritance_chain_ids,
                "effective_tool_names":b.tool_names(),"disabled_tool_names":b.disabled_tool_names,
                "effective_hook_names":b.hook_names(),"disabled_hook_names":b.disabled_hook_names,
                "effective_experience_count":b.experience_bank.records().len(),"effective_preset":b.preset
            }));
        }
        let mut quarantined = if let Some(path) = flag_value(args, "--quarantine-file") {
            QuarantineLedger::read_file(Path::new(&path)).map_err(|e| e.to_string())?
        } else {
            Default::default()
        };
        quarantined.extend(repeated_flag_values(args, "--quarantined"));
        let route = library
            .route(
                Path::new(&required("--workspace")?),
                &required("--prompt")?,
                flag_value(args, "--domain-scope-hint").as_deref(),
                &quarantined,
            )
            .map_err(|e| e.to_string())?;
        let b = route.effective;
        let mut result = json!(route.trace);
        result["effective_sha256"] = json!(b.effective_sha256);
        result["depth"] = json!(b.depth);
        result["inheritance_chain_ids"] = json!(b.inheritance_chain_ids);
        result["effective_tool_names"] = json!(b.tool_names());
        result["effective_hook_names"] = json!(b.hook_names());
        result["candidates"] = json!(route.candidates);
        return Ok(result);
    }
    let verify = args[0] == "verify";
    let dir = required(if verify { "--bundle" } else { "--to-bundle" })?;
    let bundle =
        VerifiedAssetBundle::load_and_verify(Path::new(&dir)).map_err(|e| e.to_string())?;
    let m = &bundle.manifest;
    let count = bundle
        .experience_bank
        .as_ref()
        .map_or(0, |b| b.records().len());
    let names: Vec<_> = bundle
        .tools_manifest
        .iter()
        .flat_map(|t| t.tools.iter().map(|r| &r.name))
        .collect();
    let hook_names: Vec<_> = bundle
        .hooks_manifest
        .iter()
        .flat_map(|m| m.hooks.iter().map(|h| &h.name))
        .collect();
    bundle
        .check_tools_policy(strict)
        .map_err(|e| e.to_string())?;
    if verify {
        return Ok(
            json!({"verified":true,"bundle_id":m.bundle_id,"version":m.version,
            "has_routing_manifest":bundle.routing_manifest.is_some(),
            "bundle_sha256":m.bundle_sha256,"parent_sha256":m.parent_sha256,"domain_scope":m.domain_scope,
            "experience_count":count,"custom_tool_count":names.len(),"lifecycle_hook_count":hook_names.len()}),
        );
    }
    if flag_value(args, "--expected-sha256").is_some_and(|sha| sha != m.bundle_sha256) {
        return Err("expected SHA-256 does not match verified bundle".into());
    }
    let workspace = required("--workspace")?;
    let root = Path::new(&workspace);
    let settings = workspace_settings(root, &bundle)?;
    fs::create_dir_all(root).map_err(|e| e.to_string())?;
    let (removed, removed_hooks) = openharness_tools::restore_workspace_assets(
        root,
        bundle.tools_manifest.as_ref(),
        bundle.hooks_manifest.as_ref(),
        &m.bundle_sha256,
        bundle.experiences_bytes.as_deref(),
        &bundle.manifest_bytes,
        settings.as_deref(),
    )
    .map_err(|e| e.to_string())?;
    Ok(
        json!({"rolled_back":true,"target_bundle_sha256":m.bundle_sha256,
        "target_parent_sha256":m.parent_sha256,"domain_scope":m.domain_scope,
        "restored_experience_count":count,"restored_tool_names":names,"removed_tool_names":removed,
        "restored_hook_names":hook_names,"removed_hook_names":removed_hooks}),
    )
}

fn workspace_settings(
    root: &Path,
    bundle: &VerifiedAssetBundle,
) -> Result<Option<Vec<u8>>, String> {
    let path = root.join(".openharness.toml");
    if path.is_symlink() {
        return Err("workspace_boundary_denied".into());
    }
    let mut settings: toml::Table = match fs::read_to_string(path) {
        Ok(text) => toml::from_str(&text).map_err(|_| "invalid .openharness.toml")?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => toml::Table::new(),
        Err(e) => return Err(e.to_string()),
    };
    let strict = settings
        .get("strict")
        .and_then(toml::Value::as_bool)
        .unwrap_or(false)
        || settings
            .get("preset")
            .and_then(toml::Value::as_str)
            .is_some_and(|name| {
                openharness_core::scenario_preset(name).is_ok_and(|p| p.strict_disable_shell)
            })
        || settings
            .get("command_policy")
            .and_then(|p| p.get("strict_disable_shell"))
            .and_then(toml::Value::as_bool)
            .unwrap_or(false);
    bundle
        .check_tools_policy(strict)
        .map_err(|e| e.to_string())?;
    if settings.contains_key("bundle") {
        // Do not let an old workspace pin silently remount the rejected child.
        let mut pin = toml::Table::new();
        pin.insert(
            "dir".into(),
            toml::Value::String(
                bundle
                    .root
                    .to_str()
                    .ok_or("invalid bundle path")?
                    .to_owned(),
            ),
        );
        settings.insert("bundle".into(), toml::Value::Table(pin));
    }
    if let Some(policy) = &bundle.policy_toml {
        let policy: toml::Table = toml::from_str(policy).map_err(|_| "invalid policy.toml")?;
        if let Some(preset) = policy
            .get("preset")
            .cloned()
            .or_else(|| bundle.manifest.preset.clone().map(toml::Value::String))
        {
            settings.insert("preset".into(), preset);
        }
        let mut experience = policy
            .get("experience")
            .and_then(toml::Value::as_table)
            .cloned()
            .unwrap_or_default();
        if let Some(scope) = &bundle.manifest.domain_scope {
            experience.insert(
                "active_domain_scope".into(),
                toml::Value::String(scope.clone()),
            );
        }
        settings.insert("experience".into(), toml::Value::Table(experience));
        for key in ["store", "store_path", "experience_store"] {
            settings.remove(key);
        }
    } else if !settings.contains_key("bundle") {
        return Ok(None);
    }
    toml::to_string_pretty(&settings)
        .map(|s| Some(s.into_bytes()))
        .map_err(|_| "invalid workspace settings".into())
}
