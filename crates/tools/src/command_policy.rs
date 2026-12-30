//! Default-deny, argv-only cluster diagnostics and approved repairs.
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

pub const CLUSTER_EXEC_TOOL_ID: &str = "cluster_exec";
pub const DEFAULT_CLUSTER_EXEC_TIMEOUT_MS: u64 = 30_000;
pub const MAX_CLUSTER_EXEC_TIMEOUT_MS: u64 = 120_000;
pub const DEFAULT_CLUSTER_EXEC_MAX_OUTPUT_BYTES: usize = 512 * 1024;
const REGEX_SIZE_LIMIT_BYTES: usize = 256 * 1024;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandTier {
    AllowRead,
    AskRemediate,
    #[default]
    Deny,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct CommandPolicyRule {
    pub id: String,
    pub tier: CommandTier,
    /// Executable basename only (e.g. "kubectl", "nvidia-smi"). Paths with `/` or `\` are rejected.
    pub program: String,
    pub subcommand_prefix: Vec<String>,
    pub allowed_flags: BTreeSet<String>,
    /// Subset of `allowed_flags` that consume the immediately following argv element as their value.
    pub valued_flags: BTreeSet<String>,
    pub denied_flags: BTreeSet<String>,
    pub flag_value_regex: BTreeMap<String, String>,
    pub require_namespace: bool,
    pub namespace_regex: Option<String>,
    /// Positional regexes aligned with positional args after `subcommand_prefix`.
    pub positional_regex: Vec<String>,
    pub min_positional: usize,
    pub max_positional: usize,
    pub max_args: usize,
    pub description: Option<String>,
    pub risk_summary: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct CommandPolicy {
    pub enabled: bool,
    pub strict_disable_shell: bool,
    pub disabled_tools: BTreeSet<String>,
    /// Must be `CommandTier::Deny`; validated by `CommandPolicy::validate()`.
    pub default_action: CommandTier,
    pub default_timeout_ms: u64,
    pub max_output_bytes: usize,
    pub allowed_namespace_regex: Option<String>,
    pub denied_resources: BTreeSet<String>,
    pub denied_programs: BTreeSet<String>,
    pub rules: Vec<CommandPolicyRule>,
    /// Optional profile name for introspection ("k8s-triage" | "gpu-doctor" | "airgap-diag" | "custom").
    pub profile: Option<String>,
}

/// Structured, shell-free request payload accepted by `cluster_exec`.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ClusterExecRequest {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub workdir: Option<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub reason: Option<String>,
}

/// Canonicalized command after passing policy preflight; feeds both execve and EffectReceipt.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct NormalizedClusterCommand {
    pub rule_id: String,
    pub tier: CommandTier,
    pub program: String,
    pub argv: Vec<String>,
    /// Relative normalized working directory inside workspace (empty string for workspace root).
    pub rel_workdir: String,
    /// Human-readable preview (shell-escaped display only, NEVER passed to a shell).
    pub display_command: String,
    /// Deterministic SHA-256 hex digest over `(program, argv, rel_workdir)` for EffectReceipt idempotency.
    pub cmd_hash: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum CommandPolicyDecision {
    AllowRead {
        normalized: NormalizedClusterCommand,
    },
    AskRemediate {
        normalized: NormalizedClusterCommand,
        risk_summary: String,
    },
    Deny {
        code: &'static str,
        reason: String,
        rule_id: Option<String>,
    },
}

const DENIED_RESOURCES: &[&str] = &[
    "secret",
    "secrets",
    "secrets.v1",
    "sec",
    "serviceaccount",
    "serviceaccounts",
    "sa",
    "clusterrole",
    "clusterroles",
    "clusterrolebinding",
    "clusterrolebindings",
    "tokenreview",
    "tokenreviews",
];
const DENIED_PROGRAMS: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "dash",
    "ksh",
    "fish",
    "cmd",
    "powershell",
    "python",
    "python3",
    "perl",
    "ruby",
    "node",
    "lua",
    "php",
    "awk",
    "curl",
    "wget",
    "nc",
    "ncat",
    "netcat",
    "socat",
    "ssh",
    "scp",
    "sftp",
    "rsync",
    "ftp",
    "telnet",
    "sudo",
    "su",
    "doas",
    "rm",
    "rmdir",
    "dd",
    "mkfs",
    "chmod",
    "chown",
    "kill",
    "pkill",
    "killall",
    "mount",
    "umount",
    "iptables",
    "nft",
    "chroot",
    "nsenter",
    "docker",
    "crictl",
    "ctr",
];

const NAMESPACES: &str = "^(default|prod-[a-z0-9-]+|staging-[a-z0-9-]+)$";
const NAME: &str = "^[a-z0-9][a-z0-9.-]{0,62}$";
const RESOURCE: &str = "^(pods?|deployments?|replicasets?|statefulsets?|daemonsets?|services?|endpoints?|ingresses?|events?|nodes?|configmaps?|hpa|horizontalpodautoscalers?|jobs?|cronjobs?)(/[a-z0-9][a-z0-9.-]{0,62})?$";
const KUBE_DENIED: &str = "-A --all-namespaces --raw --kubeconfig --token --server --certificate-authority --client-certificate --client-key --as --as-group --as-uid --all --force";

fn words(text: &str) -> BTreeSet<String> {
    text.split_whitespace().map(String::from).collect()
}

impl Default for CommandPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            strict_disable_shell: true,
            disabled_tools: BTreeSet::new(),
            default_action: CommandTier::Deny,
            default_timeout_ms: DEFAULT_CLUSTER_EXEC_TIMEOUT_MS,
            max_output_bytes: DEFAULT_CLUSTER_EXEC_MAX_OUTPUT_BYTES,
            allowed_namespace_regex: None,
            denied_resources: DENIED_RESOURCES.iter().map(|s| s.to_string()).collect(),
            denied_programs: DENIED_PROGRAMS.iter().map(|s| s.to_string()).collect(),
            rules: Vec::new(),
            profile: None,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct PolicyNarrowingOverride {
    pub allowed_namespaces: Option<Vec<String>>,
    pub disabled_tools: BTreeSet<String>,
    pub disabled_rules: BTreeSet<String>,
    pub default_timeout_ms: Option<u64>,
    pub max_output_bytes: Option<usize>,
}

fn valid_program(p: &str) -> bool {
    !p.is_empty()
        && p != "."
        && !p.contains("..")
        && p.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
}

fn anchored(pat: &str) -> Result<Regex, String> {
    RegexBuilder::new(&format!(r"\A(?:{pat})\z"))
        .size_limit(REGEX_SIZE_LIMIT_BYTES)
        .dfa_size_limit(REGEX_SIZE_LIMIT_BYTES)
        .build()
        .map_err(|_| "invalid or oversized policy regex".into())
}
fn matches_pattern(pat: &str, value: &str) -> bool {
    anchored(pat).is_ok_and(|re| re.is_match(value))
}

impl CommandPolicy {
    pub fn for_profile(profile: &str) -> Option<Self> {
        match profile {
            "k8s-triage" => Some(Self::k8s_triage_default()),
            "gpu-doctor" => Some(Self::gpu_doctor_default()),
            "airgap-diag" => Some(Self::airgap_diag_default()),
            _ => None,
        }
    }

    pub fn from_toml_str(raw: &str) -> Result<Self, String> {
        let doc: toml::Value = toml::from_str(raw).map_err(|_| "invalid policy TOML")?;
        let policy: Self = doc
            .get("command_policy")
            .cloned()
            .unwrap_or(doc)
            .try_into()
            .map_err(|_| "invalid command policy")?;
        policy.validate()?;
        Ok(policy)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.default_action != CommandTier::Deny
            || !(500..=MAX_CLUSTER_EXEC_TIMEOUT_MS).contains(&self.default_timeout_ms)
            || !(1..=crate::DEFAULT_SUBPROCESS_MAX_CAPTURE_BYTES).contains(&self.max_output_bytes)
        {
            return Err("policy requires default deny and bounded timeout/output".into());
        }
        if let Some(p) = &self.allowed_namespace_regex {
            anchored(p)?;
        }
        let mut ids = BTreeSet::new();
        for rule in &self.rules {
            if rule.id.trim().is_empty()
                || !ids.insert(&rule.id)
                || !valid_program(&rule.program)
                || !rule.valued_flags.is_subset(&rule.allowed_flags)
                || !rule
                    .flag_value_regex
                    .keys()
                    .all(|k| rule.valued_flags.contains(k))
                || rule.min_positional > rule.max_positional
                || rule.max_positional > rule.positional_regex.len()
                || rule
                    .subcommand_prefix
                    .iter()
                    .any(|s| s.starts_with('-') || s.is_empty())
                || rule
                    .allowed_flags
                    .iter()
                    .any(|f| !f.starts_with('-') || f == "--" || f.contains('='))
                || (rule.tier != CommandTier::Deny
                    && rule.max_args < rule.subcommand_prefix.len() + rule.min_positional)
            {
                return Err(
                    "invalid policy rule, duplicate id or inconsistent argument constraints".into(),
                );
            }
            for pat in rule
                .namespace_regex
                .iter()
                .chain(&rule.positional_regex)
                .chain(rule.flag_value_regex.values())
            {
                anchored(pat)?;
            }
        }
        Ok(())
    }

    pub fn is_tool_disabled(&self, name: &str) -> bool {
        self.enabled
            && ((self.strict_disable_shell
                && matches!(
                    name,
                    "bash" | crate::CUSTOM_TOOL_ID | crate::LIFECYCLE_HOOK_TOOL_ID
                ))
                || self.disabled_tools.contains(name)
                || (self.profile.as_deref() == Some("airgap-diag")
                    && matches!(name, "memory_write" | "todowrite")))
    }

    pub fn merge_tighter(&self, requested: &PolicyNarrowingOverride) -> Result<Self, String> {
        let mut next = self.clone();
        if let Some(ns) = &requested.allowed_namespaces {
            if ns.is_empty()
                || ns.iter().any(|n| {
                    n.is_empty()
                        || self
                            .allowed_namespace_regex
                            .as_ref()
                            .is_some_and(|p| !matches_pattern(p, n))
                })
            {
                return Err("namespace outside host policy".into());
            }
            next.allowed_namespace_regex = Some(format!(
                "^({})$",
                ns.iter()
                    .map(|s| regex::escape(s))
                    .collect::<Vec<_>>()
                    .join("|")
            ));
        }
        next.disabled_tools
            .extend(requested.disabled_tools.iter().cloned());
        // Removing a specific prefix could expose a broader matching rule.
        // Keep a deny rule in its place.
        for rule in &mut next.rules {
            if requested.disabled_rules.contains(&rule.id) {
                rule.tier = CommandTier::Deny;
            }
        }
        next.default_timeout_ms = requested
            .default_timeout_ms
            .unwrap_or(self.default_timeout_ms);
        next.max_output_bytes = requested.max_output_bytes.unwrap_or(self.max_output_bytes);
        if next.default_timeout_ms > self.default_timeout_ms
            || next.max_output_bytes > self.max_output_bytes
        {
            return Err("cannot increase host limits".into());
        }
        next.validate()?;
        Ok(next)
    }

    pub fn evaluate_input(&self, input: &Value, rel_workdir: &str) -> CommandPolicyDecision {
        match serde_json::from_value(input.clone()) {
            Ok(req) => self.evaluate(&req, rel_workdir),
            Err(_) => deny("invalid_cluster_request", None),
        }
    }

    pub fn evaluate(&self, req: &ClusterExecRequest, rel_workdir: &str) -> CommandPolicyDecision {
        if !self.enabled {
            return deny("command_policy_disabled", None);
        }
        if !valid_program(&req.program) {
            return deny("invalid_program", None);
        }
        if req.workdir.as_deref().is_some_and(|dir| {
            let path = std::path::Path::new(dir);
            path.is_absolute()
                || dir.chars().any(char::is_control)
                || path
                    .components()
                    .any(|part| part == std::path::Component::ParentDir)
        }) {
            return deny("invalid_workdir", None);
        }
        let program = req.program.to_ascii_lowercase();
        if DENIED_PROGRAMS.contains(&program.as_str()) || self.denied_programs.contains(&program) {
            return deny("denied_program", None);
        }
        for arg in &req.args {
            if arg.chars().any(char::is_control) {
                return deny("control_char_in_arg", None);
            }
            if arg.contains(['|', ';', '>', '<', '&', '`']) || arg.contains("$(") {
                return deny("shell_metachar_rejected", None);
            }
        }
        if req.args.iter().any(|s| s == "--") {
            return deny("end_of_options_disallowed", None);
        }
        if program == "kubectl"
            && req.args.iter().any(|arg| {
                let Some(value) = arg
                    .strip_prefix("--raw=")
                    .or_else(|| (!arg.starts_with('-')).then_some(arg.as_str()))
                else {
                    return false;
                };
                value.split([',', '/']).any(|part| {
                    let p = part.to_ascii_lowercase();
                    let base = p.split('.').next().unwrap_or_default();
                    base == "all"
                        || DENIED_RESOURCES.contains(&base)
                        || self.denied_resources.contains(base)
                        || self.denied_resources.contains(&p)
                })
            })
        {
            return deny("sensitive_resource_denied", None);
        }
        let candidates = self
            .rules
            .iter()
            .filter(|r| r.program == req.program && req.args.starts_with(&r.subcommand_prefix));
        if let Some(rule) = candidates.clone().find(|r| r.tier == CommandTier::Deny) {
            return deny("denied_by_rule", Some(rule));
        }
        let Some(rule) = candidates.max_by_key(|r| r.subcommand_prefix.len()) else {
            return deny("no_matching_policy_rule", None);
        };
        if let Err(code) = rule.check_args(&req.args, self.allowed_namespace_regex.as_deref()) {
            return deny(code, Some(rule));
        }
        let canonical = json!({"program":req.program,"argv":req.args,"rel_workdir":rel_workdir});
        let digest = Sha256::new()
            .chain_update(b"openharness.cluster_cmd.v1\0")
            .chain_update(canonical.to_string())
            .finalize();
        let normalized = NormalizedClusterCommand {
            rule_id: rule.id.clone(),
            tier: rule.tier,
            program: req.program.clone(),
            argv: req.args.clone(),
            rel_workdir: rel_workdir.into(),
            cmd_hash: format!("{digest:x}"),
            display_command: std::iter::once(&req.program)
                .chain(&req.args)
                .map(|s| {
                    if !s.is_empty()
                        && s.bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b"-_.,/:=@".contains(&c))
                    {
                        s.clone()
                    } else {
                        format!("{s:?}")
                    }
                })
                .collect::<Vec<_>>()
                .join(" "),
        };
        match rule.tier {
            CommandTier::AllowRead => CommandPolicyDecision::AllowRead { normalized },
            CommandTier::AskRemediate => CommandPolicyDecision::AskRemediate {
                normalized,
                risk_summary: rule.risk_summary.clone().unwrap_or_else(||
                   "Changes cluster state. Verify the target before approving this at-most-once action.".into()
                ),
            },
            CommandTier::Deny => deny("denied_by_rule", Some(rule)),
        }
    }
}

fn deny(code: &'static str, rule: Option<&CommandPolicyRule>) -> CommandPolicyDecision {
    CommandPolicyDecision::Deny {
        code,
        reason: format!("Command policy denied this request ({code})"),
        rule_id: rule.map(|r| r.id.clone()),
    }
}

impl CommandPolicyRule {
    fn check_args(&self, args: &[String], global_ns: Option<&str>) -> Result<(), &'static str> {
        let mut positional = vec![];
        let mut ns = None;
        let mut rest = args[self.subcommand_prefix.len()..]
            .iter()
            .map(String::as_str);
        while let Some(arg) = rest.next() {
            if !arg.starts_with('-') {
                positional.push(arg);
                continue;
            }
            let (flag, inline) = if arg.starts_with("--") {
                arg.split_once('=')
                    .map_or((arg, None), |(k, v)| (k, Some(v)))
            } else {
                (arg, None)
            };
            if self.denied_flags.contains(flag) {
                return Err("denied_flag");
            }
            if !self.allowed_flags.contains(flag) {
                return Err(if !flag.starts_with("--") && flag.len() > 2 {
                    "bundled_or_unknown_flag"
                } else {
                    "flag_not_allowed"
                });
            }
            if !self.valued_flags.contains(flag) {
                if inline.is_some() {
                    return Err("unexpected_flag_value");
                }
                continue;
            }
            let value = inline
                .or_else(|| rest.next())
                .filter(|s| !s.is_empty() && !s.starts_with('-'))
                .ok_or("missing_flag_value")?;
            if self
                .flag_value_regex
                .get(flag)
                .is_some_and(|p| !matches_pattern(p, value))
            {
                return Err("flag_value_not_allowed");
            }
            if self.program.eq_ignore_ascii_case("kubectl")
                && matches!(flag, "-n" | "--namespace")
                && ns.replace(value).is_some()
            {
                return Err("duplicate_namespace_flag");
            }
        }
        if self.require_namespace && ns.is_none() {
            return Err("namespace_required");
        }
        if let Some(value) = ns {
            for pat in [global_ns, self.namespace_regex.as_deref()]
                .into_iter()
                .flatten()
            {
                if !matches_pattern(pat, value) {
                    return Err("namespace_not_allowed");
                }
            }
        }
        if args.len() > self.max_args
            || !(self.min_positional..=self.max_positional).contains(&positional.len())
        {
            return Err("invalid_argument_count");
        }
        for (i, value) in positional.iter().enumerate() {
            if value.contains(['*', '?'])
                || !self
                    .positional_regex
                    .get(i)
                    .is_some_and(|p| matches_pattern(p, value))
            {
                return Err("positional_not_allowed");
            }
        }
        Ok(())
    }
}

fn read_rule(
    id: &str,
    program: &str,
    prefix: &str,
    flags: &str,
    valued: &str,
    denied: &str,
) -> CommandPolicyRule {
    let mut allowed_flags = words(flags);
    let valued_flags = words(valued);
    allowed_flags.extend(valued_flags.iter().cloned());
    CommandPolicyRule {
        id: id.into(),
        tier: CommandTier::AllowRead,
        program: program.into(),
        subcommand_prefix: prefix.split_whitespace().map(String::from).collect(),
        allowed_flags,
        valued_flags,
        denied_flags: words(denied),
        max_args: 16,
        ..Default::default()
    }
}
impl CommandPolicyRule {
    fn restrict(&mut self, flags: &str, pattern: &str) {
        for flag in flags.split_whitespace() {
            self.flag_value_regex.insert(flag.into(), pattern.into());
        }
    }
    fn positional(&mut self, min: usize, patterns: &[&str]) {
        self.positional_regex = patterns.iter().map(|s| s.to_string()).collect();
        self.min_positional = min;
        self.max_positional = patterns.len();
    }
}

impl CommandPolicy {
    pub fn k8s_triage_default() -> Self {
        let mut rules = Vec::new();
        for (verb, flags, valued) in [
            (
                "get",
                "--show-labels",
                "-o --output -l --selector --field-selector --sort-by",
            ),
            ("describe", "", "-l --selector"),
            (
                "logs",
                "-p --previous --timestamps --all-containers",
                "-c --container --tail --since --limit-bytes",
            ),
            ("events", "", "--for --types"),
            ("top", "--containers", "-l --selector --sort-by"),
        ] {
            let mut r = read_rule(
                &format!("k8s_read_{verb}"),
                "kubectl",
                verb,
                flags,
                &format!("-n --namespace {valued}"),
                KUBE_DENIED,
            );
            r.require_namespace = true;
            r.namespace_regex = Some(NAMESPACES.into());
            if r.valued_flags.contains("-l") {
                r.restrict("-l --selector", r"[a-zA-Z0-9_./=!(), -]+");
            }
            match verb {
                "get" | "describe" => {
                    r.positional(1, &[RESOURCE, NAME]);
                    if verb == "get" {
                        r.restrict("-o --output", "wide|name|json|yaml");
                        r.restrict("--field-selector", r"[a-zA-Z0-9_./=!, -]+");
                        r.restrict("--sort-by", r"\.[a-zA-Z0-9_.-]+");
                    }
                }
                "logs" => {
                    let target = "((pods?|deployments?|statefulsets?|daemonsets?|jobs?)/)?[a-z0-9][a-z0-9.-]{0,62}";
                    r.positional(1, &[target]);
                    r.restrict("-c --container", NAME);
                    r.restrict("--tail --limit-bytes", "[0-9]{1,8}");
                    r.restrict("--since", "[0-9]{1,6}[smh]");
                }
                "events" => {
                    r.restrict("--for", RESOURCE);
                    r.restrict("--types", "Normal|Warning|Normal,Warning");
                }
                _ => {
                    r.positional(1, &["pods?|nodes?", NAME]);
                    r.restrict("--sort-by", "cpu|memory");
                }
            }
            rules.push(r);
        }
        for (verb, summary) in [
            (
                "restart",
                "Restarts pods in this workload. Verify availability before approving.",
            ),
            (
                "undo",
                "Rolls this workload back to a previous revision. Verify the target before approving.",
            ),
        ] {
            let mut r = read_rule(
                &format!("k8s_rollout_{verb}"),
                "kubectl",
                &format!("rollout {verb}"),
                "",
                "-n --namespace",
                KUBE_DENIED,
            );
            r.tier = CommandTier::AskRemediate;
            r.require_namespace = true;
            r.namespace_regex = Some("^(prod-[a-z0-9-]+|staging-[a-z0-9-]+)$".into());
            r.max_args = 6;
            r.positional(
                1,
                &["(deployment|statefulset|daemonset)/[a-z0-9][a-z0-9-]{0,62}"],
            );
            r.risk_summary = Some(summary.into());
            rules.push(r);
        }
        let mut cordon = read_rule("k8s_cordon_node", "kubectl", "cordon", "", "", KUBE_DENIED);
        cordon.tier = CommandTier::AskRemediate;
        cordon.positional(1, &[NAME]);
        cordon.risk_summary =
            Some("Prevents new pods from scheduling on this node. Verify cluster capacity.".into());
        rules.push(cordon);
        for verb in "delete exec apply edit patch cp port-forward proxy drain".split_whitespace() {
            let mut r = read_rule(&format!("k8s_deny_{verb}"), "kubectl", verb, "", "", "");
            r.tier = CommandTier::Deny;
            rules.push(r);
        }
        Self {
            profile: Some("k8s-triage".into()),
            disabled_tools: words("bash"),
            allowed_namespace_regex: Some(NAMESPACES.into()),
            rules,
            ..Default::default()
        }
    }
    pub fn gpu_doctor_default() -> Self {
        let mut policy = Self::k8s_triage_default();
        policy.profile = Some("gpu-doctor".into());
        policy.rules.retain(|r| r.id != "k8s_rollout_undo");
        for rule in &mut policy.rules {
            if rule.id == "k8s_rollout_restart" {
                rule.positional(1, &["deployment/[a-z0-9][a-z0-9-]{0,62}"]);
            }
        }
        let denied = "-r --gpu-reset -pm --persistence-mode -pl --power-limit -ac --applications-clocks -lgc --lock-gpu-clocks -lmc --lock-memory-clocks -rgc -rmc -c --compute-mode --ecc-config -mig --mig-mode -drain";
        let mut gpu = read_rule(
            "gpu_query",
            "nvidia-smi",
            "",
            "-q -L --list-gpus -x",
            "--query-gpu --query-compute-apps --format -i --id",
            denied,
        );
        gpu.restrict("--query-gpu --query-compute-apps", "[a-zA-Z0-9_.,-]+");
        gpu.restrict("--format", "csv(,noheader)?(,nounits)?");
        gpu.restrict("-i --id", "[a-zA-Z0-9:.,-]+");
        let mut kernel = read_rule(
            "gpu_kernel",
            "dmesg",
            "",
            "-T --ctime --nopager",
            "--time-format -l --level",
            "-c -C --clear --read-clear -n --console-level -D -E -F",
        );
        kernel.restrict("--time-format", "iso|reltime");
        kernel.restrict("-l --level", "[a-z0-9,+]+");
        let mut df = read_rule("gpu_disk", "df", "", "-h -i -T -P", "", "");
        df.positional(0, &[r"/dev/shm|\.|[a-zA-Z0-9_-]+(/[a-zA-Z0-9_-]+)*"]);
        policy.rules.extend([
            gpu,
            read_rule("gpu_topo", "nvidia-smi", "topo", "-m", "", denied),
            read_rule("gpu_nvlink", "nvidia-smi", "nvlink", "-s", "", denied),
            kernel,
            df,
        ]);
        policy
    }
    pub fn airgap_diag_default() -> Self {
        Self {
            profile: Some("airgap-diag".into()),
            disabled_tools: words("bash web_fetch write edit"),
            rules: vec![read_rule("airgap_disk", "df", "", "-h -i -T", "", "")],
            ..Default::default()
        }
    }
}

impl CommandPolicy {
    /// A workspace can supply its own rules, while the selected scenario keeps
    /// its mandatory tool restrictions even when omitted from the TOML.
    pub fn for_configuration(
        preset: Option<&str>,
        configured: Option<Self>,
    ) -> Result<Option<Self>, String> {
        let base = preset.and_then(Self::for_profile);
        let Some(mut policy) = configured.or_else(|| base.clone()) else {
            return Ok(None);
        };
        if let Some(required) = base {
            if !policy.enabled
                || !policy.strict_disable_shell
                || policy
                    .profile
                    .as_deref()
                    .is_some_and(|p| p != preset.unwrap_or_default() && p != "custom")
            {
                return Err("configuration conflicts with cluster preset".into());
            }
            policy.disabled_tools.extend(required.disabled_tools);
            policy.profile = required.profile;
            if policy.allowed_namespace_regex.is_none() {
                policy.allowed_namespace_regex = required.allowed_namespace_regex;
            }
            if preset == Some("airgap-diag")
                && policy.rules.iter().any(|r| {
                    r.tier != CommandTier::Deny
                        && (r.tier != CommandTier::AllowRead
                            || r.program != "df"
                            || !r.subcommand_prefix.is_empty()
                            || r.max_positional != 0
                            || !r.allowed_flags.is_subset(&words("-h -i -T"))
                            || !r.valued_flags.is_empty())
                })
            {
                return Err("airgap-diag only supports local disk queries".into());
            }
        }
        policy.validate()?;
        Ok(Some(policy))
    }
}
