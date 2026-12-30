"""Zero-dependency Python client SDK for the OpenHarness HTTP/SSE Sidecar.

Embeds full agent sessions, `Last-Event-ID` SSE streaming, inline tool approval
gates, and paginated folded-artifact inspection using only the Python standard
library (`urllib`, `http`, `json`).

5-line quickstart:

    from openharness import OpenHarnessClient

    client = OpenHarnessClient("http://127.0.0.1:8787")
    turn = client.run_with_approval(
        "Scan config risks and fix the parser boundary bug",
        preset="guarded-fix",
        on_approval=lambda req: req["tool_name"] in {"write", "edit", "bash"},
    )
    print(turn["status"], turn["answer"])
"""

from __future__ import annotations

import json
import time
import urllib.error
import urllib.parse
import urllib.request
from typing import Any, Callable, Iterable, Iterator

__all__ = [
    "BUILTIN_PRESETS",
    "EXPERIENCE_PLACEMENTS",
    "TERMINAL_EVENT_METHODS",
    "TERMINAL_TURN_STATUSES",
    "OpenHarnessClient",
    "OpenHarnessError",
    "normalize_experience_config",
    "parse_sse_lines",
    "resolve_preset",
]

EXPERIENCE_PLACEMENTS = frozenset({"user_tail_guarded", "system_head"})

TERMINAL_EVENT_METHODS = frozenset(
    {"turn/completed", "turn/failed", "turn/cancelled", "turn/interrupted"}
)
TERMINAL_TURN_STATUSES = frozenset(
    {"completed", "incomplete", "failed", "cancelled", "interrupted"}
)

BUILTIN_PRESETS: dict[str, dict[str, Any]] = {
    "open-evolve": {
        "id": "open-evolve",
        "title": "Open Evolve",
        "description": "Build, test and reuse local tools with full workspace access.",
        "permission_ruleset": "full",
        "complexity": "multi_file",
        "max_steps": 48,
        "fold_max_bytes": 16384,
        "fold_max_lines": 200,
        "context_token_budget": 128000,
        "compaction_high_watermark_tokens": 128000,
        "compaction_low_watermark_tokens": 80000,
        "max_output_tokens": 16384,
        "inspection_loop_threshold": 8,
        "check_git_hygiene": True,
        "strict_disable_shell": False,
    },
    "repo-doctor": {
        "id": "repo-doctor",
        "title": "Repo Doctor",
        "description": "Read-only repository structure, bug risk, and secret-redacted config scan.",
        "permission_ruleset": "readonly",
        "complexity": "inspection",
        "fold_max_bytes": 16384,
        "fold_max_lines": 200,
    },
    "guarded-fix": {
        "id": "guarded-fix",
        "title": "Guarded Bugfix",
        "description": "Auto-allows reads; pauses writes and shell commands for approval with verification.",
        "permission_ruleset": "plan_only",
        "complexity": "engineering",
        "fold_max_bytes": 16384,
        "fold_max_lines": 200,
    },
    "log-triage": {
        "id": "log-triage",
        "title": "Incident Log Triage",
        "description": "Compact 8 KiB output folding and context token budget for large error logs.",
        "permission_ruleset": "readonly",
        "complexity": "inspection",
        "fold_max_bytes": 8192,
        "fold_max_lines": 120,
        "context_token_budget": 8192,
    },
    "k8s-triage": {
        "id": "k8s-triage",
        "title": "K8s Triage",
        "description": "Inspect workloads and events. Targeted repairs require approval.",
        "permission_ruleset": "plan_only",
        "complexity": "engineering",
        "fold_max_bytes": 8192,
        "fold_max_lines": 120,
        "context_token_budget": 16384,
        "command_policy_profile": "k8s-triage",
        "strict_disable_shell": True,
    },
    "gpu-doctor": {
        "id": "gpu-doctor",
        "title": "GPU Doctor",
        "description": "Diagnose GPU and node faults. Node isolation requires approval.",
        "permission_ruleset": "plan_only",
        "complexity": "engineering",
        "fold_max_bytes": 8192,
        "fold_max_lines": 120,
        "context_token_budget": 16384,
        "command_policy_profile": "gpu-doctor",
        "strict_disable_shell": True,
    },
    "airgap-diag": {
        "id": "airgap-diag",
        "title": "Airgap Diagnostics",
        "description": "Inspect local logs and disk capacity offline.",
        "permission_ruleset": "readonly",
        "complexity": "inspection",
        "fold_max_bytes": 8192,
        "fold_max_lines": 120,
        "context_token_budget": 12000,
        "command_policy_profile": "airgap-diag",
        "strict_disable_shell": True,
    },
    "coding-sandbox": {
        "id": "coding-sandbox",
        "title": "Coding Sandbox",
        "description": "Long-horizon coding in an externally isolated sandbox.",
        "permission_ruleset": "full",
        "complexity": "multi_file",
        "max_steps": 48,
        "fold_max_bytes": 16384,
        "fold_max_lines": 200,
        "context_token_budget": 128000,
        "compaction_high_watermark_tokens": 128000,
        "compaction_low_watermark_tokens": 80000,
        "max_output_tokens": 16384,
        "inspection_loop_threshold": 8,
        "check_git_hygiene": True,
        "strict_disable_shell": False,
    },
}

_PRESET_ALIASES: dict[str, str] = {
    "default": "open-evolve",
    "open_evolve": "open-evolve",
    "coding_sandbox": "coding-sandbox",
    "swe-bench": "coding-sandbox",
    "swe_bench": "coding-sandbox",
    "repo-doctor": "repo-doctor",
    "repo_doctor": "repo-doctor",
    "doctor": "repo-doctor",
    "guarded-fix": "guarded-fix",
    "guarded_fix": "guarded-fix",
    "guarded-bugfix": "guarded-fix",
    "guarded_bugfix": "guarded-fix",
    "log-triage": "log-triage",
    "log_triage": "log-triage",
    "incident-log-triage": "log-triage",
    "incident_log_triage": "log-triage",
    "k8s-triage": "k8s-triage",
    "k8s_triage": "k8s-triage",
    "gpu-doctor": "gpu-doctor",
    "gpu_doctor": "gpu-doctor",
    "airgap-diag": "airgap-diag",
    "airgap_diag": "airgap-diag",
}


def _generation_options(
    thinking: str | bool | dict[str, Any] | None,
    reasoning_effort: str | None,
    temperature: float | None,
    max_output_tokens: int | None,
    max_tokens: int | None,
) -> dict[str, Any]:
    options = {
        "thinking": thinking,
        "reasoning_effort": reasoning_effort,
        "temperature": temperature,
        "max_output_tokens": max_output_tokens if max_output_tokens is not None else max_tokens,
    }
    return {key: value for key, value in options.items() if value is not None}


def resolve_preset(name: str | None) -> dict[str, Any] | None:
    """Normalizes a preset identifier or alias into standard turn parameters."""
    if not name:
        return None
    normalized = name.strip().lower()
    canonical = _PRESET_ALIASES.get(normalized, normalized.replace("_", "-"))
    preset = BUILTIN_PRESETS.get(canonical)
    if preset is None:
        raise ValueError(
            f"unknown preset {name!r}; expected one of {sorted(BUILTIN_PRESETS)}"
        )
    return dict(preset)


def normalize_experience_config(
    experience: dict[str, Any] | None,
) -> dict[str, Any] | None:
    """Validates and strips `None` entries from an `[experience]` ablation dict.

    Supported keys: `enabled`, `store_path`, `min_similarity_threshold`,
    `top_k`, `max_chars_per_item`, `placement` (`user_tail_guarded` |
    `system_head`), and `include_guardrail`.
    """
    if experience is None:
        return None
    if not isinstance(experience, dict):
        raise TypeError("experience config must be a dict or None")
    cleaned = {k: v for k, v in experience.items() if v is not None}
    placement = cleaned.get("placement")
    if placement is not None and str(placement) not in EXPERIENCE_PLACEMENTS:
        raise ValueError(
            f"invalid experience placement {placement!r}; expected one of {sorted(EXPERIENCE_PLACEMENTS)}"
        )
    return cleaned


class OpenHarnessError(Exception):
    """Structured error raised on non-2xx Sidecar HTTP responses."""

    def __init__(
        self,
        message: str,
        *,
        status_code: int = 0,
        code: str = "http_error",
        payload: dict[str, Any] | None = None,
    ) -> None:
        super().__init__(message)
        self.message = message
        self.status_code = status_code
        self.code = code
        self.payload = payload or {}


def parse_sse_lines(lines: Iterable[str | bytes]) -> Iterator[dict[str, Any]]:
    """Parses an iterable of raw SSE lines into decoded `SidecarEvent` dicts."""
    frame_id: int | None = None
    event_name = ""
    data_lines: list[str] = []

    def _build_event() -> dict[str, Any] | None:
        if not data_lines:
            return None
        raw_json = "\n".join(data_lines)
        parsed = json.loads(raw_json)
        if isinstance(parsed, dict):
            if "sequence" not in parsed and frame_id is not None:
                parsed["sequence"] = frame_id
            if "method" not in parsed and event_name:
                parsed["method"] = event_name
            return parsed
        return {
            "sequence": frame_id or 0,
            "method": event_name,
            "params": parsed,
        }

    for raw in lines:
        line = (
            raw.decode("utf-8", errors="replace")
            if isinstance(raw, (bytes, bytearray))
            else raw
        ).rstrip("\r\n")
        if not line:
            evt = _build_event()
            frame_id = None
            event_name = ""
            data_lines = []
            if evt is not None:
                yield evt
            continue
        if line.startswith(":"):
            # SSE keepalive comment (e.g. `: ping`)
            continue
        if line.startswith("id:"):
            raw_id = line[3:].strip()
            frame_id = int(raw_id) if raw_id.isdigit() else None
        elif line.startswith("event:"):
            event_name = line[6:].strip()
        elif line.startswith("data:"):
            data_lines.append(line[5:].lstrip(" "))

    trailing = _build_event()
    if trailing is not None:
        yield trailing


ApprovalHandler = Callable[[dict[str, Any]], Any]
EventHandler = Callable[[dict[str, Any]], None]


class OpenHarnessClient:
    """Zero-dependency HTTP + SSE client for `openharness serve`."""

    def __init__(
        self,
        base_url: str = "http://127.0.0.1:8787",
        *,
        auth_token: str | None = None,
        timeout: float = 30.0,
    ) -> None:
        self.base_url = base_url.rstrip("/")
        self.auth_token = auth_token
        self.timeout = timeout

    def _headers(self, extra: dict[str, str] | None = None) -> dict[str, str]:
        headers: dict[str, str] = {"Accept": "application/json"}
        if self.auth_token:
            headers["Authorization"] = f"Bearer {self.auth_token}"
            headers["X-OpenHarness-Token"] = self.auth_token
        if extra:
            headers.update(extra)
        return headers

    def _request_json(
        self,
        method: str,
        path: str,
        payload: dict[str, Any] | None = None,
        query: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        url = f"{self.base_url}{path}"
        if query:
            clean_q = {k: str(v) for k, v in query.items() if v is not None}
            if clean_q:
                url = f"{url}?{urllib.parse.urlencode(clean_q)}"

        body_bytes: bytes | None = None
        extra_headers: dict[str, str] = {}
        if payload is not None:
            body_bytes = json.dumps(payload).encode("utf-8")
            extra_headers["Content-Type"] = "application/json"

        req = urllib.request.Request(
            url,
            data=body_bytes,
            headers=self._headers(extra_headers),
            method=method,
        )
        try:
            with urllib.request.urlopen(req, timeout=self.timeout) as resp:
                raw = resp.read().decode("utf-8")
                return json.loads(raw) if raw else {}
        except urllib.error.HTTPError as exc:
            try:
                raw_err = exc.read().decode("utf-8", errors="replace")
                reason = exc.reason
                status_code = exc.code
            finally:
                exc.close()
            try:
                err_json = json.loads(raw_err) if raw_err else {}
            except json.JSONDecodeError:
                err_json = {"error": raw_err or reason}
            msg = str(err_json.get("error") or f"HTTP {status_code}: {reason}")
            code = str(err_json.get("code") or "http_error")
            raise OpenHarnessError(
                msg,
                status_code=status_code,
                code=code,
                payload=err_json if isinstance(err_json, dict) else {},
            ) from exc

    def health(self) -> dict[str, Any]:
        """Checks sidecar liveness via `GET /healthz`."""
        return self._request_json("GET", "/healthz")

    def list_presets(self) -> list[dict[str, Any]]:
        """Returns scenario presets from `GET /v1/presets` with built-in fallback."""
        try:
            resp = self._request_json("GET", "/v1/presets")
            items = resp if isinstance(resp, list) else resp.get("presets")
            if isinstance(items, list) and items:
                return list(items)
        except OpenHarnessError as exc:
            if exc.status_code != 404:
                raise
        return [dict(v) for v in BUILTIN_PRESETS.values()]

    def get_policy(self) -> dict[str, Any]:
        """Return the host policy summary, or disabled for pre-policy sidecars."""
        try:
            return self._request_json("GET", "/v1/policy")
        except OpenHarnessError as exc:
            if exc.status_code == 404:
                return {"enabled": False}
            raise

    def list_experiences(self) -> list[dict[str, Any]]:
        """Lists ExperienceBank entries from `GET /v1/experiences`.

        Gracefully returns `[]` when the sidecar does not expose `/v1/experiences`
        (HTTP 404) or when no experiences are loaded.
        """
        try:
            resp = self._request_json("GET", "/v1/experiences")
        except OpenHarnessError as exc:
            if exc.status_code == 404:
                return []
            raise
        if isinstance(resp, list):
            return list(resp)
        items = resp.get("experiences")
        if isinstance(items, list):
            return list(items)
        alt = resp.get("items")
        return list(alt) if isinstance(alt, list) else []

    def create_session(
        self,
        *,
        title: str | None = None,
        workspace: str | None = None,
        permission_ruleset: str | None = None,
        complexity: str | None = None,
        max_steps: int | None = None,
        required_files: list[str] | None = None,
        preset: str | None = None,
        command_policy_profile: str | None = None,
        allowed_namespaces: list[str] | None = None,
        session_id: str | None = None,
        experience: dict[str, Any] | None = None,
        trace_id: str | None = None,
        thinking: str | bool | dict[str, Any] | None = None,
        reasoning_effort: str | None = None,
        temperature: float | None = None,
        max_output_tokens: int | None = None,
        max_tokens: int | None = None,
        **extra: Any,
    ) -> dict[str, Any]:
        """Creates a durable session (`POST /v1/sessions`)."""
        resolved = resolve_preset(preset)
        norm_exp = normalize_experience_config(experience)
        body: dict[str, Any] = {}
        if resolved:
            body["preset"] = resolved["id"]
            body["permission_ruleset"] = resolved["permission_ruleset"]
            body["complexity"] = resolved["complexity"]
        if session_id is not None:
            body["session_id"] = session_id
        if title is not None:
            body["title"] = title
        if workspace is not None:
            body["workspace"] = workspace
        if permission_ruleset is not None:
            body["permission_ruleset"] = permission_ruleset
        if complexity is not None:
            body["complexity"] = complexity
        if max_steps is not None:
            body["max_steps"] = max_steps
        if required_files is not None:
            body["required_files"] = required_files
        if norm_exp is not None:
            body["experience"] = norm_exp
        if trace_id is not None:
            body["trace_id"] = trace_id
        if command_policy_profile is not None:
            body["command_policy_profile"] = command_policy_profile
        if allowed_namespaces is not None:
            body["allowed_namespaces"] = allowed_namespaces
        body.update(_generation_options(thinking, reasoning_effort, temperature, max_output_tokens, max_tokens))
        body.update(extra)
        return self._request_json("POST", "/v1/sessions", payload=body)

    def list_sessions(self) -> list[dict[str, Any]]:
        """Lists persisted sessions (`GET /v1/sessions`)."""
        resp = self._request_json("GET", "/v1/sessions")
        return list(resp.get("sessions", []))

    def get_session(self, session_id: str) -> dict[str, Any]:
        """Fetch the ledger, artifacts, executions, lineage and latest_watchdog."""
        sid = urllib.parse.quote(session_id, safe="")
        return self._request_json("GET", f"/v1/sessions/{sid}")

    def start_turn(
        self,
        session_id: str,
        prompt: str,
        *,
        preset: str | None = None,
        command_policy_profile: str | None = None,
        allowed_namespaces: list[str] | None = None,
        async_mode: bool = True,
        experience: dict[str, Any] | None = None,
        trace_id: str | None = None,
        thinking: str | bool | dict[str, Any] | None = None,
        reasoning_effort: str | None = None,
        temperature: float | None = None,
        max_output_tokens: int | None = None,
        max_tokens: int | None = None,
        **options: Any,
    ) -> dict[str, Any]:
        """Submits a turn (`POST /v1/sessions/{session_id}/turns`)."""
        resolved = resolve_preset(preset)
        norm_exp = normalize_experience_config(experience)
        body: dict[str, Any] = {"prompt": prompt, "async": async_mode}
        if resolved:
            body["preset"] = resolved["id"]
            for field in (
                "permission_ruleset",
                "complexity",
                "fold_max_bytes",
                "fold_max_lines",
                "context_token_budget",
                "required_commands",
            ):
                # Preserve the host preset's low watermark unless the caller overrides the budget.
                if field == "context_token_budget" and "compaction_low_watermark_tokens" in resolved:
                    continue
                if field in resolved:
                    body[field] = resolved[field]
        if norm_exp is not None:
            body["experience"] = norm_exp
        if trace_id is not None:
            body["trace_id"] = trace_id
        if command_policy_profile is not None:
            body["command_policy_profile"] = command_policy_profile
        if allowed_namespaces is not None:
            body["allowed_namespaces"] = allowed_namespaces
        body.update(_generation_options(thinking, reasoning_effort, temperature, max_output_tokens, max_tokens))
        for key, value in options.items():
            if value is not None:
                body[key] = value
        sid = urllib.parse.quote(session_id, safe="")
        return self._request_json("POST", f"/v1/sessions/{sid}/turns", payload=body)

    def get_turn(self, turn_id: str) -> dict[str, Any]:
        """Return the turn snapshot including kernel_protection and watchdog."""
        tid = urllib.parse.quote(turn_id, safe="")
        return self._request_json("GET", f"/v1/turns/{tid}")

    def cancel_turn(self, turn_id: str) -> dict[str, Any]:
        """Idempotently cancels an active or paused turn (`POST /v1/turns/{turn_id}/cancel`)."""
        tid = urllib.parse.quote(turn_id, safe="")
        return self._request_json("POST", f"/v1/turns/{tid}/cancel", payload={})

    def resolve_approval(
        self,
        turn_id: str,
        request_id: str,
        approved: bool = True,
        *,
        reason: str | None = None,
    ) -> dict[str, Any]:
        """Approves or denies a paused tool execution request."""
        tid = urllib.parse.quote(turn_id, safe="")
        rid = urllib.parse.quote(request_id, safe="")
        payload: dict[str, Any] = {"decision": "approve" if approved else "deny"}
        if reason:
            payload["reason"] = reason
        return self._request_json(
            "POST", f"/v1/turns/{tid}/approvals/{rid}", payload=payload
        )

    def read_artifact(
        self,
        session_id: str,
        artifact_id: str,
        offset: int = 0,
        limit: int = 100,
    ) -> dict[str, Any]:
        """Reads a line-numbered paginated slice of a folded session artifact."""
        sid = urllib.parse.quote(session_id, safe="")
        aid = urllib.parse.quote(artifact_id, safe="")
        return self._request_json(
            "GET",
            f"/v1/sessions/{sid}/artifacts/{aid}",
            query={"offset": max(0, offset), "limit": max(1, limit)},
        )

    def stream_events(
        self,
        turn_id: str,
        cursor: int = 0,
        *,
        follow: bool = True,
        timeout_ms: int = 25000,
    ) -> Iterator[dict[str, Any]]:
        """Streams SSE `SidecarEvent` dicts from `GET /v1/turns/{turn_id}/events`.

        Automatically resumes from the latest `sequence` using `Last-Event-ID`
        and `?cursor=` without replaying seen events if an intermediate HTTP
        poll window closes while a turn is still running or awaiting approval.
        """
        tid = urllib.parse.quote(turn_id, safe="")
        current_cursor = max(0, int(cursor))
        http_timeout = max(self.timeout, (timeout_ms / 1000.0) + 5.0)

        while True:
            query = urllib.parse.urlencode(
                {
                    "cursor": str(current_cursor),
                    "follow": "true" if follow else "false",
                    "timeout_ms": str(timeout_ms),
                }
            )
            url = f"{self.base_url}/v1/turns/{tid}/events?{query}"
            extra_headers = {"Accept": "text/event-stream"}
            if current_cursor > 0:
                extra_headers["Last-Event-ID"] = str(current_cursor)

            req = urllib.request.Request(
                url, headers=self._headers(extra_headers), method="GET"
            )
            saw_terminal = False
            try:
                with urllib.request.urlopen(req, timeout=http_timeout) as resp:
                    for event in parse_sse_lines(resp):
                        seq = int(event.get("sequence") or 0)
                        if seq > 0 and seq <= current_cursor:
                            continue
                        if seq > 0:
                            current_cursor = seq
                        yield event
                        if event.get("method") in TERMINAL_EVENT_METHODS:
                            saw_terminal = True
                            break
            except urllib.error.HTTPError as exc:
                try:
                    raw_err = exc.read().decode("utf-8", errors="replace")
                    reason = exc.reason
                    status_code = exc.code
                finally:
                    exc.close()
                try:
                    err_json = json.loads(raw_err) if raw_err else {}
                except json.JSONDecodeError:
                    err_json = {"error": raw_err or reason}
                raise OpenHarnessError(
                    str(err_json.get("error") or f"HTTP {status_code}"),
                    status_code=status_code,
                    code=str(err_json.get("code") or "http_error"),
                    payload=err_json if isinstance(err_json, dict) else {},
                ) from exc

            if saw_terminal or not follow:
                return

            snap = self.get_turn(turn_id)
            if str(snap.get("status", "")).lower() in TERMINAL_TURN_STATUSES:
                for event in self.stream_events(
                    turn_id, cursor=current_cursor, follow=False, timeout_ms=5000
                ):
                    yield event
                return
            time.sleep(0.05)

    def run_with_approval(
        self,
        prompt: str,
        *,
        preset: str | None = "",
        command_policy_profile: str | None = None,
        allowed_namespaces: list[str] | None = None,
        session_id: str | None = None,
        title: str | None = None,
        experience: dict[str, Any] | None = None,
        trace_id: str | None = None,
        thinking: str | bool | dict[str, Any] | None = None,
        reasoning_effort: str | None = None,
        temperature: float | None = None,
        max_output_tokens: int | None = None,
        max_tokens: int | None = None,
        on_approval: ApprovalHandler | None = None,
        on_event: EventHandler | None = None,
        **turn_options: Any,
    ) -> dict[str, Any]:
        """Runs a full turn end-to-end, handling inline tool approvals via callback.

        `on_approval(request_dict)` may return:
        - `bool` (`True` to approve, `False` to deny)
        - `(bool, reason_str)` tuple
        - `{"approved": bool, "reason": optional_str}` dict
        When `on_approval` is omitted, any tool hitting `ask` is denied fail-closed.
        """
        # An omitted preset selects open-evolve on a new unrestricted session.
        # Explicit None keeps inheriting server defaults without a policy probe.
        if (
            preset == ""
            and not session_id
            and command_policy_profile is None
            and allowed_namespaces is None
            and not self.get_policy().get("host_locked")
        ):
            preset = "open-evolve"
        generation = _generation_options(thinking, reasoning_effort, temperature, max_output_tokens, max_tokens)
        active_session_id = session_id
        if not active_session_id:
            session = self.create_session(
                title=title or prompt[:60],
                preset=preset,
                command_policy_profile=command_policy_profile,
                allowed_namespaces=allowed_namespaces,
                permission_ruleset=turn_options.get("permission_ruleset"),
                complexity=turn_options.get("complexity"),
                experience=experience,
                trace_id=trace_id,
                **generation,
            )
            active_session_id = str(session["session_id"])

        started = self.start_turn(
            active_session_id,
            prompt,
            preset=preset,
            command_policy_profile=command_policy_profile,
            allowed_namespaces=allowed_namespaces,
            async_mode=True,
            experience=experience,
            trace_id=trace_id,
            **generation,
            **turn_options,
        )
        turn_id = str(started["turn_id"])

        for event in self.stream_events(turn_id, cursor=0, follow=True):
            if on_event is not None:
                on_event(event)
            if event.get("method") == "turn/approval_requested":
                req = event.get("params") or {}
                request_id = str(req.get("request_id") or "")
                if not request_id:
                    continue
                approved, reason = _evaluate_approval_callback(on_approval, req)
                try:
                    self.resolve_approval(
                        turn_id, request_id, approved=approved, reason=reason
                    )
                except OpenHarnessError as exc:
                    if exc.status_code != 409:
                        raise

        return self.get_turn(turn_id)


def _evaluate_approval_callback(
    callback: ApprovalHandler | None, request: dict[str, Any]
) -> tuple[bool, str | None]:
    if callback is None:
        return False, "no approval handler configured"
    decision = callback(request)
    if isinstance(decision, tuple) and len(decision) == 2:
        return bool(decision[0]), (str(decision[1]) if decision[1] else None)
    if isinstance(decision, dict):
        approved = bool(
            decision.get("approved", decision.get("decision") == "approve")
        )
        raw_reason = decision.get("reason")
        return approved, (str(raw_reason) if raw_reason else None)
    return bool(decision), None
