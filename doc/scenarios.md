# Scenario Playbooks: CLI, Web Studio & 5-Line Embed SDKs

OpenHarness provides eight scenario presets across its CLI (`openharness`), single-file interactive Web Console (`crates/http/assets/studio.html`), and zero-dependency Python / TypeScript client SDKs (`sdk/python/openharness.py`, `sdk/ts/openharness.ts`).

| Preset ID | Scenario | Permissions | Complexity Budget | Output Folding | Key Guardrails |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `open-evolve` | Default tool building and verification | `full` | `multi_file` (48 steps) | 16 KiB / 200 lines | 128k/80k compaction and workspace cleanup |
| `coding-sandbox` | Externally isolated coding | `full` | `multi_file` (48 steps) | 16 KiB / 200 lines | Coding prompt and Git hygiene check |
| `repo-doctor` | Repository security & health check | `readonly` | `inspection` (12 steps) | 16 KiB / 200 lines | Workspace path boundary, automatic secret redaction |
| `guarded-fix` | Controlled bugfix with inline approval | `plan_only` | `engineering` (24 steps) | 16 KiB / 200 lines | Auto-allow reads, pause writes/commands for approval, `required_commands` closeout |
| `log-triage` | Multi-thousand-line error log triage | `readonly` | `inspection` (12 steps) | 8 KiB / 120 lines | Compact folding, `8192` token budget and paginated artifact slices |
| `k8s-triage` | Kubernetes workload diagnosis | `plan_only` | `engineering` (16 steps) | 8 KiB / 120 lines | Namespaced inspections and approval for targeted recovery |
| `gpu-doctor` | GPU and node diagnosis | `plan_only` | `engineering` (16 steps) | 8 KiB / 120 lines | Restricted GPU queries and approval for node isolation |
| `airgap-diag` | Local logs and disk usage | `readonly` | `inspection` (14 steps) | 8 KiB / 120 lines | Disables shell, web fetch and file edits |

---

## Quick Setup

Use an isolated workspace with the default `open-evolve` preset. For manual approval use `openharness serve --strict`. Use `openharness init --strict` to persist this choice.

```bash
cargo build --release --bin openharness
./target/release/openharness serve --host 127.0.0.1 --port 8787 --workspace .
```

- **Web Studio Console**: Open `http://127.0.0.1:8787/` in your browser (or open `crates/http/assets/studio.html` directly and point **Endpoint** to any running `openharness serve` address and optional `--auth-token`).
- **Offline End-to-End Demos & Chaos Benchmark (No API Key Required)**:
  ```bash
  python3 examples/03_guarded_repo_bugfix.py
  python3 examples/04_kill9_chaos_recovery_benchmark.py --rounds 20
  ```

---

## 1. Repo Doctor (`repo-doctor`)

Scans directory layout, risky configs, and bug hazards strictly in read-only mode. Any path traversal outside `--workspace` is blocked at the boundary layer, and credentials in `.env` or config files (`sk-...`, `ghp_...`, `AKIA...`, PEM keys, URL credentials) are scrubbed to `[REDACTED:...]` before reaching the model.

### CLI

```bash
openharness run "Scan repository structure, config hazards, and error-handling gaps" \
  --workspace . \
  --preset repo-doctor \
  --complexity inspection
```

### Web Studio

1. Click the **Repo Doctor / 代码仓安全体检** card at the top of Studio (`readonly · inspection`).
2. Click **Launch / 一键启动** (or tweak the pre-filled prompt and press `Cmd/Ctrl + Enter`).
3. Watch live SSE tool calls in the center timeline and check **Secrets Redacted** in the bottom status bar and right-hand guardrail drawer.

### 5-Line Python / TypeScript SDK

**Python** (`sdk/python/openharness.py`):

```python
from openharness import OpenHarnessClient

client = OpenHarnessClient("http://127.0.0.1:8787")
turn = client.run_with_approval(
    "Scan repository structure and configuration risks (read-only).",
    preset="repo-doctor",
)
print(turn["status"], turn["answer"])
```

**TypeScript** (`sdk/ts/openharness.ts`):

```ts
import { OpenHarnessClient } from "./sdk/ts/openharness";

const client = new OpenHarnessClient("http://127.0.0.1:8787");
const turn = await client.runWithApproval(
  "Scan repository structure and configuration risks (read-only).",
  { preset: "repo-doctor" },
);
console.log(turn.status, turn.answer);
```

---

## 2. Guarded Bugfix (`guarded-fix`)

Allows read-only inspection (`read`, `grep`, `glob`, `ls`) automatically, pauses the turn whenever the model attempts to mutate files (`write`, `edit`) or execute commands (`bash`), and enforces `required_commands` closeout verification so the agent cannot claim completion before tests pass.

### CLI

```bash
# Interactive or CI-trusted headless run (--yes approves `ask` rules automatically)
openharness run "Fix the off-by-one boundary bug in pricing.py and run unit tests" \
  --workspace . \
  --preset guarded-fix \
  --complexity engineering \
  --yes
```

### Web Studio

1. Select **Guarded Bugfix / 受控补丁修复** (`plan_only · approval`) and optionally fill in **Required Tests** (e.g. `cargo test` or `python3 -m unittest`).
2. Start the turn. When the model proposes a file write or test command, an amber **Pending Tool Approval** card appears inline in the conversation stream with the formatted JSON arguments.
3. Click **Approve / 批准执行** (or **Deny / 拒绝** with an optional reason) — Studio posts `POST /v1/turns/{turn_id}/approvals/{request_id}` and resumes the live SSE stream from the exact `Last-Event-ID` cursor.

### 5-Line Python / TypeScript SDK

**Python**:

```python
from openharness import OpenHarnessClient

client = OpenHarnessClient("http://127.0.0.1:8787")
turn = client.run_with_approval(
    "Fix the boundary bug in pricing.py and run unit tests.",
    preset="guarded-fix",
    required_commands=["python3 -m unittest test_pricing.py"],
    on_approval=lambda req: req["tool_name"] in {"write", "edit", "bash"},
)
print(turn["closeout_status"], turn["answer"])
```

**TypeScript**:

```ts
import { OpenHarnessClient } from "./sdk/ts/openharness";

const client = new OpenHarnessClient("http://127.0.0.1:8787");
const turn = await client.runWithApproval("Fix the boundary bug in pricing.py and run tests.", {
  preset: "guarded-fix",
  required_commands: ["npm test"],
  onApproval: async (req) => ["write", "edit", "bash"].includes(req.tool_name),
});
console.log(turn.closeout_status, turn.answer);
```

---

## 3. Incident Log Triage (`log-triage`)

Keeps multi-thousand-line crash dumps and service logs from blowing up prompt context. `ContextPack` folds tool outputs exceeding `8 KiB` (`120` lines) into a head/tail digest while persisting the full raw output as a content-addressed session artifact (`art_...`) that you or your host app can paginate line-by-line.

### CLI

```bash
openharness run "Isolate the first root-cause stack trace in incident.log" \
  --workspace /var/log/my-service \
  --preset log-triage

# Inspect folded artifacts recorded for a session
openharness session list --workspace /var/log/my-service
openharness session artifacts <session_id> --workspace /var/log/my-service
```

### Web Studio

1. Click **Incident Log Triage / 大日志故障排障** (`readonly · 8 KiB fold`).
2. When `tool/output_folded` fires in the stream, click **Inspect Slice →** on the event row (or pick any artifact under **Folded Output Artifacts** in the right drawer).
3. Browse line-numbered raw log pages (`GET /v1/sessions/{sid}/artifacts/{aid}?offset=0&limit=100`) using `‹` / `›` or jumping directly to a line offset.

### Python / TypeScript SDK (With Paginated Artifact Readback)

**Python**:

```python
from openharness import OpenHarnessClient

client = OpenHarnessClient("http://127.0.0.1:8787")
turn = client.run_with_approval("Pinpoint the first root-cause error in incident.log", preset="log-triage")
for art in turn["folded_artifacts"]:
    page = client.read_artifact(turn["session_id"], art["artifact_id"], offset=0, limit=100)
    print(f"--- {art['artifact_id']} ({page['total_lines']} lines) ---\n{page['content']}")
```

**TypeScript**:

```ts
import { OpenHarnessClient } from "./sdk/ts/openharness";

const client = new OpenHarnessClient("http://127.0.0.1:8787");
const turn = await client.runWithApproval("Pinpoint the first root-cause error in incident.log", {
  preset: "log-triage",
});
for (const art of turn.folded_artifacts) {
  const page = await client.readArtifact(turn.session_id, art.artifact_id, 0, 100);
  console.log(art.artifact_id, page.total_lines, page.content);
}
```

---

## Cluster diagnostics

### Kubernetes workload triage

Start in a fresh workspace. This creates a local policy template and deployment examples without applying anything to a cluster.

```bash
openharness init --preset k8s-triage --namespace prod-app
openharness doctor --format json
openharness serve --host 127.0.0.1 --port 8787
```

Review `.openharness.toml` and `deploy/k8s/openharness-k8s-triage-{rbac,pod}.yaml`. The RBAC file creates a ServiceAccount, Role and RoleBinding. It excludes `secrets` and `pods/exec`. Remove the workload `patch` rule for read-only deployments. The Pod runs as a non-root user with `readOnlyRootFilesystem: true`. Supply a trusted image with the allowed tools, the `openharness-config` ConfigMap and the `openharness-gateway` Secret. The sample session volume uses `emptyDir`. Use persistent storage if receipts must survive Pod replacement.

`--namespace` sets the namespace in the deployment examples. To bind the host to that namespace, set `allowed_namespace_regex = "^prod-app$"` in the generated `[command_policy]` table and check the individual rule patterns. The built-in read rules accept `default` and names matching the `prod-` or `staging-` patterns. Rollout recovery requires a matching production or staging namespace.

In Studio, check the policy badge and ask for events and logs for a specific workload in `prod-app`. The model uses structured `cluster_exec` arguments such as `{"program":"kubectl","args":["get","pods","-n","prod-app"]}`. Read operations fetch current state. A rollout restart or undo pauses for approval. Inspect the rule, argument preview and risk summary before deciding. The policy counter tracks blocked commands even with `full` permissions.

Approved remediation uses a receipt keyed by session, turn and normalized command hash. A committed result is reused within the same turn. If a crash leaves only a claim, `AmbiguousInFlight` requires checking the cluster before deciding whether to issue a new command. A new turn has a new receipt scope.

### GPU diagnostics

Use `openharness init --preset gpu-doctor --namespace prod-app` in a separate workspace. Ask for GPU inventory, topology, kernel messages and disk pressure. The GPU profile permits selected `nvidia-smi`, `dmesg` and `df` queries. The deployment adds cluster-wide node reads. Node patch permission for `cordon` is commented out. Approval cannot grant missing Kubernetes privileges.

### Offline diagnostics

Use `openharness init --preset airgap-diag` for a workspace with local incident logs. Ask for a trace ID or severity window with `log_window` and check disk capacity using `df`. The preset generates no Kubernetes resources. Configure a local model endpoint and restrict network access in the deployment for an isolated environment.

### Policy-aware SDK calls

Python and TypeScript both accept underscore aliases for the three new preset names. The host, session and turn restrictions are cumulative. See the [Sidecar policy contract](sidecar-api.md#get-v1policy) for the HTTP 403 response.

```python
from openharness import OpenHarnessClient

client = OpenHarnessClient("http://127.0.0.1:8787")
policy = client.get_policy()
if not policy.get("host_locked") or policy.get("profile") != "k8s-triage":
    raise RuntimeError("Expected a locked Kubernetes sidecar")
turn = client.run_with_approval(
    "Inspect events in prod-app and summarize the first failure.",
    command_policy_profile="k8s-triage", allowed_namespaces=["prod-app"],
)
print(turn["kernel_protection"]["policy_blocked_commands"])
```

```ts
import { OpenHarnessClient } from "./sdk/ts/openharness";

const client = new OpenHarnessClient("http://127.0.0.1:8787");
const policy = await client.getPolicy();
if (!policy.host_locked || policy.profile !== "k8s-triage") {
  throw new Error("Expected a locked Kubernetes sidecar");
}
const turn = await client.runWithApproval("Inspect events in prod-app.", {
  command_policy_profile: "k8s-triage", allowed_namespaces: ["prod-app"],
});
console.log(turn.kernel_protection?.policy_blocked_commands);
```

These examples omit the approval callback, so a requested mutation is denied.

### Verified assets in `.openharness`

Pass `--bundle .openharness/assets` to `doctor`, `serve` or `run`, or set `dir = ".openharness/assets"` under `[bundle]` in the workspace TOML. The directory contains `manifest.json` and the listed data files. The supported roles are `policy` for `policy.toml`, `experiences` for `experiences.jsonl`, `rbac` for YAML files, `preset` for `preset.toml` and `system_prompt` for `system_prompt.txt`. RBAC files are verified only. No deployment is performed.

The manifest uses `schema_version = "openharness.bundle.v2"`, `bundle_id`, `version`, `domain`, `issuer`, `created_at_ms`, `files` and `bundle_sha256`. Set `domain_scope` and `parent_sha256` (null for a root, otherwise the parent digest). The reader also accepts `openharness.bundle.v1`. Optional fields include `preset` and `gate_summary`. Each file entry records a relative `path`, `role`, byte count `bytes` and lowercase hex `sha256`. Compute `bundle_sha256` over the compact UTF-8 JSON encoding of the `files` array with sorted object keys and original array order.

Loading rejects path escapes, executable content or permissions, mismatched sizes or hashes, and invalid policies. Experience records are redacted before use. The v2 digest checks the file inventory and contents. It does not authenticate the issuer or cover other manifest metadata. Distribute the complete bundle through a trusted channel and verify any publisher signature separately.

## 4. Experience Recall Ablation & Langfuse Trace Provenance (`[experience]`)

When `.openharness/experiences.jsonl` is populated, OpenHarness can recall matching troubleshooting strategies (`0.65 * BM25_norm + 0.35 * FingerprintMatch`) without relaxing `PermissionManager` rulesets or invalidating static system-prompt KV caches (`placement: "user_tail_guarded"`). Both embed SDKs and **OpenHarness Studio** expose experience provenance and ablation controls out of the box.

### Web Studio (`Experience & Trace` Drawer Card)

1. Open **Endpoint / 接口设置** in the top bar to confirm or customize the local **Langfuse** URL (defaults to `http://127.0.0.1:3000`).
2. In the right-hand **Guardrails & Artifacts** drawer, inspect the **Experience & Trace / 经验召回与观测溯源** card:
   - Displays live Langfuse ingestion counters (`telemetry_exported_events`, `telemetry_dropped_events`, `telemetry_export_errors`) and a direct trace link for the active turn.
   - Lists every recalled experience (`exp_id`, similarity score badge, strategy summary) alongside clickable `↗ <trace_id>` chips linking directly to `http://127.0.0.1:3000/trace/<trace_id>`.
   - Degrades cleanly when no experience bank is enabled or when a turn has zero hits.

### Python / TypeScript SDK Ablation Example

**Python**:

```python
from openharness import OpenHarnessClient

client = OpenHarnessClient("http://127.0.0.1:8787")
print("Loaded experiences:", len(client.list_experiences()))
turn = client.run_with_approval(
    "Fix the tier boundary bug in pricing.py and run unit tests.",
    preset="guarded-fix",
    trace_id="eval_ablation_user_tail_01",
    experience={
        "enabled": True,
        "min_similarity_threshold": 0.60,
        "top_k": 1,
        "max_chars_per_item": 200,
        "placement": "user_tail_guarded",  # or "system_head"
        "include_guardrail": True,
    },
    on_approval=lambda req: req["tool_name"] in {"write", "edit", "bash"},
)
print(turn["kernel_protection"].get("recalled_experiences", []))
```

**TypeScript**:

```ts
import { OpenHarnessClient } from "./sdk/ts/openharness";

const client = new OpenHarnessClient("http://127.0.0.1:8787");
const bank = await client.listExperiences();
const turn = await client.runWithApproval("Fix the tier boundary bug in pricing.py.", {
  preset: "guarded-fix",
  traceId: "eval_ablation_user_tail_01",
  experience: {
    enabled: true,
    min_similarity_threshold: 0.6,
    top_k: 1,
    placement: "user_tail_guarded",
    include_guardrail: true,
  },
  onApproval: async (req) => ["write", "edit", "bash"].includes(req.tool_name),
});
console.log(bank.length, turn.kernel_protection?.recalled_experiences ?? []);
```

---

## 5. G3 `SIGKILL` (`kill -9`) Chaos Recovery Benchmark

`examples/04_kill9_chaos_recovery_benchmark.py` runs a zero-API-key, pure-stdlib fault-injection benchmark against `./target/release/openharness serve` in an isolated `/tmp` sandbox:

```bash
cargo build --release --bin openharness
python3 examples/04_kill9_chaos_recovery_benchmark.py --rounds 20 --json-out /tmp/g3_kill9_report.json
```

Across 20 rounds (default `--rounds 20`), each iteration starts a multi-step mutating turn, sends `os.kill(pid, signal.SIGKILL)` mid-turn, injects non-newline-terminated torn JSONL trailing bytes into active session WAL files, immediately restarts `openharness serve` on the same `--workspace` and `--session-root`, and verifies:

1. **WAL Torn-Tail Self-Healing & Honest Convergence**: `/healthz` and `GET /v1/sessions/{id}` deserialize cleanly (`0%` ledger corruption), and the crashed turn converges to `status: "interrupted"` (`stop_reason: "interrupted"`).
2. **Monotonic Lease Takeover & Active `409` Fencing**: a recovery turn takes over the same `session_id` with `lease_fencing_token == previous + 1`, while concurrent turn submissions receive `HTTP 409` (`code: "lease_conflict"`).
3. **Idempotent Side Effects & `Last-Event-ID` SSE Resume**: `EffectReceiptStore` and turn idempotency prevent duplicate shell/file mutations (`0` duplicate side effects), and `Last-Event-ID` cursor streaming recovers all committed pre-crash events.
