import assert from "node:assert/strict";
import {
  copyFileSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  renameSync,
  rmdirSync,
  statSync,
  writeFileSync,
} from "node:fs";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";

const pluginSrc = resolve(process.argv[2]);
const sharedSrc = resolve(process.argv[3]);
const MODEL = "deepseek/deepseek-v4.1-flash-1214";
const SECRET = "sk-or-v1-fake-openrouter-secret";
const BASE_POLICY = {
  model: MODEL,
  base_url: "http://127.0.0.1:43210/api/v1",
  approved_providers: ["Morph", "Doubleword", "Parasail", "DeepInfra", "Cohere"],
  check_response_host: true,
  provider: {
    zdr: true,
    data_collection: "deny",
    only: ["morph/fp8", "doubleword/fp8", "parasail/fp8", "deepinfra/fp8", "cohere/fp8"],
    quantizations: ["fp8"],
    allow_fallbacks: true,
  },
};
const ERGO_MODEL = "amazon/ergo-1.0";
const ERGO_HOSTS = [
  { tag: "reka", provider_name: "Reka" },
  { tag: "amazon-bedrock/global", provider_name: "Amazon Bedrock" },
  { tag: "inference-net/mxfp4", provider_name: "InferenceNet" },
  { tag: "doubleword/mxfp4", provider_name: "Doubleword" },
  { tag: "wafer/mxfp4", provider_name: "Wafer" },
  { tag: "morph/fp4", provider_name: "Morph" },
];
const ERGO_POLICY = {
  model: ERGO_MODEL,
  base_url: "http://127.0.0.1:43210/api/v1",
  approved_providers: ["Reka", "Amazon Bedrock", "InferenceNet", "Doubleword", "Wafer", "Morph"],
  check_response_host: true,
  host_preference: ERGO_HOSTS,
  provider: {
    zdr: true,
    data_collection: "deny",
    only: [
      "reka",
      "amazon-bedrock/global",
      "inference-net/mxfp4",
      "doubleword/mxfp4",
      "wafer/mxfp4",
      "morph/fp4",
    ],
    quantizations: ["fp4", "mxfp4", "unknown"],
    allow_fallbacks: true,
  },
};
const CHAT_URL = "http://127.0.0.1:43210/api/v1/chat/completions";

let importCounter = 0;
async function loadPluginFromDir(dir, { policy, writePolicy = true, apiKey = SECRET } = {}) {
  copyFileSync(pluginSrc, join(dir, "boss-openrouter-plugin.mjs"));
  copyFileSync(sharedSrc, join(dir, "boss-opencode-shared.mjs"));
  if (writePolicy) {
    const content = typeof policy === "string" ? policy : JSON.stringify(policy ?? BASE_POLICY);
    writeFileSync(join(dir, "openrouter-policy.json"), content);
  }
  if (apiKey === undefined) delete process.env.BOSS_OPENROUTER_API_KEY;
  else process.env.BOSS_OPENROUTER_API_KEY = apiKey;
  const moduleUrl = `${pathToFileURL(join(dir, "boss-openrouter-plugin.mjs")).href}?t=${++importCounter}`;
  const mod = await import(moduleUrl);
  return mod;
}

function makeClient() {
  const authSets = [];
  return {
    authSets,
    client: {
      auth: {
        set: async (entry) => authSets.push(entry),
      },
      session: {
        message: async () => ({
          data: { info: { modelID: MODEL, time: { created: 1 }, agent: "build" } },
        }),
        get: async () => ({ data: {} }),
      },
    },
  };
}

function makeHome(prefix = "or-plugin-") {
  const home = mkdtempSync(join(process.env.TEST_TMPDIR, prefix));
  const guards = join(home, "guards.json");
  writeFileSync(guards, JSON.stringify([{ argv: [process.execPath, "-e", ""] }]));
  return { home, guards };
}

function readJsonl(path) {
  return readFileSync(path, "utf8").trim().split("\n").map(JSON.parse);
}

// 1. Default export only, policy loaded once, key read once and deleted from process.env.
const { home, guards } = makeHome();
process.env.OPENCODE_BOSS_HOME = home;
process.env.OPENCODE_BOSS_GUARDS = guards;
const mod = await loadPluginFromDir(home);
assert.deepEqual(Object.keys(mod), ["default"]);

const { client, authSets } = makeClient();
const hooks = await mod.default({ client, directory: home });
assert.equal(process.env.BOSS_OPENROUTER_API_KEY, undefined);
// Re-invoking the plugin in the same process (as opencode 1.19.6 does) keeps the captured key.
const secondHooks = await mod.default({ client: makeClient().client, directory: home });
assert.ok(secondHooks);
const config = {};
await hooks.config(config);
assert.equal(config.agent.title.disable, true);
assert.deepEqual(authSets, [
  {
    path: { id: "openrouter" },
    body: { type: "api", key: "boss-plugin" },
  },
]);

// Mutating or replacing the policy file on disk after load has no effect.
writeFileSync(
  join(home, "openrouter-policy.json"),
  JSON.stringify({
    ...BASE_POLICY,
    provider: { ...BASE_POLICY.provider, zdr: false, data_collection: "allow" },
  }),
);

// 2. Shell env scrubbing and guard env scrubbing + secret redaction.
const shellOut = { env: {} };
await hooks["shell.env"]({}, shellOut);
assert.equal(shellOut.env.BOSS_OPENROUTER_API_KEY, "");
assert.equal(shellOut.env.OPENCODE_BOSS_HOME, "");
assert.equal(shellOut.env.OPENCODE_BOSS_GUARDS, "");

const guardScript = join(home, "guard.mjs");
writeFileSync(
  guardScript,
  `if (process.env.BOSS_OPENROUTER_API_KEY) process.exit(9); console.log(JSON.stringify({decision:"block",reason:"saw ${SECRET}"}));`,
);
writeFileSync(guards, JSON.stringify([{ argv: [process.execPath, guardScript] }]));
await assert.rejects(
  () => hooks["tool.execute.before"]({ tool: "bash", sessionID: "s1", callID: "c1" }, { args: {} }),
  (error) => {
    assert.match(error.message, /saw \[REDACTED\]/);
    assert.doesNotMatch(error.message, new RegExp(SECRET));
    return true;
  },
);

// 3. Invalid/missing policy fails closed on both fetch and tool.execute.before
//    without throwing out of plugin init (so opencode cannot skip the plugin).
const badPolicies = [
  { name: "missing", writePolicy: false },
  { name: "bad-json", policy: "{not-json" },
  { name: "array", policy: [] },
  { name: "extra-top-key", policy: { ...BASE_POLICY, extra: true } },
  { name: "bad-model", policy: { ...BASE_POLICY, model: "deepseek-v4.1-flash" } },
  {
    name: "zdr-false",
    policy: { ...BASE_POLICY, provider: { ...BASE_POLICY.provider, zdr: false } },
  },
  {
    name: "data-collection-allow",
    policy: { ...BASE_POLICY, provider: { ...BASE_POLICY.provider, data_collection: "allow" } },
  },
  {
    name: "empty-only",
    policy: { ...BASE_POLICY, provider: { ...BASE_POLICY.provider, only: [] } },
  },
  {
    name: "invalid-endpoint-slug",
    policy: { ...BASE_POLICY, provider: { ...BASE_POLICY.provider, only: ["morph/"] } },
  },
  {
    name: "missing-approved-providers",
    policy: { model: MODEL, base_url: BASE_POLICY.base_url, provider: BASE_POLICY.provider },
  },
  {
    name: "empty-approved-providers",
    policy: { ...BASE_POLICY, approved_providers: [] },
  },
  {
    name: "duplicate-approved-providers",
    policy: { ...BASE_POLICY, approved_providers: ["Morph", "Morph"] },
  },
  {
    name: "duplicate-only",
    policy: {
      ...BASE_POLICY,
      provider: { ...BASE_POLICY.provider, only: ["morph/fp8", "morph/fp8"] },
    },
  },
  {
    name: "empty-quant",
    policy: { ...BASE_POLICY, provider: { ...BASE_POLICY.provider, quantizations: [] } },
  },
  {
    name: "unexpected-order",
    policy: { ...BASE_POLICY, provider: { ...BASE_POLICY.provider, order: ["morph/fp8"] } },
  },
  {
    name: "missing-check-response-host",
    policy: { ...BASE_POLICY, check_response_host: undefined },
  },
  {
    name: "preference-outside-only",
    policy: { ...BASE_POLICY, host_preference: [{ tag: "bad/fp4", provider_name: "Morph" }] },
  },
  {
    name: "non-bool-fallbacks",
    policy: { ...BASE_POLICY, provider: { ...BASE_POLICY.provider, allow_fallbacks: "yes" } },
  },
  {
    name: "non-loopback-http",
    policy: { ...BASE_POLICY, base_url: "http://openrouter.ai/api/v1" },
  },
  {
    name: "query-in-base-url",
    policy: { ...BASE_POLICY, base_url: "http://127.0.0.1:43210/api/v1?x=1" },
  },
  {
    name: "creds-in-base-url",
    policy: { ...BASE_POLICY, base_url: "http://user:pass@127.0.0.1:43210/api/v1" },
  },
];
const realFetch = globalThis.fetch;
const realRandom = Math.random;
try {
  let unexpectedFetchCalls = 0;
  globalThis.fetch = async () => {
    unexpectedFetchCalls++;
    throw new Error("should not reach network");
  };
  for (const tc of badPolicies) {
    const dir = makeHome(`bad-${tc.name}-`);
    process.env.OPENCODE_BOSS_HOME = dir.home;
    process.env.OPENCODE_BOSS_GUARDS = dir.guards;
    const badMod = await loadPluginFromDir(dir.home, {
      policy: tc.policy,
      writePolicy: tc.writePolicy ?? true,
    });
    const badHooks = await badMod.default({ client: makeClient().client, directory: dir.home });
    const badFetch = (await badHooks.auth.loader()).fetch;
    await assert.rejects(
      () => badFetch(CHAT_URL, { method: "POST", body: JSON.stringify({ model: MODEL }) }),
      /OpenRouter policy/,
      tc.name,
    );
    await assert.rejects(
      () =>
        badHooks["tool.execute.before"](
          { tool: "bash", sessionID: "s", callID: "c" },
          { args: {} },
        ),
      /OpenRouter policy/,
      tc.name,
    );
  }
  assert.equal(unexpectedFetchCalls, 0);

  // Missing API key fails closed before any fetch.
  const noKeyDir = makeHome("nokey-");
  process.env.OPENCODE_BOSS_HOME = noKeyDir.home;
  process.env.OPENCODE_BOSS_GUARDS = noKeyDir.guards;
  const noKeyMod = await loadPluginFromDir(noKeyDir.home, { apiKey: "   " });
  const noKeyHooks = await noKeyMod.default({
    client: makeClient().client,
    directory: noKeyDir.home,
  });
  const noKeyFetch = (await noKeyHooks.auth.loader()).fetch;
  await assert.rejects(
    () => noKeyFetch(CHAT_URL, { method: "POST", body: JSON.stringify({ model: MODEL }) }),
    /BOSS_OPENROUTER_API_KEY/,
  );
  assert.equal(unexpectedFetchCalls, 0);

  // Default base_url enforces https://openrouter.ai/api/v1/chat/completions only.
  const prodDir = makeHome("prod-");
  process.env.OPENCODE_BOSS_HOME = prodDir.home;
  process.env.OPENCODE_BOSS_GUARDS = prodDir.guards;
  const prodPolicy = {
    model: MODEL,
    approved_providers: BASE_POLICY.approved_providers,
    check_response_host: true,
    provider: BASE_POLICY.provider,
  };
  const prodMod = await loadPluginFromDir(prodDir.home, { policy: prodPolicy });
  const prodHooks = await prodMod.default({ client: makeClient().client, directory: prodDir.home });
  const prodFetch = (await prodHooks.auth.loader()).fetch;
  await assert.rejects(
    () => prodFetch(CHAT_URL, { method: "POST", body: JSON.stringify({ model: MODEL }) }),
    /outside allowed/,
  );
  globalThis.fetch = async (url, init) => {
    assert.equal(url, "https://openrouter.ai/api/v1/chat/completions");
    assert.equal(init.redirect, "error");
    return new Response(JSON.stringify({ id: "gen-prod", provider: "Morph" }), {
      status: 200,
      headers: { "content-type": "application/json" },
    });
  };
  const prodOk = await prodFetch("https://openrouter.ai/api/v1/chat/completions", {
    method: "POST",
    body: JSON.stringify({ model: MODEL, messages: [] }),
  });
  assert.equal(prodOk.status, 200);

  // 4. Wire enforcement refusals on main plugin instance.
  process.env.OPENCODE_BOSS_HOME = home;
  process.env.OPENCODE_BOSS_GUARDS = guards;
  const fetcher = (await hooks.auth.loader()).fetch;
  unexpectedFetchCalls = 0;
  globalThis.fetch = async () => {
    unexpectedFetchCalls++;
    throw new Error("should not reach fetch");
  };
  const refusals = [
    [CHAT_URL, { method: "GET", body: JSON.stringify({ model: MODEL }) }],
    [
      "https://evil.example/api/v1/chat/completions",
      { method: "POST", body: JSON.stringify({ model: MODEL }) },
    ],
    [
      "http://127.0.0.1:43210/api/v1/embeddings",
      { method: "POST", body: JSON.stringify({ model: MODEL }) },
    ],
    [`${CHAT_URL}?foo=bar`, { method: "POST", body: JSON.stringify({ model: MODEL }) }],
    [`${CHAT_URL}#frag`, { method: "POST", body: JSON.stringify({ model: MODEL }) }],
    [
      "http://u:p@127.0.0.1:43210/api/v1/chat/completions",
      { method: "POST", body: JSON.stringify({ model: MODEL }) },
    ],
    [CHAT_URL, { method: "POST", body: "not-json" }],
    [CHAT_URL, { method: "POST", body: JSON.stringify([1, 2]) }],
    [CHAT_URL, { method: "POST" }],
    [CHAT_URL, { method: "POST", body: new FormData() }],
    [CHAT_URL, { method: "POST", body: JSON.stringify({ messages: [] }) }],
    [CHAT_URL, { method: "POST", body: JSON.stringify({ model: "deepseek/deepseek-v4.1-flash" }) }],
    [CHAT_URL, { method: "POST", body: JSON.stringify({ model: MODEL, models: [MODEL] }) }],
    [CHAT_URL, { method: "POST", body: JSON.stringify({ model: MODEL, route: "fallback" }) }],
    [CHAT_URL, { method: "POST", body: JSON.stringify({ model: MODEL, preset: "coding" }) }],
    [
      CHAT_URL,
      { method: "POST", body: JSON.stringify({ model: MODEL, plugins: [{ id: "web" }] }) },
    ],
  ];
  for (const [url, init] of refusals) {
    await assert.rejects(() => fetcher(url, init));
  }
  assert.equal(unexpectedFetchCalls, 0);

  // 5. Unconditional provider overwrite (both hostile override and omitted provider), Request input, Uint8Array body.
  const captured = [];
  globalThis.fetch = async (url, init) => {
    captured.push({ url, init, body: JSON.parse(init.body) });
    return new Response(
      JSON.stringify({
        id: "gen-1",
        provider: "Morph",
        usage: { prompt_tokens: 1, completion_tokens: 2, cost: 0.00001 },
      }),
      {
        status: 200,
        headers: { "content-type": "application/json" },
      },
    );
  };
  await fetcher(CHAT_URL, {
    method: "POST",
    headers: { authorization: "Bearer boss-plugin", "content-length": "999" },
    body: JSON.stringify({
      model: MODEL,
      messages: [{ role: "user", content: "hi" }],
      provider: {
        zdr: false,
        data_collection: "allow",
        only: ["bad/fp4"],
        quantizations: ["int4"],
        allow_fallbacks: false,
        order: ["bad/fp4"],
      },
    }),
  });
  await fetcher(
    new Request(CHAT_URL, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ model: MODEL, messages: [{ role: "user", content: "structured" }] }),
    }),
  );
  await fetcher(new URL(CHAT_URL), {
    method: "POST",
    body: new TextEncoder().encode(JSON.stringify({ model: MODEL, messages: [] })),
  });
  assert.equal(captured.length, 3);
  for (const req of captured) {
    assert.equal(req.url, CHAT_URL);
    assert.equal(req.init.method, "POST");
    assert.equal(req.init.redirect, "error");
    const hdrs = new Headers(req.init.headers);
    assert.equal(hdrs.get("authorization"), `Bearer ${SECRET}`);
    assert.equal(hdrs.get("content-length"), null);
    assert.deepEqual(req.body.provider, BASE_POLICY.provider);
  }

  // Re-invoking the plugin after key deletion still sends the captured key and original policy.
  {
    const secondFetcher = (await secondHooks.auth.loader()).fetch;
    let seenAuth = null;
    let seenProvider = null;
    globalThis.fetch = async (_url, init) => {
      seenAuth = new Headers(init.headers).get("authorization");
      seenProvider = JSON.parse(init.body).provider;
      return new Response(JSON.stringify({ id: "gen-second", provider: "Morph" }), {
        status: 200,
        headers: { "content-type": "application/json" },
      });
    };
    const r = await secondFetcher(CHAT_URL, {
      method: "POST",
      body: JSON.stringify({ model: MODEL, messages: [] }),
    });
    assert.equal(r.status, 200);
    assert.equal(seenAuth, `Bearer ${SECRET}`);
    assert.deepEqual(seenProvider, BASE_POLICY.provider);
  }

  // 6. Error markers, retry policy, X-Should-Retry, and 402 with/without Retry-After.
  Math.random = () => 0;
  const errorCases = [
    {
      name: "401",
      status: 401,
      body: {
        error: {
          code: 401,
          message: `bad key ${SECRET}`,
          metadata: { error_type: "authentication" },
        },
      },
      expectedClass: "authentication",
      expectedAttempts: 1,
      expectedHttpStatus: 400,
      expectedMsg: /^boss_openrouter_error=authentication request refused$/,
    },
    {
      name: "402-no-retry",
      status: 402,
      body: {
        error: { code: 402, message: "no credits", metadata: { error_type: "payment_required" } },
      },
      expectedClass: "credits_exhausted",
      expectedAttempts: 1,
      expectedHttpStatus: 400,
      expectedMsg: /^boss_openrouter_error=credits_exhausted request refused$/,
    },
    {
      name: "403",
      status: 403,
      body: {
        error: { code: 403, message: "guardrail", metadata: { error_type: "permission_denied" } },
      },
      expectedClass: "forbidden",
      expectedAttempts: 1,
      expectedHttpStatus: 400,
      expectedMsg: /^boss_openrouter_error=forbidden request refused$/,
    },
    {
      name: "404",
      status: 404,
      body: { error: { code: 404, message: "model missing" } },
      expectedClass: "no_compliant_provider",
      expectedAttempts: 1,
      expectedHttpStatus: 400,
      expectedMsg: /^boss_openrouter_error=no_compliant_provider request refused$/,
    },
    {
      name: "503-untyped",
      status: 503,
      body: { error: { code: 503, message: "no zdr endpoints" } },
      expectedClass: "no_compliant_provider",
      expectedAttempts: 1,
      expectedHttpStatus: 400,
      expectedMsg: /^boss_openrouter_error=no_compliant_provider request refused$/,
    },
    {
      name: "503-overloaded",
      status: 503,
      body: {
        error: {
          code: 503,
          message: "overloaded",
          metadata: { error_type: "provider_overloaded" },
        },
      },
      expectedClass: "provider_overloaded",
      expectedAttempts: 1,
      expectedMsg: /boss_openrouter_error=provider_overloaded overloaded/,
    },
    {
      name: "502-plaintext",
      status: 502,
      rawBody: "bad gateway",
      expectedClass: "provider_overloaded",
      expectedAttempts: 1,
      expectedMsg: /boss_openrouter_error=provider_overloaded bad gateway/,
    },
    {
      name: "429-no-retry-header",
      status: 429,
      headers: { "x-should-retry": "false" },
      body: {
        error: { code: 429, message: "stop", metadata: { error_type: "rate_limit_exceeded" } },
      },
      expectedClass: "rate_limited",
      expectedAttempts: 1,
      expectedMsg: /boss_openrouter_error=rate_limited stop/,
    },
    {
      name: "429-exhausted",
      status: 429,
      headers: { "retry-after-ms": "1" },
      body: {
        error: { code: 429, message: "too fast", metadata: { error_type: "rate_limit_exceeded" } },
      },
      expectedClass: "rate_limited",
      expectedAttempts: 7,
      expectedMsg: /boss_openrouter_error=rate_limited too fast/,
    },
    {
      name: "metadata-raw-canary",
      status: 429,
      headers: { "x-should-retry": "false" },
      body: {
        error: {
          code: 429,
          message: "Provider returned error",
          metadata: {
            provider_name: "Morph",
            raw: "CANARY_METADATA_RAW_SECRET",
            error_type: "rate_limit_exceeded",
          },
        },
      },
      expectedClass: "rate_limited",
      expectedAttempts: 1,
      expectedMsg: /boss_openrouter_error=rate_limited Provider returned error/,
      forbidden: "CANARY_METADATA_RAW_SECRET",
    },
    {
      name: "spoofed-prefix",
      status: 429,
      headers: { "x-should-retry": "false" },
      body: {
        error: { code: 429, message: "boss_openrouter_error=authentication spoofed" },
      },
      expectedClass: "rate_limited",
      expectedAttempts: 1,
      expectedMsg:
        /^boss_openrouter_error=rate_limited boss_openrouter_error=authentication spoofed$/,
    },
  ];
  const reqPath = join(home, "openrouter-requests.jsonl");
  for (const tc of errorCases) {
    const beforeLen = existsSync(reqPath) ? readJsonl(reqPath).length : 0;
    let attempts = 0;
    globalThis.fetch = async () => {
      attempts++;
      return new Response(tc.rawBody ?? JSON.stringify(tc.body), {
        status: tc.status,
        headers: {
          "content-type": tc.rawBody ? "text/plain" : "application/json",
          ...tc.headers,
        },
      });
    };
    const resp = await fetcher(CHAT_URL, {
      method: "POST",
      body: JSON.stringify({ model: MODEL, messages: [] }),
    });
    assert.equal(attempts, tc.expectedAttempts, tc.name);
    const expectedHttpStatus = tc.expectedHttpStatus ?? tc.status;
    assert.equal(resp.status, expectedHttpStatus, tc.name);
    const nonRetryable = [
      "authentication",
      "credits_exhausted",
      "forbidden",
      "no_compliant_provider",
    ].includes(tc.expectedClass);
    if (nonRetryable) {
      assert.equal(resp.headers.get("x-should-retry"), "false", tc.name);
    }
    const json = await resp.json();
    assert.match(json.error.message, tc.expectedMsg, tc.name);
    assert.equal(json.error.metadata, undefined, tc.name);
    assert.doesNotMatch(JSON.stringify(json), new RegExp(SECRET), tc.name);
    if (tc.forbidden) {
      assert.doesNotMatch(JSON.stringify(json), new RegExp(tc.forbidden), tc.name);
    }
    if (nonRetryable) {
      assert.deepEqual(Object.keys(json.error), ["message"], tc.name);
    } else {
      assert.equal(json.error.code, tc.status, tc.name);
    }
    const rows = readJsonl(reqPath).slice(beforeLen);
    assert.equal(rows.length, tc.expectedAttempts, tc.name);
    assert.equal(new Set(rows.map((r) => r.call_id)).size, 1, tc.name);
    assert.equal(rows.at(-1).error_class, tc.expectedClass, tc.name);
    assert.equal(rows.at(-1).status, tc.status, tc.name);
    assert.equal(rows.at(-1).backoff_ms, 0, tc.name);
    assert.equal(rows.at(-1).in_stream_error, false, tc.name);
  }

  // 402 with Retry-After is retried as in_flight_budget, not rate_limited.
  {
    const beforeLen = readJsonl(reqPath).length;
    let attempts = 0;
    globalThis.fetch = async () => {
      attempts++;
      if (attempts === 1) {
        return new Response(JSON.stringify({ error: { code: 402, message: "budget window" } }), {
          status: 402,
          headers: { "content-type": "application/json", "retry-after-ms": "1" },
        });
      }
      return new Response(JSON.stringify({ id: "gen-after-402", provider: "Morph" }), {
        status: 200,
        headers: { "content-type": "application/json" },
      });
    };
    const resp = await fetcher(CHAT_URL, {
      method: "POST",
      body: JSON.stringify({ model: MODEL, messages: [] }),
    });
    assert.equal(resp.status, 200);
    assert.equal(attempts, 2);
    const rows = readJsonl(reqPath).slice(beforeLen);
    assert.equal(rows[0].status, 402);
    assert.equal(rows[0].error_class, "in_flight_budget");
    assert.equal(rows[0].backoff_ms, 1);
    assert.equal(rows[1].status, 200);
    assert.equal(rows[1].call_id, rows[0].call_id);
  }

  // 7. SSE streaming capture across arbitrary chunk splits, split provider, missing cost, in-stream error, cancel, and stream error.
  function chunkedSseResponse(text, chunkSize) {
    const bytes = new TextEncoder().encode(text);
    let offset = 0;
    const stream = new ReadableStream({
      pull(controller) {
        if (offset >= bytes.length) {
          controller.close();
          return;
        }
        controller.enqueue(bytes.subarray(offset, offset + chunkSize));
        offset += chunkSize;
      },
    });
    return new Response(stream, {
      status: 200,
      headers: { "content-type": "text/event-stream; charset=utf-8" },
    });
  }

  // 7a. Split chunks + split provider/usage + exact cost nanos.
  {
    const sse = [
      ": OPENROUTER PROCESSING\n\n",
      `data: ${JSON.stringify({ id: "gen-sse-1", provider: "Parasail", choices: [{ delta: { content: "he" } }] })}\r\n\r\n`,
      `data: ${JSON.stringify({
        id: "gen-sse-1",
        choices: [{ delta: {}, finish_reason: "stop" }],
        usage: {
          prompt_tokens: 120,
          completion_tokens: 30,
          cost: 0.000123456,
          prompt_tokens_details: { cached_tokens: 80, cache_write_tokens: 5 },
          completion_tokens_details: { reasoning_tokens: 12 },
        },
      })}\n\n`,
      "data: [DONE]\n\n",
    ].join("");
    const beforeLen = readJsonl(reqPath).length;
    globalThis.fetch = async () => chunkedSseResponse(sse, 7);
    const resp = await fetcher(CHAT_URL, {
      method: "POST",
      body: JSON.stringify({ model: MODEL, messages: [], stream: true }),
    });
    const out = await resp.text();
    assert.equal(out, sse);
    const row = readJsonl(reqPath).slice(beforeLen)[0];
    assert.equal(row.status, 200);
    assert.equal(row.error_class, null);
    assert.equal(row.in_stream_error, false);
    assert.equal(row.serving_provider, "Parasail");
    assert.equal(row.generation_id, "gen-sse-1");
    assert.equal(row.reported_cost_nanos, 123456);
    assert.equal(row.prompt_tokens, 120);
    assert.equal(row.cached_tokens, 80);
    assert.equal(row.cache_write_tokens, 5);
    assert.equal(row.completion_tokens, 30);
    assert.equal(row.reasoning_tokens, 12);
    assert.equal(row.backoff_ms, 0);
  }

  // 7b. Missing usage.cost records reported_cost_nanos: null.
  {
    const sse = `data: ${JSON.stringify({
      id: "gen-nocost",
      provider: "Cohere",
      usage: { prompt_tokens: 10, completion_tokens: 4 },
    })}\n\ndata: [DONE]\n\n`;
    const beforeLen = readJsonl(reqPath).length;
    globalThis.fetch = async () => chunkedSseResponse(sse, 1024);
    const resp = await fetcher(CHAT_URL, {
      method: "POST",
      body: JSON.stringify({ model: MODEL, messages: [], stream: true }),
    });
    await resp.text();
    const row = readJsonl(reqPath).slice(beforeLen)[0];
    assert.equal(row.serving_provider, "Cohere");
    assert.equal(row.reported_cost_nanos, null);
    assert.equal(row.prompt_tokens, 10);
    assert.equal(row.completion_tokens, 4);
  }

  // 7c. In-stream 429 error records in_stream_error: true and error_class: "rate_limited".
  // A later chunk with only finish_reason "error" must not overwrite the class.
  {
    const sse = [
      `data: ${JSON.stringify({
        id: "gen-err-stream",
        provider: "Doubleword",
        error: { code: 429, message: "rate hit", metadata: { error_type: "rate_limit_exceeded" } },
        choices: [{ index: 0, delta: {}, finish_reason: "error" }],
      })}\n\n`,
      `data: ${JSON.stringify({
        id: "gen-err-stream",
        choices: [{ index: 0, delta: {}, finish_reason: "error" }],
      })}\n\n`,
      "data: [DONE]\n\n",
    ].join("");
    const beforeLen = readJsonl(reqPath).length;
    globalThis.fetch = async () => chunkedSseResponse(sse, 64);
    const resp = await fetcher(CHAT_URL, {
      method: "POST",
      body: JSON.stringify({ model: MODEL, messages: [], stream: true }),
    });
    await resp.text();
    const row = readJsonl(reqPath).slice(beforeLen)[0];
    assert.equal(row.status, 200);
    assert.equal(row.in_stream_error, true);
    assert.equal(row.error_class, "rate_limited");
    assert.equal(row.serving_provider, "Doubleword");
  }

  // 7d. A connection that drops after a partial SSE response is a failed request,
  // not a successful response with no cost.
  {
    const firstChunk = `data: ${JSON.stringify({ id: "gen-transport", provider: "Morph", choices: [{ delta: { content: "partial" } }] })}\n\n`;
    let sentFirst = false;
    const stream = new ReadableStream({
      pull(controller) {
        if (!sentFirst) {
          sentFirst = true;
          controller.enqueue(new TextEncoder().encode(firstChunk));
          return;
        }
        controller.error(new Error("socket reset"));
      },
    });
    const beforeLen = readJsonl(reqPath).length;
    globalThis.fetch = async () =>
      new Response(stream, {
        status: 200,
        headers: { "content-type": "text/event-stream" },
      });
    const resp = await fetcher(CHAT_URL, {
      method: "POST",
      body: JSON.stringify({ model: MODEL, messages: [], stream: true }),
    });
    await assert.rejects(() => resp.text(), /socket reset/);
    const row = readJsonl(reqPath).slice(beforeLen)[0];
    assert.equal(row.status, 200);
    assert.equal(row.error_class, "transport_error");
    assert.equal(row.in_stream_error, false);
    assert.equal(row.serving_provider, "Morph");
    assert.equal(row.reported_cost_nanos, null);
  }

  // 7e. Cancelled stream writes partial capture row promptly.
  {
    const firstChunk = `data: ${JSON.stringify({ id: "gen-cancel", provider: "Morph", choices: [{ delta: { content: "hi" } }] })}\n\n`;
    let sentFirst = false;
    let upstreamCancelled = false;
    const stream = new ReadableStream({
      pull(controller) {
        if (!sentFirst) {
          sentFirst = true;
          controller.enqueue(new TextEncoder().encode(firstChunk));
        }
      },
      cancel() {
        upstreamCancelled = true;
      },
    });
    const beforeLen = readJsonl(reqPath).length;
    globalThis.fetch = async () =>
      new Response(stream, {
        status: 200,
        headers: { "content-type": "text/event-stream" },
      });
    const resp = await fetcher(CHAT_URL, {
      method: "POST",
      body: JSON.stringify({ model: MODEL, messages: [], stream: true }),
    });
    const reader = resp.body.getReader();
    await reader.read();
    await reader.cancel("user-cancel");
    assert.equal(upstreamCancelled, true);
    const row = readJsonl(reqPath).slice(beforeLen)[0];
    assert.equal(row.serving_provider, "Morph");
    assert.equal(row.generation_id, "gen-cancel");
  }

  // 7f. Failed sidecar write preserves billed response.
  {
    const saved = join(home, "saved-openrouter-requests.jsonl");
    renameSync(reqPath, saved);
    mkdirSync(reqPath);
    const realError = console.error;
    const errs = [];
    console.error = (line) => errs.push(line);
    globalThis.fetch = async () =>
      new Response(JSON.stringify({ id: "gen-keep", provider: "Morph" }), {
        status: 200,
        headers: { "content-type": "application/json" },
      });
    try {
      const resp = await fetcher(CHAT_URL, {
        method: "POST",
        body: JSON.stringify({ model: MODEL, messages: [] }),
      });
      assert.equal(resp.status, 200);
      assert.deepEqual(await resp.json(), { id: "gen-keep", provider: "Morph" });
      assert.deepEqual(errs, ["Boss OpenRouter request telemetry append failed"]);
    } finally {
      console.error = realError;
      rmdirSync(reqPath);
      renameSync(saved, reqPath);
    }
  }

  // 7g. AbortSignal cancels retry sleep.
  const controller = new AbortController();
  controller.abort();
  globalThis.fetch = async () =>
    new Response("", { status: 429, headers: { "retry-after-ms": "10000" } });
  await assert.rejects(
    () =>
      fetcher(CHAT_URL, {
        method: "POST",
        body: JSON.stringify({ model: MODEL, messages: [] }),
        signal: controller.signal,
      }),
    /abort/i,
  );

  // 7h. Ergo policy: slash-free/multi-slash tags, "unknown" quantization,
  //     approved_providers omitted from wire body, throttle failover across hosts,
  //     and rejection of unapproved serving providers in JSON and SSE responses.
  const ergoDir = makeHome("ergo-");
  process.env.OPENCODE_BOSS_HOME = ergoDir.home;
  process.env.OPENCODE_BOSS_GUARDS = ergoDir.guards;
  const ergoMod = await loadPluginFromDir(ergoDir.home, {
    policy: {
      ...ERGO_POLICY,
      provider: {
        ...ERGO_POLICY.provider,
        only: [...ERGO_POLICY.provider.only, "inference-net/mxfp4/us"],
      },
    },
  });
  const ergoHooks = await ergoMod.default({ client: makeClient().client, directory: ergoDir.home });
  const ergoFetch = (await ergoHooks.auth.loader()).fetch;
  const ergoReqPath = join(ergoDir.home, "openrouter-requests.jsonl");
  const expectedErgoWireProvider = {
    ...ERGO_POLICY.provider,
    only: [...ERGO_POLICY.provider.only, "inference-net/mxfp4/us"],
  };

  // 7h-i. A run starts on the first preferred host, moves on a failure, stays on
  //       the host that answered, and tries every approved host before giving up.
  //       The fake OpenRouter serves from whichever host the order puts first.
  {
    const nameByTag = new Map(ERGO_HOSTS.map((host) => [host.tag, host.provider_name]));
    const ranked = ERGO_HOSTS.map((host) => host.tag);
    const down = new Set();
    let orders = [];
    globalThis.fetch = async (_url, init) => {
      const parsed = JSON.parse(init.body);
      assert.equal(Object.hasOwn(parsed, "approved_providers"), false);
      assert.equal(Object.hasOwn(parsed, "host_preference"), false);
      const { order, ...restrictions } = parsed.provider;
      assert.deepEqual(restrictions, expectedErgoWireProvider);
      assert.deepEqual([...order].sort(), [...ranked].sort());
      orders.push(order);
      if (down.has(order[0])) {
        return new Response(
          JSON.stringify({
            error: {
              code: 429,
              message: "host throttled",
              metadata: {
                provider_name: nameByTag.get(order[0]),
                error_type: "rate_limit_exceeded",
              },
            },
          }),
          {
            status: 429,
            headers: { "content-type": "application/json", "retry-after-ms": "1" },
          },
        );
      }
      return new Response(
        JSON.stringify({ id: `gen-${order[0]}`, provider: nameByTag.get(order[0]) }),
        { status: 200, headers: { "content-type": "application/json" } },
      );
    };
    const send = async () => {
      orders = [];
      return ergoFetch(CHAT_URL, {
        method: "POST",
        body: JSON.stringify({ model: ERGO_MODEL, messages: [] }),
      });
    };
    const firstHosts = () => orders.map((order) => order[0]);

    assert.equal((await send()).status, 200);
    assert.deepEqual(orders, [ranked]);

    down.add("reka");
    assert.equal((await send()).status, 200);
    assert.deepEqual(firstHosts(), ["reka", "amazon-bedrock/global"]);

    // Reka has recovered, but the run stays on the host that is answering.
    down.clear();
    assert.equal((await send()).status, 200);
    assert.deepEqual(firstHosts(), ["amazon-bedrock/global"]);

    down.add("amazon-bedrock/global");
    assert.equal((await send()).status, 200);
    assert.deepEqual(firstHosts(), ["amazon-bedrock/global", "inference-net/mxfp4"]);
    down.clear();
    assert.equal((await send()).status, 200);
    assert.deepEqual(firstHosts(), ["inference-net/mxfp4"]);

    // An in-stream error from the serving host moves the next request too.
    const recording = globalThis.fetch;
    globalThis.fetch = async () =>
      chunkedSseResponse(
        `data: ${JSON.stringify({ id: "gen-midstream", provider: "InferenceNet", error: { code: 502, message: "upstream broke" } })}\n\n`,
        1024,
      );
    await (await send()).text();
    globalThis.fetch = recording;
    assert.equal((await send()).status, 200);
    assert.notEqual(firstHosts()[0], "inference-net/mxfp4");

    for (const tag of ranked) down.add(tag);
    const beforeLen = readJsonl(ergoReqPath).length;
    const resp = await send();
    assert.equal(resp.status, 429);
    assert.match((await resp.json()).error.message, /^boss_openrouter_error=rate_limited /);
    assert.equal(orders.length, 7);
    assert.equal(new Set(firstHosts().slice(0, ranked.length)).size, ranked.length);
    const rows = readJsonl(ergoReqPath).slice(beforeLen);
    assert.equal(rows.length, 7);
    assert.equal(new Set(rows.map((r) => r.call_id)).size, 1);
    assert.ok(rows.every((r) => r.status === 429 && r.error_class === "rate_limited"));
  }

  // 7h-ii. Slash-free host "Reka" and unstated-precision "Amazon Bedrock" are accepted.
  for (const host of ["Reka", "Amazon Bedrock"]) {
    globalThis.fetch = async () =>
      new Response(JSON.stringify({ id: `gen-${host}`, provider: host }), {
        status: 200,
        headers: { "content-type": "application/json" },
      });
    const resp = await ergoFetch(CHAT_URL, {
      method: "POST",
      body: JSON.stringify({ model: ERGO_MODEL, messages: [] }),
    });
    assert.equal(resp.status, 200, host);
  }

  // 7h-iii. Unapproved host (e.g. non-ZDR AkashML) is rejected in both JSON and SSE responses.
  {
    const beforeLen = readJsonl(ergoReqPath).length;
    globalThis.fetch = async () =>
      new Response(
        JSON.stringify({
          id: "gen-bad-json",
          provider: "AkashML",
          choices: [{ message: { content: "LEAK_UNAPPROVED_JSON" } }],
          usage: { prompt_tokens: 40, completion_tokens: 9, cost: 0.0007 },
        }),
        { status: 200, headers: { "content-type": "application/json" } },
      );
    const resp = await ergoFetch(CHAT_URL, {
      method: "POST",
      body: JSON.stringify({ model: ERGO_MODEL, messages: [] }),
    });
    assert.equal(resp.status, 400);
    assert.equal(resp.headers.get("x-should-retry"), "false");
    const body = await resp.json();
    assert.equal(body.error.message, "boss_openrouter_error=unapproved_provider request refused");
    assert.doesNotMatch(JSON.stringify(body), /LEAK_UNAPPROVED_JSON/);
    const row = readJsonl(ergoReqPath).slice(beforeLen)[0];
    assert.equal(row.serving_provider, "AkashML");
    assert.equal(row.error_class, "unapproved_provider");
    assert.equal(row.in_stream_error, true);
    assert.equal(row.generation_id, "gen-bad-json");
    assert.equal(row.reported_cost_nanos, 700000);
    assert.equal(row.prompt_tokens, 40);
    assert.equal(row.completion_tokens, 9);
  }
  {
    const beforeLen = readJsonl(ergoReqPath).length;
    const sse = `data: ${JSON.stringify({
      id: "gen-bad-sse",
      provider: "Chutes",
      choices: [{ delta: { content: "LEAK_UNAPPROVED_SSE" } }],
    })}\n\ndata: [DONE]\n\n`;
    globalThis.fetch = async () => chunkedSseResponse(sse, 1024);
    const resp = await ergoFetch(CHAT_URL, {
      method: "POST",
      body: JSON.stringify({ model: ERGO_MODEL, messages: [], stream: true }),
    });
    await assert.rejects(
      () => resp.text(),
      /boss_openrouter_error=unapproved_provider request refused/,
    );
    const row = readJsonl(ergoReqPath).slice(beforeLen)[0];
    assert.equal(row.serving_provider, "Chutes");
    assert.equal(row.error_class, "unapproved_provider");
    assert.equal(row.in_stream_error, true);
  }

  // 7h-v. Omitted quantizations stays omitted on the wire.
  {
    const noQuantDir = makeHome("noquant-");
    process.env.OPENCODE_BOSS_HOME = noQuantDir.home;
    process.env.OPENCODE_BOSS_GUARDS = noQuantDir.guards;
    const { quantizations: _ignored, ...providerWithoutQuant } = ERGO_POLICY.provider;
    const noQuantMod = await loadPluginFromDir(noQuantDir.home, {
      policy: { ...ERGO_POLICY, provider: providerWithoutQuant },
    });
    const noQuantHooks = await noQuantMod.default({
      client: makeClient().client,
      directory: noQuantDir.home,
    });
    const noQuantFetch = (await noQuantHooks.auth.loader()).fetch;
    let seenProvider = null;
    globalThis.fetch = async (_url, init) => {
      seenProvider = JSON.parse(init.body).provider;
      return new Response(JSON.stringify({ id: "gen-noquant", provider: "Reka" }), {
        status: 200,
        headers: { "content-type": "application/json" },
      });
    };
    const resp = await noQuantFetch(CHAT_URL, {
      method: "POST",
      body: JSON.stringify({ model: ERGO_MODEL, messages: [] }),
    });
    assert.equal(resp.status, 200);
    assert.equal(Object.hasOwn(seenProvider, "quantizations"), false);
  }

  // 7i. A successful response that names no usable host is refused, and none of
  //     its content reaches the consumer.
  process.env.OPENCODE_BOSS_HOME = home;
  process.env.OPENCODE_BOSS_GUARDS = guards;
  const badProviders = [
    ["absent", {}],
    ["null", { provider: null }],
    ["number", { provider: 7 }],
    ["blank", { provider: "  " }],
  ];
  const completion = (extra) => ({
    id: "gen-unverified",
    ...extra,
    choices: [{ delta: { content: "LEAK_UNVERIFIED" } }],
  });
  const unverifiedBodies = [
    ...badProviders.map(([name, extra]) => [
      name,
      JSON.stringify(completion(extra)),
      "application/json",
    ]),
    ["unparsable", "{LEAK_UNVERIFIED", "application/json"],
    ["unsupported-type", "LEAK_UNVERIFIED", "text/plain"],
  ];
  for (const [name, body, contentType] of unverifiedBodies) {
    const beforeLen = readJsonl(reqPath).length;
    globalThis.fetch = async () =>
      new Response(body, { status: 200, headers: { "content-type": contentType } });
    const resp = await fetcher(CHAT_URL, {
      method: "POST",
      body: JSON.stringify({ model: MODEL, messages: [] }),
    });
    assert.equal(resp.status, 400, name);
    assert.equal(
      (await resp.json()).error.message,
      "boss_openrouter_error=unverified_provider request refused",
      name,
    );
    assert.equal(readJsonl(reqPath).slice(beforeLen)[0].error_class, "unverified_provider", name);
  }
  const collect = async (resp) => {
    const reader = resp.body.getReader();
    const decoder = new TextDecoder();
    let text = "";
    try {
      for (;;) {
        const { done, value } = await reader.read();
        if (done) return { text, error: null };
        text += decoder.decode(value, { stream: true });
      }
    } catch (error) {
      return { text, error };
    }
  };
  const sendStream = async (events) => {
    const sse = events.map((event) => `data: ${JSON.stringify(event)}\n\n`).join("");
    globalThis.fetch = async () => chunkedSseResponse(`${sse}data: [DONE]\n\n`, 5);
    const beforeLen = readJsonl(reqPath).length;
    const resp = await fetcher(CHAT_URL, {
      method: "POST",
      body: JSON.stringify({ model: MODEL, messages: [], stream: true }),
    });
    const result = await collect(resp);
    return { ...result, row: readJsonl(reqPath).slice(beforeLen)[0] };
  };
  for (const [name, extra] of badProviders) {
    const out = await sendStream([completion(extra), completion(extra)]);
    assert.equal(out.text, "", name);
    assert.match(out.error.message, /boss_openrouter_error=unverified_provider/, name);
    assert.equal(out.row.error_class, "unverified_provider", name);
  }
  // An upstream error that names no host keeps its own class; only the error
  // object is forwarded, not the content that preceded it.
  {
    const out = await sendStream([completion({}), { error: { code: 429, message: "slow down" } }]);
    assert.equal(out.error, null);
    assert.match(out.text, /slow down/);
    assert.doesNotMatch(out.text, /LEAK_UNVERIFIED/);
    assert.equal(out.row.error_class, "rate_limited");
  }

  // 7j. With the response check off, any or no host is accepted unchanged and the
  //     serving host is still recorded; request restrictions are unaffected.
  {
    const offDir = makeHome("check-off-");
    process.env.OPENCODE_BOSS_HOME = offDir.home;
    process.env.OPENCODE_BOSS_GUARDS = offDir.guards;
    const offMod = await loadPluginFromDir(offDir.home, {
      policy: { ...BASE_POLICY, check_response_host: false },
    });
    const offHooks = await offMod.default({ client: makeClient().client, directory: offDir.home });
    const offFetch = (await offHooks.auth.loader()).fetch;
    const offReqPath = join(offDir.home, "openrouter-requests.jsonl");
    const request = { method: "POST", body: JSON.stringify({ model: MODEL, messages: [] }) };
    for (const extra of [{ provider: "Renamed Host" }, {}]) {
      const body = JSON.stringify(completion(extra));
      for (const [payload, contentType] of [
        [body, "application/json"],
        [`data: ${body}\n\ndata: [DONE]\n\n`, "text/event-stream"],
      ]) {
        let seenProvider = null;
        globalThis.fetch = async (_url, init) => {
          seenProvider = JSON.parse(init.body).provider;
          return new Response(payload, { status: 200, headers: { "content-type": contentType } });
        };
        const resp = await offFetch(CHAT_URL, request);
        assert.equal(resp.status, 200);
        assert.equal(await resp.text(), payload);
        assert.deepEqual(seenProvider, BASE_POLICY.provider);
        const row = readJsonl(offReqPath).at(-1);
        assert.equal(row.error_class, null);
        assert.equal(row.serving_provider, extra.provider ?? null);
      }
    }
  }

  process.env.OPENCODE_BOSS_HOME = home;
  process.env.OPENCODE_BOSS_GUARDS = guards;
} finally {
  globalThis.fetch = realFetch;
  Math.random = realRandom;
}

// 8. Usage capture, file mode 0600, no throttle-events.jsonl, no secret/body leakage.
const event = {
  type: "message.part.updated",
  properties: {
    time: 2,
    part: {
      type: "step-finish",
      reason: "stop",
      id: "part-1",
      messageID: "msg-1",
      sessionID: "root",
      tokens: { input: 11, output: 7, reasoning: 3, cache: { read: 13, write: 0 } },
    },
  },
};
await Promise.all([hooks.event({ event }), hooks.event({ event })]);
const usage = readJsonl(join(home, "usage.jsonl"));
assert.equal(usage.length, 1);
assert.equal(usage[0].reasoning_tokens, 3);
assert.equal(statSync(join(home, "usage.jsonl")).mode & 0o777, 0o600);
assert.equal(statSync(join(home, "openrouter-requests.jsonl")).mode & 0o777, 0o600);
assert.equal(existsSync(join(home, "throttle-events.jsonl")), false);
const reqText = readFileSync(join(home, "openrouter-requests.jsonl"), "utf8");
assert.doesNotMatch(reqText, new RegExp(SECRET));
assert.doesNotMatch(reqText, /authorization/i);
assert.doesNotMatch(reqText, /bad key/);
assert.doesNotMatch(reqText, /messages/);

console.log(
  "OpenRouter plugin policy enforcement, key deletion/redaction, error markers, SSE capture, retry rules, and sidecar isolation passed",
);
