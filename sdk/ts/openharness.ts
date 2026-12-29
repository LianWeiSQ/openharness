/**
 * Zero-dependency TypeScript client SDK for the OpenHarness HTTP/SSE Sidecar.
 *
 * Uses only standard Web APIs (`fetch`, `ReadableStream`, `TextDecoder`, `URLSearchParams`)
 * so it drops directly into Node 18+, Bun, Deno, Next.js, Tauri, or browser apps
 * without installing any npm packages.
 *
 * 5-line quickstart:
 *
 * ```ts
 * import { OpenHarnessClient } from "./openharness";
 *
 * const client = new OpenHarnessClient("http://127.0.0.1:8787");
 * const turn = await client.runWithApproval("Fix the off-by-one bug and run tests", {
 *   preset: "guarded-fix",
 *   onApproval: (req) => ["write", "edit", "bash"].includes(req.tool_name),
 * });
 * console.log(turn.status, turn.answer);
 * ```
 */

export type PresetId = "open-evolve" | "repo-doctor" | "guarded-fix" | "log-triage" | "k8s-triage" | "gpu-doctor" | "airgap-diag" | "coding-sandbox" | (string & {});
export type PermissionRuleset = "plan_only" | "readonly" | "full" | "none";
export type TaskComplexity = "quick" | "inspection" | "engineering" | "multi_file" | "benchmark";
export type ExperiencePlacement = "user_tail_guarded" | "system_head";

export interface ExperienceConfig {
  active_domain_scope?: string;
  enabled?: boolean;
  store_path?: string;
  min_similarity_threshold?: number;
  top_k?: number;
  max_chars_per_item?: number;
  placement?: ExperiencePlacement;
  include_guardrail?: boolean;
  [key: string]: unknown;
}

export interface ExperienceRecord {
  exp_id: string;
  domain_scope?: string;
  source_trace_ids: string[];
  trigger_keywords?: string[];
  tool_error_fingerprint?: string | null;
  scenario_summary?: string;
  pitfall?: string;
  strategy?: string;
  status?: string;
  [key: string]: unknown;
}

export interface RecalledExperience {
  exp_id: string;
  domain_scope?: string;
  similarity?: number;
  score?: number;
  source_trace_ids?: string[];
  scenario_summary?: string;
  pitfall?: string;
  strategy?: string;
  [key: string]: unknown;
}

export interface PolicySummary {
  enabled: boolean;
  host_locked?: boolean;
  strict?: boolean;
  preset?: PresetId | null;
  profile?: string | null;
  strict_disable_shell?: boolean;
  disabled_tools?: string[];
  default_action?: string | null;
  allow_read_rules?: string[];
  ask_remediate_rules?: string[];
  denied_resources?: string[];
  bundle?: { bundle_id: string; version: string; bundle_sha256: string } | null;
}

export interface ScenarioPreset {
  max_steps?: number;
  max_output_tokens?: number | null;
  compaction_high_watermark_tokens?: number;
  compaction_low_watermark_tokens?: number | null;
  inspection_loop_threshold?: number;
  check_git_hygiene?: boolean;
  id: string;
  name?: string;
  command_policy_profile?: string | null;
  strict_disable_shell?: boolean;
  title: string;
  description: string;
  permission_ruleset: PermissionRuleset;
  complexity: TaskComplexity;
  fold_max_bytes: number;
  fold_max_lines: number;
  context_token_budget?: number;
  required_commands?: string[];
}

export interface HealthResponse {
  ok: boolean;
  service: string;
  binary?: string;
  version: string;
  workspace: string;
  auth_required: boolean;
  recovered_turns: number;
  telemetry_exported_events?: number;
  telemetry_dropped_events?: number;
  telemetry_export_errors?: number;
}

export interface PermissionRuleSpec {
  tool: string;
  action: "allow" | "ask" | "deny";
  pattern?: string;
}

export interface ApprovalRequestRecord {
  risk_tier?: string;
  policy_rule_id?: string;
  command_preview?: string;
  risk_summary?: string;
  request_id: string;
  session_id: string;
  turn_id: string;
  tool_call_id: string;
  tool_name: string;
  pattern: string;
  input: Record<string, unknown>;
  created_at_ms: number;
  decision?: "approve" | "deny";
  reason?: string;
  resolved_at_ms?: number;
}

export interface GuardWarning {
  code: string;
  severity: string;
  message: string;
  steering_prompt?: string | null;
  metrics?: Record<string, unknown>;
}

export interface SessionArtifactRecord {
  artifact_id: string;
  session_id: string;
  run_id: string;
  tool_call_id: string;
  tool_name: string;
  path: string;
  bytes: number;
  lines: number;
  sha256: string;
  created_at_ms: number;
}

export interface ArtifactSlice {
  artifact_id: string;
  total_bytes: number;
  total_lines: number;
  offset_line: number;
  limit_lines: number;
  returned_lines: number;
  has_more: boolean;
  content: string;
}

export interface GuardMetricsSnapshot {
  budget_exhausted?: boolean;
  complexity: TaskComplexity;
  max_steps: number;
  explicit_max_steps: boolean;
  tool_call_count: number;
  patch_seen: boolean;
  inspection_streak: number;
  max_inspection_streak: number;
  repeat_blocks: number;
  warning_count: number;
  closeout_status: "not_required" | "complete" | "incomplete";
  [key: string]: unknown;
}

export interface KernelProtectionSnapshot {
  active_bundle_sha256?: string | null;
  parent_sha256?: string | null;
  domain_scope?: string | null;
  policy_blocked_commands?: number;
  lease_fencing_token: number;
  effect_receipt_hits: number;
  redacted_secrets_count: number;
  compaction_runs: number;
  compacted_tokens_saved: number;
  failover_used: boolean;
  recalled_experiences?: RecalledExperience[];
  recalled_experience_ids?: string[];
  experience_recall_latency_us?: number;
}

export interface TurnStateSnapshot {
  turn_id: string;
  session_id: string;
  status: string;
  stop_reason?: string;
  prompt: string;
  answer: string;
  steps: number;
  tool_calls: number;
  usage: { reasoning_tokens?: number; input_tokens: number; output_tokens: number; cost: number; [key: string]: unknown };
  closeout_status: "not_required" | "complete" | "incomplete";
  missing_artifacts: string[];
  pending_approvals: ApprovalRequestRecord[];
  warnings: GuardWarning[];
  folded_artifacts: SessionArtifactRecord[];
  guard_metrics?: GuardMetricsSnapshot;
  kernel_protection?: KernelProtectionSnapshot;
  telemetry_exported_events?: number;
  telemetry_dropped_events?: number;
  telemetry_export_errors?: number;
  error?: string;
  created_at_ms: number;
  updated_at_ms: number;
  [key: string]: unknown;
}

export interface SidecarEvent<TParams = Record<string, unknown>> {
  event_id?: string;
  schema_version?: string;
  protocol_version?: number;
  session_id?: string;
  turn_id?: string;
  sequence: number;
  method: string;
  params: TParams;
  created_at_ms?: number;
}

export interface GenerationOptions {
  thinking?: string | boolean | Record<string, unknown>;
  reasoning_effort?: string;
  temperature?: number;
  max_output_tokens?: number;
  max_tokens?: number;
  compaction_high_watermark_tokens?: number;
  compaction_low_watermark_tokens?: number;
  check_git_hygiene?: boolean;
  allow_test_file_edits?: boolean;
}

export interface CreateSessionOptions extends GenerationOptions {
  command_policy_profile?: string;
  allowed_namespaces?: string[];
  session_id?: string;
  title?: string;
  workspace?: string;
  preset?: PresetId;
  permission_ruleset?: PermissionRuleset;
  complexity?: TaskComplexity;
  max_steps?: number;
  required_files?: string[];
  experience?: ExperienceConfig;
  trace_id?: string;
  [key: string]: unknown;
}

export interface StartTurnOptions extends GenerationOptions {
  command_policy_profile?: string;
  allowed_namespaces?: string[];
  preset?: PresetId;
  async?: boolean;
  provider?: string;
  model?: string;
  base_url?: string;
  api_key?: string;
  wire_api?: string;
  system_prompt?: string;
  complexity?: TaskComplexity;
  max_steps?: number;
  permission_ruleset?: PermissionRuleset;
  permission_rules?: PermissionRuleSpec[];
  required_files?: string[];
  required_commands?: string[];
  fold_max_bytes?: number;
  fold_max_lines?: number;
  context_token_budget?: number;
  remaining_step_warn_threshold?: number;
  repeat_call_threshold?: number;
  inspection_loop_threshold?: number;
  experience?: ExperienceConfig;
  trace_id?: string;
  [key: string]: unknown;
}

export interface StreamEventsOptions {
  cursor?: number;
  follow?: boolean;
  timeoutMs?: number;
  signal?: AbortSignal;
}

export type ApprovalDecisionOutcome =
  | boolean
  | { approved: boolean; reason?: string };

export interface RunWithApprovalOptions extends StartTurnOptions {
  sessionId?: string;
  title?: string;
  traceId?: string;
  signal?: AbortSignal;
  onApproval?: (
    request: ApprovalRequestRecord,
  ) => ApprovalDecisionOutcome | Promise<ApprovalDecisionOutcome>;
  onEvent?: (event: SidecarEvent) => void | Promise<void>;
}

export interface OpenHarnessClientOptions {
  baseUrl?: string;
  authToken?: string;
  fetchImpl?: typeof fetch;
}

export const TERMINAL_EVENT_METHODS = new Set<string>([
  "turn/completed",
  "turn/failed",
  "turn/cancelled",
  "turn/interrupted",
]);

export const TERMINAL_TURN_STATUSES = new Set<string>([
  "completed",
  "incomplete",
  "failed",
  "cancelled",
  "interrupted",
]);

export const BUILTIN_PRESETS: Record<string, ScenarioPreset> = {
  "open-evolve": {
    id: "open-evolve",
    title: "Open Evolve",
    description: "Build, test and reuse local tools with full workspace access.",
    permission_ruleset: "full",
    complexity: "multi_file",
    max_steps: 48,
    fold_max_bytes: 16384,
    fold_max_lines: 200,
    context_token_budget: 128000,
    compaction_high_watermark_tokens: 128000,
    compaction_low_watermark_tokens: 80000,
    max_output_tokens: 16384,
    inspection_loop_threshold: 8,
    check_git_hygiene: true,
    strict_disable_shell: false,
  },
  "repo-doctor": {
    id: "repo-doctor",
    title: "Repo Doctor",
    description: "Read-only scan for repository layout, bug risks, and secret-redacted configs.",
    permission_ruleset: "readonly",
    complexity: "inspection",
    fold_max_bytes: 16384,
    fold_max_lines: 200,
  },
  "guarded-fix": {
    id: "guarded-fix",
    title: "Guarded Bugfix",
    description: "Auto-allows reads; pauses writes and shell commands for inline approval.",
    permission_ruleset: "plan_only",
    complexity: "engineering",
    fold_max_bytes: 16384,
    fold_max_lines: 200,
  },
  "log-triage": {
    id: "log-triage",
    title: "Incident Log Triage",
    description: "Compact 8 KiB output folding and context token budget for large error logs.",
    permission_ruleset: "readonly",
    complexity: "inspection",
    fold_max_bytes: 8192,
    fold_max_lines: 120,
    context_token_budget: 8192,
  },
  "k8s-triage": {
    id: "k8s-triage",
    title: "K8s Triage",
    description: "Inspect workloads and events. Targeted repairs require approval.",
    permission_ruleset: "plan_only",
    complexity: "engineering",
    fold_max_bytes: 8192,
    fold_max_lines: 120,
    context_token_budget: 16384,
    command_policy_profile: "k8s-triage",
    strict_disable_shell: true,
  },
  "gpu-doctor": {
    id: "gpu-doctor",
    title: "GPU Doctor",
    description: "Diagnose GPU and node faults. Node isolation requires approval.",
    permission_ruleset: "plan_only",
    complexity: "engineering",
    fold_max_bytes: 8192,
    fold_max_lines: 120,
    context_token_budget: 16384,
    command_policy_profile: "gpu-doctor",
    strict_disable_shell: true,
  },
  "airgap-diag": {
    id: "airgap-diag",
    title: "Airgap Diagnostics",
    description: "Inspect local logs and disk capacity offline.",
    permission_ruleset: "readonly",
    complexity: "inspection",
    fold_max_bytes: 8192,
    fold_max_lines: 120,
    context_token_budget: 12000,
    command_policy_profile: "airgap-diag",
    strict_disable_shell: true,
  },
  "coding-sandbox": {
    id: "coding-sandbox",
    title: "Coding Sandbox",
    description: "Long-horizon coding in an externally isolated sandbox.",
    permission_ruleset: "full",
    complexity: "multi_file",
    max_steps: 48,
    fold_max_bytes: 16384,
    fold_max_lines: 200,
    context_token_budget: 128000,
    compaction_high_watermark_tokens: 128000,
    compaction_low_watermark_tokens: 80000,
    max_output_tokens: 16384,
    inspection_loop_threshold: 8,
    check_git_hygiene: true,
    strict_disable_shell: false,
  },
};

const PRESET_ALIASES: Record<string, string> = {
  "default": "open-evolve",
  "open_evolve": "open-evolve",
  coding_sandbox: "coding-sandbox",
  "swe-bench": "coding-sandbox",
  swe_bench: "coding-sandbox",
  "repo-doctor": "repo-doctor",
  repo_doctor: "repo-doctor",
  doctor: "repo-doctor",
  "guarded-fix": "guarded-fix",
  guarded_fix: "guarded-fix",
  "guarded-bugfix": "guarded-fix",
  guarded_bugfix: "guarded-fix",
  "log-triage": "log-triage",
  log_triage: "log-triage",
  "incident-log-triage": "log-triage",
  incident_log_triage: "log-triage",
  "k8s-triage": "k8s-triage",
  k8s_triage: "k8s-triage",
  "gpu-doctor": "gpu-doctor",
  gpu_doctor: "gpu-doctor",
  "airgap-diag": "airgap-diag",
  airgap_diag: "airgap-diag",
};

export function resolvePreset(name?: string | null): ScenarioPreset | null {
  if (!name) return null;
  const normalized = name.trim().toLowerCase();
  const canonical = PRESET_ALIASES[normalized] ?? normalized.replace(/_/g, "-");
  const preset = BUILTIN_PRESETS[canonical];
  if (!preset) {
    throw new Error(
      `Unknown preset "${name}"; expected one of ${Object.keys(BUILTIN_PRESETS).join(", ")}`,
    );
  }
  return { ...preset };
}

export const EXPERIENCE_PLACEMENTS = new Set<string>(["user_tail_guarded", "system_head"]);

export function normalizeExperienceConfig(
  experience?: ExperienceConfig | null,
): Record<string, unknown> | undefined {
  if (!experience) return undefined;
  const cleaned: Record<string, unknown> = {};
  for (const [k, v] of Object.entries(experience)) {
    if (v !== undefined && v !== null) cleaned[k] = v;
  }
  if (
    cleaned.placement !== undefined &&
    !EXPERIENCE_PLACEMENTS.has(String(cleaned.placement))
  ) {
    throw new Error(
      `Invalid experience placement "${String(cleaned.placement)}"; expected user_tail_guarded or system_head`,
    );
  }
  return cleaned;
}

export class OpenHarnessError extends Error {
  readonly statusCode: number;
  readonly code: string;
  readonly payload: Record<string, unknown>;

  constructor(
    message: string,
    statusCode = 0,
    code = "http_error",
    payload: Record<string, unknown> = {},
  ) {
    super(message);
    this.name = "OpenHarnessError";
    this.statusCode = statusCode;
    this.code = code;
    this.payload = payload;
  }
}

export class OpenHarnessClient {
  readonly baseUrl: string;
  readonly authToken?: string;
  private readonly fetchFn: typeof fetch;

  constructor(optionsOrUrl: string | OpenHarnessClientOptions = "http://127.0.0.1:8787") {
    if (typeof optionsOrUrl === "string") {
      this.baseUrl = optionsOrUrl.replace(/\/+$/, "");
      this.fetchFn = globalThis.fetch.bind(globalThis);
    } else {
      this.baseUrl = (optionsOrUrl.baseUrl ?? "http://127.0.0.1:8787").replace(/\/+$/, "");
      this.authToken = optionsOrUrl.authToken;
      this.fetchFn = optionsOrUrl.fetchImpl ?? globalThis.fetch.bind(globalThis);
    }
  }

  private buildHeaders(extra: Record<string, string> = {}): Record<string, string> {
    const headers: Record<string, string> = { Accept: "application/json", ...extra };
    if (this.authToken) {
      headers["Authorization"] = `Bearer ${this.authToken}`;
      headers["X-OpenHarness-Token"] = this.authToken;
    }
    return headers;
  }

  private async requestJson<T>(
    method: string,
    path: string,
    body?: Record<string, unknown>,
    query?: Record<string, string | number | boolean | undefined>,
    signal?: AbortSignal,
  ): Promise<T> {
    let url = `${this.baseUrl}${path}`;
    if (query) {
      const params = new URLSearchParams();
      for (const [k, v] of Object.entries(query)) {
        if (v !== undefined) params.set(k, String(v));
      }
      const qs = params.toString();
      if (qs) url = `${url}?${qs}`;
    }

    const headers = this.buildHeaders(
      body !== undefined ? { "Content-Type": "application/json" } : {},
    );
    const res = await this.fetchFn(url, {
      method,
      headers,
      body: body !== undefined ? JSON.stringify(body) : undefined,
      signal,
    });
    const text = await res.text();
    let parsed: Record<string, unknown> = {};
    if (text) {
      try {
        parsed = JSON.parse(text) as Record<string, unknown>;
      } catch {
        parsed = { error: text };
      }
    }
    if (!res.ok) {
      throw new OpenHarnessError(
        String(parsed.error ?? `HTTP ${res.status}`),
        res.status,
        String(parsed.code ?? "http_error"),
        parsed,
      );
    }
    return parsed as unknown as T;
  }

  async health(): Promise<HealthResponse> {
    return this.requestJson<HealthResponse>("GET", "/healthz");
  }

  async listPresets(): Promise<ScenarioPreset[]> {
    try {
      const data = await this.requestJson<ScenarioPreset[] | { presets?: ScenarioPreset[] }>(
        "GET",
        "/v1/presets",
      );
      const list = Array.isArray(data) ? data : data.presets;
      if (Array.isArray(list) && list.length > 0) {
        return list.map((p) => {
          const id = p.id ?? p.name;
          return { ...p, id, title: p.title ?? BUILTIN_PRESETS[id]?.title ?? id };
        });
      }
    } catch (err) {
      if (!(err instanceof OpenHarnessError && err.statusCode === 404)) throw err;
    }
    return Object.values(BUILTIN_PRESETS).map((p) => ({ ...p }));
  }

  async getPolicy(): Promise<PolicySummary> {
    try {
      return await this.requestJson<PolicySummary>("GET", "/v1/policy");
    } catch (err) {
      if (err instanceof OpenHarnessError && err.statusCode === 404) return { enabled: false };
      throw err;
    }
  }

  async listExperiences(): Promise<ExperienceRecord[]> {
    try {
      const data = await this.requestJson<
        ExperienceRecord[] | { experiences?: ExperienceRecord[]; items?: ExperienceRecord[] }
      >("GET", "/v1/experiences");
      if (Array.isArray(data)) return data;
      if (Array.isArray(data.experiences)) return data.experiences;
      if (Array.isArray(data.items)) return data.items;
      return [];
    } catch (err) {
      if (err instanceof OpenHarnessError && err.statusCode === 404) return [];
      throw err;
    }
  }

  async createSession(options: CreateSessionOptions = {}): Promise<Record<string, unknown>> {
    const { preset, experience, ...rest } = options;
    const resolved = resolvePreset(preset);
    const normExp = normalizeExperienceConfig(experience);
    const payload: Record<string, unknown> = {};
    if (resolved) {
      payload.preset = resolved.id;
      payload.permission_ruleset = resolved.permission_ruleset;
      payload.complexity = resolved.complexity;
    }
    for (const [k, v] of Object.entries(rest)) {
      if (v !== undefined) payload[k] = v;
    }
    if (normExp !== undefined) payload.experience = normExp;
    return this.requestJson<Record<string, unknown>>("POST", "/v1/sessions", payload);
  }

  async listSessions(): Promise<Array<Record<string, unknown>>> {
    const data = await this.requestJson<{ sessions?: Array<Record<string, unknown>> }>(
      "GET",
      "/v1/sessions",
    );
    return data.sessions ?? [];
  }

  async getSession(sessionId: string): Promise<Record<string, unknown>> {
    return this.requestJson<Record<string, unknown>>(
      "GET",
      `/v1/sessions/${encodeURIComponent(sessionId)}`,
    );
  }

  async startTurn(
    sessionId: string,
    prompt: string,
    options: StartTurnOptions = {},
  ): Promise<Record<string, unknown>> {
    const { preset, async: asyncMode = true, experience, ...rest } = options;
    const resolved = resolvePreset(preset);
    const normExp = normalizeExperienceConfig(experience);
    const payload: Record<string, unknown> = { prompt, async: asyncMode };
    if (resolved) {
      payload.preset = resolved.id;
      payload.permission_ruleset = resolved.permission_ruleset;
      payload.complexity = resolved.complexity;
      payload.fold_max_bytes = resolved.fold_max_bytes;
      payload.fold_max_lines = resolved.fold_max_lines;
      if (resolved.context_token_budget !== undefined && resolved.compaction_low_watermark_tokens == null) {
        payload.context_token_budget = resolved.context_token_budget;
      }
      if (resolved.required_commands !== undefined) {
        payload.required_commands = resolved.required_commands;
      }
    }
    for (const [k, v] of Object.entries(rest)) {
      if (v !== undefined) payload[k] = v;
    }
    if (normExp !== undefined) payload.experience = normExp;
    return this.requestJson<Record<string, unknown>>(
      "POST",
      `/v1/sessions/${encodeURIComponent(sessionId)}/turns`,
      payload,
    );
  }

  async getTurn(turnId: string): Promise<TurnStateSnapshot> {
    return this.requestJson<TurnStateSnapshot>(
      "GET",
      `/v1/turns/${encodeURIComponent(turnId)}`,
    );
  }

  async cancelTurn(turnId: string): Promise<Record<string, unknown>> {
    return this.requestJson<Record<string, unknown>>(
      "POST",
      `/v1/turns/${encodeURIComponent(turnId)}/cancel`,
      {},
    );
  }

  async resolveApproval(
    turnId: string,
    requestId: string,
    approved = true,
    reason?: string,
  ): Promise<Record<string, unknown>> {
    const payload: Record<string, unknown> = {
      decision: approved ? "approve" : "deny",
    };
    if (reason) payload.reason = reason;
    return this.requestJson<Record<string, unknown>>(
      "POST",
      `/v1/turns/${encodeURIComponent(turnId)}/approvals/${encodeURIComponent(requestId)}`,
      payload,
    );
  }

  async readArtifact(
    sessionId: string,
    artifactId: string,
    offset = 0,
    limit = 100,
  ): Promise<ArtifactSlice> {
    return this.requestJson<ArtifactSlice>(
      "GET",
      `/v1/sessions/${encodeURIComponent(sessionId)}/artifacts/${encodeURIComponent(artifactId)}`,
      undefined,
      { offset: Math.max(0, offset), limit: Math.max(1, limit) },
    );
  }

  async *streamEvents(
    turnId: string,
    cursorOrOptions: number | StreamEventsOptions = 0,
  ): AsyncGenerator<SidecarEvent, void, unknown> {
    const opts: StreamEventsOptions =
      typeof cursorOrOptions === "number" ? { cursor: cursorOrOptions } : cursorOrOptions;
    let currentCursor = Math.max(0, Math.floor(opts.cursor ?? 0));
    const follow = opts.follow ?? true;
    const timeoutMs = opts.timeoutMs ?? 25000;

    while (!opts.signal?.aborted) {
      const qs = new URLSearchParams({
        cursor: String(currentCursor),
        follow: follow ? "true" : "false",
        timeout_ms: String(timeoutMs),
      });
      const headers = this.buildHeaders({ Accept: "text/event-stream" });
      if (currentCursor > 0) headers["Last-Event-ID"] = String(currentCursor);

      const res = await this.fetchFn(
        `${this.baseUrl}/v1/turns/${encodeURIComponent(turnId)}/events?${qs.toString()}`,
        { method: "GET", headers, signal: opts.signal },
      );
      if (!res.ok || !res.body) {
        const raw = await res.text().catch(() => "");
        let parsed: Record<string, unknown> = {};
        try {
          parsed = raw ? (JSON.parse(raw) as Record<string, unknown>) : {};
        } catch {
          parsed = { error: raw };
        }
        throw new OpenHarnessError(
          String(parsed.error ?? `SSE HTTP ${res.status}`),
          res.status,
          String(parsed.code ?? "http_error"),
          parsed,
        );
      }

      let sawTerminal = false;
      const reader = res.body.getReader();
      const decoder = new TextDecoder();
      let buffer = "";
      let frameId = 0;
      let eventName = "";
      let dataLines: string[] = [];

      const parseFrame = (): SidecarEvent | null => {
        if (dataLines.length === 0) return null;
        const rawData = dataLines.join("\n");
        dataLines = [];
        const parsed = JSON.parse(rawData) as SidecarEvent;
        if (!parsed.sequence && frameId > 0) parsed.sequence = frameId;
        if (!parsed.method && eventName) parsed.method = eventName;
        frameId = 0;
        eventName = "";
        return parsed;
      };

      while (true) {
        const { value, done } = await reader.read();
        if (done) {
          const trailing = parseFrame();
          if (trailing && trailing.sequence > currentCursor) {
            currentCursor = trailing.sequence;
            yield trailing;
            if (TERMINAL_EVENT_METHODS.has(trailing.method)) sawTerminal = true;
          }
          break;
        }
        buffer += decoder.decode(value, { stream: true });
        let nl: number;
        while ((nl = buffer.indexOf("\n")) >= 0) {
          const line = buffer.slice(0, nl).replace(/\r$/, "");
          buffer = buffer.slice(nl + 1);
          if (line === "") {
            const evt = parseFrame();
            if (!evt) continue;
            if (evt.sequence > 0 && evt.sequence <= currentCursor) continue;
            if (evt.sequence > 0) currentCursor = evt.sequence;
            yield evt;
            if (TERMINAL_EVENT_METHODS.has(evt.method)) {
              sawTerminal = true;
              await reader.cancel().catch(() => {});
              break;
            }
          } else if (line.startsWith("id:")) {
            frameId = Number(line.slice(3).trim()) || 0;
          } else if (line.startsWith("event:")) {
            eventName = line.slice(6).trim();
          } else if (line.startsWith("data:")) {
            dataLines.push(line.slice(5).trimStart());
          }
        }
        if (sawTerminal) break;
      }

      if (sawTerminal || !follow) return;

      const snap = await this.getTurn(turnId);
      if (TERMINAL_TURN_STATUSES.has(String(snap.status || "").toLowerCase())) {
        for await (const tail of this.streamEvents(turnId, {
          cursor: currentCursor,
          follow: false,
          timeoutMs: 5000,
          signal: opts.signal,
        })) {
          yield tail;
        }
        return;
      }
      await new Promise((resolve) => setTimeout(resolve, 50));
    }
  }

  async runWithApproval(
    prompt: string,
    options: RunWithApprovalOptions = {},
  ): Promise<TurnStateSnapshot> {
    const {
      sessionId,
      title,
      traceId,
      signal,
      onApproval,
      onEvent,
      preset: requestedPreset,
      ...turnOpts
    } = options;
    const resolvedTraceId = turnOpts.trace_id ?? traceId;

    let preset = requestedPreset;
    if (preset === undefined && !sessionId && turnOpts.command_policy_profile === undefined
        && turnOpts.allowed_namespaces === undefined && !(await this.getPolicy()).host_locked) {
      preset = "open-evolve";
    }
    let activeSessionId = sessionId;
    if (!activeSessionId) {
      const created = await this.createSession({
        title: title ?? prompt.slice(0, 60),
        preset,
        command_policy_profile: turnOpts.command_policy_profile,
        allowed_namespaces: turnOpts.allowed_namespaces,
        permission_ruleset: turnOpts.permission_ruleset,
        complexity: turnOpts.complexity,
        experience: turnOpts.experience,
        trace_id: resolvedTraceId,
        thinking: turnOpts.thinking,
        reasoning_effort: turnOpts.reasoning_effort,
        temperature: turnOpts.temperature,
        max_output_tokens: turnOpts.max_output_tokens ?? turnOpts.max_tokens,
      });
      activeSessionId = String(created.session_id);
    }

    const started = await this.startTurn(activeSessionId, prompt, {
      ...turnOpts,
      trace_id: resolvedTraceId,
      preset,
      async: true,
    });
    const turnId = String(started.turn_id);

    for await (const event of this.streamEvents(turnId, { cursor: 0, follow: true, signal })) {
      if (onEvent) await onEvent(event);
      if (event.method === "turn/approval_requested") {
        const req = (event.params ?? {}) as unknown as ApprovalRequestRecord;
        if (!req.request_id) continue;
        let approved = false;
        let reason: string | undefined = "no approval handler configured";
        if (onApproval) {
          const outcome = await onApproval(req);
          if (typeof outcome === "boolean") {
            approved = outcome;
            reason = undefined;
          } else {
            approved = Boolean(outcome.approved);
            reason = outcome.reason;
          }
        }
        try {
          await this.resolveApproval(turnId, req.request_id, approved, reason);
        } catch (err) {
          if (!(err instanceof OpenHarnessError && err.statusCode === 409)) throw err;
        }
      }
    }

    return this.getTurn(turnId);
  }

  // Snake-case convenience aliases matching Python SDK method names
  get_policy = this.getPolicy.bind(this);
  list_experiences = this.listExperiences.bind(this);
  create_session = this.createSession.bind(this);
  start_turn = this.startTurn.bind(this);
  stream_events = this.streamEvents.bind(this);
  resolve_approval = this.resolveApproval.bind(this);
  read_artifact = this.readArtifact.bind(this);
  run_with_approval = this.runWithApproval.bind(this);
}
