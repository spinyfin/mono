import assert from "node:assert/strict";
import { mkdtempSync, writeFileSync, readFileSync, statSync } from "node:fs";
import { join } from "node:path";
import plugin from "./boss-bedrock-plugin.mjs";

const home = mkdtempSync(join(process.env.TEST_TMPDIR, "plugin-"));
const guards = join(home, "guards.json");
process.env.OPENCODE_BOSS_HOME = home;
process.env.OPENCODE_BOSS_GUARDS = guards;
process.env.AWS_BEARER_TOKEN_BEDROCK = "fake-secret";
const client = {
  auth: { set: async () => {} },
  session: {
    message: async () => ({
      data: { info: { modelID: "mock", time: { created: 1 }, agent: "compaction" } },
    }),
    get: async () => ({ data: { parentID: "root" } }),
  },
};
const hooks = await plugin({ client, directory: home });
const before = () =>
  hooks["tool.execute.before"](
    { tool: "bash", sessionID: "child", callID: "call" },
    { args: { command: "true" } },
  );
const script = join(home, "guard.mjs");
function guard(source) {
  writeFileSync(script, source);
  writeFileSync(guards, JSON.stringify([[process.execPath, script]]));
}
await assert.rejects(before, /ENOENT/);
writeFileSync(guards, "[]");
await assert.rejects(before, /missing/);
writeFileSync(guards, JSON.stringify([["relative-program"]]));
await assert.rejects(before, /absolute/);
writeFileSync(guards, JSON.stringify([[join(home, "nonexistent")]]));
await assert.rejects(before, /denied/);
for (const source of [
  "process.exit(2)",
  "process.exit(1)",
  'console.log("broken-json")',
  'console.log("null")',
  'console.log("[]")',
  'console.log(JSON.stringify({decision:"block"}))',
  'console.log(JSON.stringify({hookSpecificOutput:{permissionDecision:"deny"}}))',
  'console.log(JSON.stringify({hookSpecificOutput:{permissionDecision:"ask"}}))',
]) {
  guard(source);
  await assert.rejects(before, /denied|invalid/);
}
guard(
  'if (process.env.AWS_BEARER_TOKEN_BEDROCK) process.exit(3); console.log(JSON.stringify({hookSpecificOutput:{permissionDecision:"allow"}}))',
);
await before();
guard(
  'const payload = JSON.parse(await Bun.stdin.text()); await Bun.write("payload.json", JSON.stringify(payload));',
);
await hooks["tool.execute.before"](
  { tool: "apply_patch", sessionID: "root", callID: "patch" },
  { args: { patchText: "*** Begin Patch\n*** Delete File: protected.txt\n*** End Patch" } },
);
let payload = JSON.parse(readFileSync(join(home, "payload.json"), "utf8"));
assert.equal(payload.tool_name, "apply_patch");
assert.equal(
  payload.tool_input.input,
  "*** Begin Patch\n*** Delete File: protected.txt\n*** End Patch",
);
await hooks["tool.execute.before"](
  { tool: "bash", sessionID: "child", callID: "workdir" },
  { args: { command: "true", workdir: "nested" } },
);
payload = JSON.parse(readFileSync(join(home, "payload.json"), "utf8"));
assert.equal(payload.cwd, join(home, "nested"));
assert.equal(payload.tool_input.path, payload.cwd);
guard("await new Promise(resolve => setTimeout(resolve, 60000))");
await assert.rejects(before, /denied/);
const output = { env: {} };
await hooks["shell.env"]({}, output);
assert.equal(output.env.AWS_BEARER_TOKEN_BEDROCK, "");

const fetcher = (await hooks.auth.loader()).fetch;
const realFetch = globalThis.fetch;
const realRandom = Math.random;
try {
  Math.random = () => 0;
  let attempts = 0;
  globalThis.fetch = async () => {
    attempts++;
    return new Response("", {
      status: 429,
      headers: { "x-amzn-requestid": "mock-limit", "retry-after-ms": "1" },
    });
  };
  assert.equal((await fetcher("http://localhost")).status, 429);
  assert.equal(attempts, 7);
  const rows = readFileSync(join(home, "throttle-events.jsonl"), "utf8")
    .trim()
    .split("\n")
    .map(JSON.parse);
  assert.equal(rows.at(-1).streak, 7);
  assert.equal(rows.at(-1).backoff_ms, 0);
  assert.equal(rows[0].backoff_ms, 1);
  const controller = new AbortController();
  controller.abort();
  await assert.rejects(() => fetcher("http://localhost", { signal: controller.signal }), /abort/i);
} finally {
  globalThis.fetch = realFetch;
  Math.random = realRandom;
}
const event = {
  type: "message.part.updated",
  properties: {
    time: 2,
    part: {
      type: "step-finish",
      id: "part",
      messageID: "message",
      sessionID: "child",
      tokens: { input: 11, output: 7, cache: { read: 13, write: 17 } },
    },
  },
};
await Promise.all([hooks.event({ event }), hooks.event({ event })]);
const usage = readFileSync(join(home, "usage.jsonl"), "utf8").trim().split("\n").map(JSON.parse);
assert.equal(usage.length, 1);
assert.equal(usage[0].is_subagent, true);
assert.equal(usage[0].is_compaction, true);
assert.equal(statSync(join(home, "usage.jsonl")).mode & 0o777, 0o600);
assert.equal(statSync(join(home, "throttle-events.jsonl")).mode & 0o777, 0o600);
console.log(
  "Plugin guard failures, retry limit, cancellation, and concurrent usage deduplication passed",
);
