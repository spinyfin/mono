import assert from "node:assert/strict";
import {
  mkdtempSync,
  existsSync,
  writeFileSync,
  readFileSync,
  statSync,
  renameSync,
  mkdirSync,
  rmdirSync,
} from "node:fs";
import { join, resolve } from "node:path";
import plugin from "./boss-bedrock-plugin.mjs";

const checkleftGuard = resolve(process.argv[2]);
const python3 = Bun.which("python3");
assert.ok(python3, "python3 must be available in test environment");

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
const denialRows = () =>
  existsSync(join(home, "guard-denials.jsonl"))
    ? readFileSync(join(home, "guard-denials.jsonl"), "utf8").trim().split("\n").map(JSON.parse)
    : [];
const before = async (tool = "bash", args = { command: "true" }) => {
  const count = denialRows().length;
  try {
    await hooks["tool.execute.before"]({ tool, sessionID: "child", callID: "call" }, { args });
  } catch (error) {
    assert.ok(denialRows().length > count, "every denial appends a fresh record");
    const record = denialRows().at(-1);
    assert.equal(record.call_id, "call");
    assert.equal(record.session_id, "child");
    assert.ok(record.guard);
    assert.ok(record.outcome);
    assert.ok(Number.isInteger(record.duration_ms) && record.duration_ms >= 0);
    assert.ok(record.reason);
    assert.doesNotMatch(JSON.stringify(record), /fake-secret/);
    assert.equal(statSync(join(home, "guard-denials.jsonl")).mode & 0o777, 0o600);
    throw error;
  }
};
const script = join(home, "guard.mjs");
function guard(source, extra = {}) {
  writeFileSync(script, source);
  writeFileSync(guards, JSON.stringify([{ argv: [process.execPath, script], ...extra }]));
}

// Internal repair errors must reach the model even without a guard file.
await before("invalid", { tool: "unknown", error: "invalid arguments" });
await assert.rejects(() => before("unknown"), /unsupported tool/);

// Guard file and schema validation.
await assert.rejects(before, /ENOENT/);
writeFileSync(guards, "broken-json");
await assert.rejects(before, /JSON|Unexpected/);
writeFileSync(guards, "[]");
await assert.rejects(before, /missing/);
writeFileSync(guards, JSON.stringify([[process.execPath, script]]));
await assert.rejects(before, /object/);
writeFileSync(guards, JSON.stringify([{ argv: ["relative-program"] }]));
await assert.rejects(before, /absolute/);
writeFileSync(guards, JSON.stringify([{ argv: [process.execPath, script], matcher: 123 }]));
await assert.rejects(before, /matcher/);
writeFileSync(guards, JSON.stringify([{ argv: [process.execPath, script], timeout_sec: 0 }]));
await assert.rejects(before, /timeout_sec/);
writeFileSync(guards, JSON.stringify([{ argv: [process.execPath, script], timeout_sec: -5 }]));
await assert.rejects(before, /timeout_sec/);
writeFileSync(guards, JSON.stringify([{ argv: [join(home, "nonexistent")] }]));
await assert.rejects(before, /denied/);

// Fail-closed decisions and malformed responses.
for (const source of [
  "process.exit(2)",
  "process.exit(1)",
  'console.log("broken-json")',
  'console.log("null")',
  'console.log("[]")',
  'console.log(JSON.stringify({decision:"block"}))',
  'console.log(JSON.stringify({decision:"unknown"}))',
  "console.log(JSON.stringify({continue:false}))",
  'console.log(JSON.stringify({hookSpecificOutput:"bad"}))',
  'console.log(JSON.stringify({hookSpecificOutput:{permissionDecision:"deny"}}))',
  'console.log(JSON.stringify({hookSpecificOutput:{permissionDecision:"ask"}}))',
]) {
  guard(source);
  await assert.rejects(before, /denied|invalid/);
}

// Both `approve` and `allow` are accepted at top-level and in hookSpecificOutput.
for (const payload of [
  { decision: "approve" },
  { decision: "allow" },
  { hookSpecificOutput: { permissionDecision: "approve" } },
  { hookSpecificOutput: { permissionDecision: "allow" } },
]) {
  guard(
    `if (process.env.AWS_BEARER_TOKEN_BEDROCK) process.exit(3); console.log(${JSON.stringify(JSON.stringify(payload))})`,
  );
  await before();
}

// Denial reason propagation and secret redaction.
guard(
  'console.log(JSON.stringify({decision:"block",reason:"checkleft failed: run bin/checkleft fix"}))',
);
await assert.rejects(before, /checkleft failed: run bin\/checkleft fix/);

guard(
  'console.log(JSON.stringify({hookSpecificOutput:{permissionDecision:"deny",permissionDecisionReason:"push blocked: fix lint"}}))',
);
await assert.rejects(before, /push blocked: fix lint/);

guard('console.log(JSON.stringify({decision:"block",reason:"bad token fake-secret leaked"}))');
await assert.rejects(before, (err) => {
  assert.match(err.message, /bad token \[REDACTED\] leaked/);
  assert.doesNotMatch(err.message, /fake-secret/);
  return true;
});

// Empty reasons must fall through to the next nonblank structured field or stderr.
for (const [decision, expected] of [
  [
    { reason: "", hookSpecificOutput: { permissionDecisionReason: "nested reason" } },
    /nested reason/,
  ],
  [
    {
      reason: "  ",
      hookSpecificOutput: { permissionDecisionReason: "\t" },
      stopReason: "stop reason",
    },
    /stop reason/,
  ],
  [{ reason: "  ", stopReason: " " }, /stderr fallback/],
]) {
  guard(
    `console.error("stderr fallback"); console.log(${JSON.stringify(JSON.stringify({ decision: "block", ...decision }))})`,
  );
  await assert.rejects(before, expected);
}

// Inner denial records are also durable and redacted.
const inner = {
  guard: "inner-policy",
  outcome: "exit_code",
  duration_ms: 17,
  call_id: "call",
  reason: "inner fake-secret",
};
guard(
  `console.error("Boss PreToolUse denial " + ${JSON.stringify(JSON.stringify(inner))}); process.exit(2)`,
);
await assert.rejects(before, /inner-policy/);
assert.deepEqual(denialRows().at(-2), {
  ...inner,
  session_id: "child",
  reason: "inner [REDACTED]",
});

// A failed append preserves the denial and reports the persistence failure.
const denialPath = join(home, "guard-denials.jsonl");
const savedDenials = join(home, "saved-denials.jsonl");
renameSync(denialPath, savedDenials);
mkdirSync(denialPath);
guard('console.log(JSON.stringify({decision:"block",reason:"protected path"}))');
try {
  await assert.rejects(
    () =>
      hooks["tool.execute.before"](
        { tool: "bash", sessionID: "child", callID: "call" },
        { args: { command: "true" } },
      ),
    /protected path.*denial diagnostic persistence failed/,
  );
} finally {
  rmdirSync(denialPath);
  renameSync(savedDenials, denialPath);
}

// UTF-8 bytes split across writes survive retention and truncation without replacement characters.
guard(`
const bytes = Buffer.from("€".repeat(600000) + " final refusal");
for (let offset = 0; offset < bytes.length; offset += 997) {
  await Bun.write(Bun.stderr, bytes.subarray(offset, offset + 997));
}
process.exit(2);
`);
await assert.rejects(before, (error) => {
  assert.match(error.message, /final refusal/);
  assert.doesNotMatch(error.message, /\uFFFD/);
  return true;
});

// Nonzero exits must retain structured reasons and stderr. An allow on stdout
// must never override a failed guard process.
for (const [source, expected] of [
  [
    'console.log(JSON.stringify({decision:"block",reason:"protected path"})); process.exit(2)',
    /protected path/,
  ],
  [
    'console.error("policy refused: fake-secret"); process.exit(2)',
    /code 2: policy refused: \[REDACTED\]/,
  ],
  ['console.log(JSON.stringify({decision:"allow"})); process.exit(1)', /code 1/],
  ['throw new Error("guard crashed: fake-secret")', /guard crashed: \[REDACTED\]/],
  ['process.kill(process.pid, "SIGKILL")', /crashed with signal SIGKILL/],
  [
    'console.log("null"); console.error("policy refused: fake-secret"); process.exit(2)',
    /code 2: policy refused: \[REDACTED\]/,
  ],
]) {
  guard(source, { name: "test-policy" });
  await assert.rejects(before, expected);
}

guard(
  'console.error("x".repeat(2 * 1024 * 1024)); console.log(JSON.stringify({decision:"allow"}))',
);
await before();

guard(
  'await Bun.write(Bun.stderr, "x".repeat(2 * 1024 * 1024) + "\\nfinal refusal fake-secret"); process.exit(2)',
);
await assert.rejects(before, (error) => {
  assert.match(error.message, /final refusal \[REDACTED\]/);
  assert.doesNotMatch(error.message, /fake-secret/);
  return true;
});

// Parallel calls retain their own denial reason and searchable diagnostic.
guard(
  'const p = JSON.parse(await Bun.stdin.text()); await new Promise(r => setTimeout(r, p.tool_input.delay)); console.error("refused " + p.tool_use_id + " fake-secret"); process.exit(2)',
  { name: "parallel-policy" },
);
const diagnostics = [];
const originalError = console.error;
console.error = (line) => diagnostics.push(line);
try {
  const results = await Promise.allSettled(
    [100, 0, 40].map((delay, index) =>
      hooks["tool.execute.before"](
        { tool: "bash", sessionID: "parallel", callID: `call-${index}` },
        { args: { command: "true", delay } },
      ),
    ),
  );
  for (const [index, result] of results.entries()) {
    assert.equal(result.status, "rejected");
    assert.match(result.reason.message, new RegExp(`refused call-${index} \\[REDACTED\\]`));
    const row = diagnostics
      .map((line) => JSON.parse(line.slice("Boss PreToolUse denial ".length)))
      .find((row) => row.call_id === `call-${index}`);
    assert.equal(row.guard, "parallel-policy");
    assert.equal(row.outcome, "exit_code");
    assert.ok(row.duration_ms >= 0);
    assert.deepEqual(
      denialRows().find((saved) => saved.call_id === `call-${index}`),
      row,
    );
  }
  assert.equal(diagnostics.length, 3);
  assert.ok(diagnostics.every((line) => !line.includes("fake-secret")));
} finally {
  console.error = originalError;
}

// Payload normalization for apply_patch and bash workdir.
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

// Matcher filtering: Bash-only guard denies Bash but skips Read; wildcard runs on both.
guard('console.log(JSON.stringify({decision:"block",reason:"bash only"}))', { matcher: "Bash" });
await assert.rejects(() => before("bash", { command: "true" }), /bash only/);
await before("read", { filePath: join(home, "short.txt") });

guard('console.log(JSON.stringify({decision:"block",reason:"all tools"}))', { matcher: ".*" });
await assert.rejects(() => before("read", { filePath: join(home, "short.txt") }), /all tools/);

// Real materialized Boss guard: checkleft_push_guard.py (approve + block with reason + matcher).
const shortFile = join(home, "short.txt");
writeFileSync(shortFile, "line\n".repeat(10));
const checkleft = join(home, "checkleft");
writeFileSync(checkleft, "#!/bin/sh\necho 'lint/example: broken'\nexit 1\n", { mode: 0o755 });
process.env.BOSS_CHECKLEFT_BIN = checkleft;
writeFileSync(
  guards,
  JSON.stringify([{ argv: [python3, checkleftGuard], matcher: "Bash", timeout_sec: 30 }]),
);
await before("bash", { command: "true" });
await assert.rejects(
  () => before("bash", { command: "jj git push" }),
  /Push blocked:[\s\S]*lint\/example: broken/,
);
await before("read", { filePath: shortFile });
delete process.env.BOSS_CHECKLEFT_BIN;

// Per-guard timeout enforcement and non-blocking async execution.
guard("await new Promise(resolve => setTimeout(resolve, 60000))", { timeout_sec: 0.2 });
await assert.rejects(before, /timed out after 200 ms/);

guard(
  'await new Promise(resolve => setTimeout(resolve, 250)); console.log(JSON.stringify({decision:"approve"}))',
  { timeout_sec: 5 },
);
let timerFiredDuringGuard = false;
const guardPromise = before();
await new Promise((resolveTimer) =>
  setTimeout(() => {
    timerFiredDuringGuard = true;
    resolveTimer();
  }, 50),
);
await guardPromise;
assert.equal(timerFiredDuringGuard, true);

// Shell env scrubbing.
const output = { env: {} };
await hooks["shell.env"]({}, output);
assert.equal(output.env.AWS_BEARER_TOKEN_BEDROCK, "");

// Auth fetch wrapper: injects real bearer token, fails closed when missing, retries 429s.
const fetcher = (await hooks.auth.loader()).fetch;
const realFetch = globalThis.fetch;
const realRandom = Math.random;
try {
  Math.random = () => 0;
  let observedAuth;
  let attempts = 0;
  globalThis.fetch = async (_url, init) => {
    observedAuth = new Headers(init?.headers).get("authorization");
    attempts++;
    return new Response("", {
      status: 429,
      headers: { "x-amzn-requestid": "mock-limit", "retry-after-ms": "1" },
    });
  };
  assert.equal(
    (
      await fetcher("http://localhost", {
        headers: { Authorization: "Bearer boss-plugin" },
      })
    ).status,
    429,
  );
  assert.equal(observedAuth, "Bearer fake-secret");
  assert.equal(attempts, 7);
  const rows = readFileSync(join(home, "throttle-events.jsonl"), "utf8")
    .trim()
    .split("\n")
    .map(JSON.parse);
  assert.equal(rows.at(-1).streak, 7);
  assert.equal(rows.at(-1).backoff_ms, 0);
  assert.equal(rows[0].backoff_ms, 1);
  assert.equal(new Set(rows.map((row) => row.call_id)).size, 1);
  // First-try successes are recorded too: the engine's rolling 429 share needs the denominator.
  const throttledFetch = globalThis.fetch;
  globalThis.fetch = async () =>
    new Response("", { status: 200, headers: { "x-amzn-requestid": "mock-ok" } });
  assert.equal((await fetcher("http://localhost")).status, 200);
  globalThis.fetch = throttledFetch;
  const last = readFileSync(join(home, "throttle-events.jsonl"), "utf8")
    .trim()
    .split("\n")
    .map(JSON.parse)
    .at(-1);
  assert.equal(last.status, 200);
  assert.equal(last.attempt, 0);
  assert.equal(last.streak, 0);
  assert.notEqual(last.call_id, rows[0].call_id);
  assert.equal(last["x-amzn-requestid"], "mock-ok");
  // A failed denominator write must preserve the successful, billed response.
  const telemetry = join(home, "throttle-events.jsonl");
  const savedTelemetry = join(home, "saved-throttle-events.jsonl");
  renameSync(telemetry, savedTelemetry);
  mkdirSync(telemetry);
  const realError = console.error;
  const errors = [];
  console.error = (line) => errors.push(line);
  const success = new Response("billed response", { status: 200 });
  globalThis.fetch = async () => success;
  try {
    const response = await fetcher("http://localhost");
    assert.equal(response, success);
    assert.equal(await response.text(), "billed response");
    assert.deepEqual(errors, ["Boss Bedrock response telemetry append failed"]);
  } finally {
    console.error = realError;
    globalThis.fetch = throttledFetch;
    rmdirSync(telemetry);
    renameSync(savedTelemetry, telemetry);
  }
  // Preserve the service exception class across the SDK's body-only error
  // parser. Status and request identity must still describe the same response.
  let credentialAttempts = 0;
  globalThis.fetch = async () => {
    credentialAttempts++;
    return new Response(JSON.stringify({ message: "credential expired" }), {
      status: 403,
      headers: {
        "x-amzn-errortype": "ExpiredTokenException",
        "x-amzn-requestid": "expired",
        "content-length": "32",
      },
    });
  };
  const expired = await fetcher("http://localhost");
  assert.equal(credentialAttempts, 1);
  assert.equal(expired.status, 403);
  assert.equal(expired.headers.get("x-amzn-requestid"), "expired");
  assert.equal(expired.headers.get("content-length"), null);
  assert.deepEqual(await expired.json(), {
    message: "credential expired",
    type: "ExpiredTokenException",
  });
  const malformed = new Response("upstream failure", {
    status: 503,
    headers: { "x-amzn-errortype": "ServiceUnavailableException" },
  });
  globalThis.fetch = async () => malformed;
  assert.equal(await fetcher("http://localhost"), malformed);
  assert.equal(await malformed.text(), "upstream failure");
  globalThis.fetch = throttledFetch;

  const controller = new AbortController();
  controller.abort();
  await assert.rejects(() => fetcher("http://localhost", { signal: controller.signal }), /abort/i);

  delete process.env.AWS_BEARER_TOKEN_BEDROCK;
  await assert.rejects(() => fetcher("http://localhost"), /AWS_BEARER_TOKEN_BEDROCK/);
  process.env.AWS_BEARER_TOKEN_BEDROCK = "   ";
  await assert.rejects(() => fetcher("http://localhost"), /AWS_BEARER_TOKEN_BEDROCK/);
  process.env.AWS_BEARER_TOKEN_BEDROCK = "fake-secret";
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
      reason: "length",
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
assert.equal(usage[0].finish_reason, "length");
assert.equal(usage[0].is_subagent, true);
assert.equal(usage[0].is_compaction, true);
assert.equal(statSync(join(home, "usage.jsonl")).mode & 0o777, 0o600);
assert.equal(statSync(join(home, "throttle-events.jsonl")).mode & 0o777, 0o600);
console.log(
  "Plugin auth injection, guard matchers/timeouts/reasons, real Boss guard, retry limit, cancellation, and concurrent usage deduplication passed",
);
