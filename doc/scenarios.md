# Scenario Playbooks: CLI, Web Studio & 5-Line Embed SDKs

OpenHarness ships three ready-to-run engineering playbooks across its CLI (`openharness`), single-file interactive Web Console (`crates/http/assets/studio.html`), and zero-dependency Python / TypeScript client SDKs (`sdk/python/openharness.py`, `sdk/ts/openharness.ts`).

| Preset ID | Scenario | Permissions | Complexity Budget | Output Folding | Key Guardrails |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `repo-doctor` | Repository security & health check | `readonly` | `inspection` (8 steps) | 16 KiB / 200 lines | Workspace path boundary, automatic secret redaction |
| `guarded-fix` | Controlled bugfix with inline approval | `plan_only` | `engineering` (24 steps) | 16 KiB / 200 lines | Auto-allow reads, pause writes/commands for approval, `required_commands` closeout |
| `log-triage` | Multi-thousand-line error log triage | `readonly` | `engineering` (24 steps) | 8 KiB / 120 lines | Compact folding + `12000` token budget + paginated artifact slices |

---

## Quick Setup

Start the Sidecar daemon on your target repository:

```bash
cargo build --release --bin openharness
./target/release/openharness serve --host 127.0.0.1 --port 8787 --workspace .
```

- **Web Studio Console**: Open `http://127.0.0.1:8787/` in your browser (or open `crates/http/assets/studio.html` directly and point **Endpoint** to any running `openharness serve` address and optional `--auth-token`).
- **Offline End-to-End Demo (No API Key Required)**:
  ```bash
  python3 examples/03_guarded_repo_bugfix.py
  ```

---

## 1. Repo Doctor (`repo-doctor`)

Scans directory layout, risky configs, and bug hazards strictly in read-only mode. Any path traversal outside `--workspace` is blocked at the boundary layer, and credentials in `.env` or config files (`sk-...`, `ghp_...`, `AKIA...`, PEM keys, URL credentials) are scrubbed to `[REDACTED:...]` before reaching the model.

### CLI

```bash
openharness run "Scan repository structure, config hazards, and error-handling gaps" \
  --workspace . \
  --permission readonly \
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
  --permission plan_only \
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
  --permission readonly \
  --complexity engineering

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
