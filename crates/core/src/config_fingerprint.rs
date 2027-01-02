//! StandardTrajectory 2.1 hashes exactly the summary that consumers can inspect.
//! Keep this an allowlist. Serializing TurnConfig would include the request,
//! provider, sampling options, and host-specific paths.
use std::{collections::BTreeMap, path::Path};

use openharness_protocol::{PermissionManager, canonical_json_fingerprint};
use openharness_tools::SecretRedactor;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{TurnConfig, resolve_step_budget, valid_bundle_sha256};

fn sha256(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

// Permission patterns, command policies and closeout checks can contain arbitrary
// text. Keep order (last matching permission wins) but never publish that text.
fn private_digest(value: Value) -> String {
    canonical_json_fingerprint(&SecretRedactor.redact_value(&value).0)
}

impl TurnConfig {
    pub(crate) fn harness_config_summary(
        &self,
        permissions: &PermissionManager,
        system: Option<&str>,
    ) -> Value {
        let guard = &self.guard;
        let steps = resolve_step_budget(guard.complexity, guard.explicit_max_steps);
        let budget = self.effective_compaction_budget();
        let experience = &self.experience;
        // Adding positive zero normalizes -0.0 without rounding nonzero thresholds.
        let threshold = experience.min_similarity_threshold + 0.0;
        let files: Vec<_> = guard
            .closeout
            .required_files
            .iter()
            .map(|name| {
                let path = Path::new(name);
                if path.is_absolute() {
                    crate::path_to_string(path.strip_prefix(&self.workspace).unwrap_or(path))
                } else {
                    crate::path_to_string(path)
                }
            })
            .collect();

        // The verified map contains only bundle-relative IDs and the bytes
        // actually mounted for this turn. Never rediscover files on the host.
        let skills: BTreeMap<_, _> = self
            .skill_files
            .iter()
            .map(|(id, text)| (id, sha256(text)))
            .collect();
        let policy = self.command_policy.as_ref().map(|p| {
            json!({
                "enabled": p.enabled,
                "strict_disable_shell": p.strict_disable_shell,
                "default_action": p.default_action,
                "default_timeout_ms": p.default_timeout_ms,
                "max_output_bytes": p.max_output_bytes,
                "rule_count": p.rules.len(),
                "sha256": private_digest(json!(p)),
            })
        });

        let bundle = self
            .bundle_routing
            .as_ref()
            .map(|route| route.routed_bundle_sha256.as_str())
            .or(self.bundle_manifest_sha256.as_deref())
            .or(self.snapshot_sha256.as_deref())
            .filter(|s| valid_bundle_sha256(s));
        let mut summary = json!({
            "permission_ruleset": self.permission_ruleset,
            "strict": self.strict,
            "permission_rules_sha256": private_digest(json!(permissions.rules())),
            "max_steps": steps.max_steps,
            "turn_timeout_ms": self.turn_timeout_ms,
            "default_bash_timeout_ms": self.effective_bash_timeout_ms(),
            "max_before_finish_vetoes_per_turn": self.effective_max_vetoes(),
            "context_token_budget": budget.max_input_tokens,
            "compaction_high_watermark_tokens": budget.effective_high_watermark(),
            "compaction_low_watermark_tokens": budget.effective_low_watermark(),
            "compaction": {
                "reserved_output_tokens": budget.reserved_output_tokens,
                "recent_verbatim_turns": budget.recent_verbatim_turns,
                "summary_max_tokens": budget.summary_max_tokens,
                "compaction_trigger_ratio": budget.effective_trigger_ratio(),
            },
            "fold": self.fold,
            "guard": {
                "complexity": guard.complexity,
                "remaining_step_warn_threshold": guard.remaining_step_warn_threshold,
                "repeat_call_threshold": guard.effective_repeat_call_threshold(),
                "inspection_loop_threshold": guard.effective_inspection_loop_threshold(),
                "required_files_sha256": private_digest(json!(files)),
                "required_commands_sha256": private_digest(json!(guard.closeout.required_commands)),
            },
            "handover_hygiene": self.handover_hygiene,
            "command_policy": policy,
            "tool_surface": self.effective_tool_surface(),
            "system_prompt_sha256": sha256(system.unwrap_or_default()),
            "skills_sha256": canonical_json_fingerprint(&json!(skills)),
            "tool_descriptions_sha256": canonical_json_fingerprint(&json!(self.tool_descriptions)),
            "experience": {
                "enabled": experience.enabled,
                "top_k": experience.top_k,
                "min_similarity_threshold": threshold,
                "max_chars_per_item": experience.max_chars_per_item,
                "placement": experience.placement,
                "include_guardrail": experience.include_guardrail,
                "active_domain_scope_sha256": experience.active_domain_scope.as_deref().map(sha256),
                "embedding_sha256": experience.embedding.as_ref().map(|v| canonical_json_fingerprint(&json!(v))),
            },
            "bundle_sha256": bundle,
        });
        if let Some(route) = &self.bundle_routing {
            // Only the selected root-to-leaf chain matters. Scores, rejected
            // routes and quarantine history are request-specific.
            summary["lineage_sha256s"] = json!(
                route
                    .inheritance_chain_sha256s
                    .iter()
                    .filter(|s| valid_bundle_sha256(s))
                    .collect::<Vec<_>>()
            );
            summary["effective_sha256"] = json!(self.snapshot_sha256);
        }
        summary
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PermissionAction, PermissionRuleset, ToolSurface, permission_rule};
    use openharness_protocol::KernelProtection;
    use openharness_tools::CommandPolicy;

    fn config() -> TurnConfig {
        TurnConfig::new(
            std::env::temp_dir().join("workspace-a"),
            "session-a",
            "turn-a",
            "inspect",
        )
    }

    fn record(turn: &TurnConfig) -> KernelProtection {
        let p = turn.prepare_inputs(&turn.permissions(), 1).protection;
        assert!(valid_bundle_sha256(&p.harness_config_sha256));
        assert_eq!(
            p.harness_config_sha256,
            canonical_json_fingerprint(&p.harness_config_summary)
        );
        p
    }

    #[test]
    fn equivalent_resolved_defaults_and_repeated_starts_match() {
        let original = record(&config());
        let mut turn = config();
        assert_eq!(record(&turn), original);
        turn.default_bash_timeout_ms = Some(openharness_tools::DEFAULT_BASH_TIMEOUT_MS);
        turn.tool_surface = Some(turn.effective_tool_surface());
        turn.guard.explicit_max_steps = None; // guarded-fix and engineering both resolve to 24
        turn.set_context_budget(Some(32_000), Some(32_000), Some(20_000));
        assert_eq!(record(&turn), original);
        turn.guard.repeat_call_threshold = 1;
        turn.guard.inspection_loop_threshold = 0;
        let normalized = record(&turn);
        turn.guard.repeat_call_threshold = 2;
        turn.guard.inspection_loop_threshold = 2;
        assert_eq!(record(&turn), normalized);
        turn.experience.min_similarity_threshold = -0.0;
        let zero = record(&turn);
        turn.experience.min_similarity_threshold = 0.0;
        assert_eq!(record(&turn), zero);
    }

    #[test]
    fn request_identity_paths_provider_and_sampling_are_excluded() {
        let mut turn = config();
        let original = record(&turn);
        let check = |turn: &TurnConfig| {
            let p = turn.prepare_inputs(&turn.permissions(), 55).protection;
            assert_eq!(p.harness_config_summary, original.harness_config_summary);
            assert_eq!(p.harness_config_sha256, original.harness_config_sha256);
        };
        turn.session_id = "session-b".into();
        check(&turn);
        turn.workspace = std::env::temp_dir().join("workspace-b");
        check(&turn);
        turn.turn_id = "turn-b".into();
        turn.trace_id = Some("trace-b".into());
        turn.prompt = "another task".into();
        turn.experience_store = turn.workspace.join("private");
        turn.recalled_experience_ids.push("example".into());
        check(&turn);
        turn.model_id = "another-model".into();
        check(&turn);
        let mut provider = serde_json::from_value(json!({
            "provider":"openai","model":"another-model","temperature":0.75,
            "api_key":"fixture-only","base_url":"http://127.0.0.1:1",
            "max_output_tokens":777,"thinking":{"type":"enabled"},"reasoning_effort":"high"
        }))
        .expect("provider");
        turn.sync_generation(&mut provider);
        check(&turn);
        provider.base_url = Some("http://127.0.0.1:2".into());
        turn.sync_generation(&mut provider);
        check(&turn);
    }

    #[test]
    fn each_effective_setting_changes_its_own_summary_field_and_digest() {
        let mut base = config();
        base.command_policy = Some(CommandPolicy::default());
        base.set_context_budget(Some(32_000), Some(30_000), Some(18_000));
        let original = record(&base);
        let changed = |key: &str, edit: fn(&mut TurnConfig)| {
            let mut turn = base.clone();
            edit(&mut turn);
            let p = record(&turn);
            assert_ne!(
                original.harness_config_summary.pointer(key),
                p.harness_config_summary.pointer(key),
                "{key}"
            );
            assert_ne!(
                original.harness_config_sha256, p.harness_config_sha256,
                "{key}"
            );
        };
        changed("/max_steps", |t| t.set_budget(None, Some(7)));
        changed("/turn_timeout_ms", |t| t.turn_timeout_ms = Some(8_000));
        changed("/default_bash_timeout_ms", |t| {
            t.default_bash_timeout_ms = Some(900)
        });
        changed("/permission_ruleset", |t| {
            t.permission_ruleset = PermissionRuleset::Readonly
        });
        changed("/strict", |t| t.strict = false);
        changed("/context_token_budget", |t| {
            t.set_context_budget(Some(33_000), Some(30_000), Some(18_000))
        });
        changed("/compaction_high_watermark_tokens", |t| {
            t.set_context_budget(None, Some(28_000), Some(18_000))
        });
        changed("/compaction_low_watermark_tokens", |t| {
            t.set_context_budget(None, None, Some(17_000))
        });
        changed("/fold/max_bytes", |t| t.fold.max_bytes += 1);
        changed("/fold/max_lines", |t| t.fold.max_lines += 1);
        changed("/fold/max_line_chars", |t| t.fold.max_line_chars += 1);
        changed("/guard/repeat_call_threshold", |t| {
            t.guard.repeat_call_threshold += 1
        });
        changed("/guard/inspection_loop_threshold", |t| {
            t.guard.inspection_loop_threshold += 1
        });
        changed("/guard/remaining_step_warn_threshold", |t| {
            t.guard.remaining_step_warn_threshold += 1
        });
        changed("/guard/required_commands_sha256", |t| {
            t.guard.closeout.required_commands.push("verify".into())
        });
        changed("/command_policy/sha256", |t| {
            t.command_policy.as_mut().expect("policy").max_output_bytes += 1
        });
        changed("/tool_surface", |t| {
            t.tool_surface = Some(ToolSurface::Slim)
        });
        changed("/experience/enabled", |t| t.experience.enabled = true);
        changed("/experience/top_k", |t| t.experience.top_k += 1);
        changed("/experience/min_similarity_threshold", |t| {
            t.experience.min_similarity_threshold = 0.375
        });
        changed("/experience/max_chars_per_item", |t| {
            t.experience.max_chars_per_item += 1
        });
        changed("/bundle_sha256", |t| {
            t.bundle_manifest_sha256 = Some("b".repeat(64))
        });
        // Hold the snapshot digest fixed so it cannot mask a missing asset hash.
        changed("/system_prompt_sha256", |t| {
            t.system_prompt = Some("private".into())
        });
        changed("/skills_sha256", |t| {
            t.skill_files
                .insert("skills/a/SKILL.md".into(), "private".into());
        });
        changed("/tool_descriptions_sha256", |t| {
            t.tool_descriptions.insert("read".into(), "private".into());
        });
    }

    #[test]
    fn uses_real_permission_order_and_keeps_untrusted_text_out_of_the_summary() {
        let mut turn = config();
        turn.system_prompt = Some("private-prompt password=SampleFixture123".into());
        turn.guard
            .closeout
            .required_files
            .push(crate::path_to_string(&turn.workspace.join("private-file")));
        turn.guard
            .closeout
            .required_commands
            .push("private-command".into());
        turn.tool_descriptions
            .insert("read".into(), "private-description".into());
        turn.skill_files
            .insert("skills/private/SKILL.md".into(), "private-body".into());
        let mut permissions = turn.permissions();
        let allow = permission_rule("read", PermissionAction::Allow, Some("private-pattern"));
        let deny = permission_rule("read", PermissionAction::Deny, Some("private-pattern"));
        permissions.add_rule(allow.clone());
        permissions.add_rule(deny.clone());
        let p = turn.prepare_inputs(&permissions, 1).protection;
        let summary = &p.harness_config_summary;
        assert_ne!(
            summary["permission_rules_sha256"],
            record(&turn).harness_config_summary["permission_rules_sha256"]
        );
        let mut reversed = turn.permissions();
        reversed.add_rule(deny);
        reversed.add_rule(allow);
        assert_ne!(
            p.harness_config_sha256,
            turn.prepare_inputs(&reversed, 1)
                .protection
                .harness_config_sha256
        );
        for text in ["private", "workspace-a", "SampleFixture123"] {
            assert!(!summary.to_string().contains(text));
        }
        turn.system_prompt = Some("private-prompt password=DifferentFixture456".into());
        turn.guard.closeout.required_files = vec!["private-file".into()];
        assert_eq!(turn.prepare_inputs(&permissions, 1).protection, p);
    }
}
