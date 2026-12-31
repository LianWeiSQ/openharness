// Run with Node.js 22.18+ using its built-in TypeScript support.
import assert from "node:assert/strict";
import test from "node:test";
import { BUILTIN_PRESETS, OpenHarnessClient, resolvePreset } from "./openharness.ts";

test("the fallback catalog and deprecated aliases match the sidecar", (t) => {
  assert.deepEqual(Object.keys(BUILTIN_PRESETS), ["guarded-fix", "repo-doctor", "sandbox"]);
  assert.equal(resolvePreset("default").permission_ruleset, "plan_only");
  for (const name of ["log-triage", "k8s-triage", "gpu-doctor", "airgap-diag"]) {
    assert.throws(() => resolvePreset(name), /Unknown preset/);
  }
  const warn = t.mock.method(console, "warn", () => {});
  for (const name of ["open-evolve", "coding-sandbox", "swe-bench"]) {
    assert.equal(resolvePreset(name).id, "sandbox");
    const [message] = warn.mock.calls.at(-1).arguments;
    assert.ok(message.includes(name) && message.includes("deprecated") && message.includes("sandbox"));
  }
  assert.equal(warn.mock.callCount(), 3);
});

test("new sessions request approval unless the host is locked or sandbox is explicit", async () => {
  for (const [locked, options, expected] of [
    [false, {}, "guarded-fix"],
    [true, {}, undefined],
    [false, { preset: "sandbox" }, "sandbox"],
  ]) {
    const sent = [];
    const client = new OpenHarnessClient({
      fetchImpl: async (url, init) => {
        if (url.endsWith("/v1/policy")) return Response.json({ host_locked: locked });
        if (init.method === "POST") sent.push(JSON.parse(init.body));
        if (url.endsWith("/v1/sessions")) return Response.json({ session_id: "s" });
        return Response.json({ turn_id: "t", status: "completed" });
      },
    });
    client.streamEvents = async function* () {};
    await client.createSession(options);
    await client.runWithApproval("inspect", options);
    assert.equal(sent.length, 3);
    for (const body of sent) {
      assert.equal(body.preset, expected);
      assert.equal(body.permission_ruleset, expected && BUILTIN_PRESETS[expected].permission_ruleset);
    }
  }
});
