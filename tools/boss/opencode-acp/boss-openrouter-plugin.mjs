// Local, dependency-free OpenRouter plugin for the pinned opencode ACP runtime.
// opencode treats every named export of a listed plugin file as a plugin
// function, so this module exports only its default.
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import {
  appendJsonl,
  createOpencodeFetchWrapper,
  createOpencodePlugin,
  sanitizeReason,
} from "./boss-opencode-shared.mjs";

const OPENROUTER_SECRET_ENV = "BOSS_OPENROUTER_API_KEY";
const OPENROUTER_PROVIDER_ID = "openrouter";
const POLICY_FILENAME = "openrouter-policy.json";
const REQUESTS_FILENAME = "openrouter-requests.jsonl";
const DEFAULT_BASE_URL = "https://openrouter.ai/api/v1";
const MODEL_ID_RE = /^[a-z0-9._-]+\/[a-z0-9._-]+$/i;
// OpenRouter endpoint tags may be bare (e.g. "reka"), include a quantization
// suffix (e.g. "doubleword/mxfp4"), or include a region (e.g. "inference-net/mxfp4/us").
const ENDPOINT_SLUG_RE = /^[a-z0-9._-]+(?:\/[a-z0-9._-]+)*$/i;
const QUANT_RE = /^[a-z0-9._-]+$/i;
const MAX_FIELD_LEN = 256;
const MAX_ERROR_MESSAGE_LEN = 1000;
const ALLOWED_POLICY_KEYS = new Set(["model", "provider", "base_url", "approved_providers"]);
const ALLOWED_PROVIDER_KEYS = new Set([
  "zdr",
  "data_collection",
  "only",
  "quantizations",
  "allow_fallbacks",
]);

function isPlainObject(value) {
  return Boolean(value) && typeof value === "object" && !Array.isArray(value);
}

function isLoopbackHost(hostname) {
  return hostname === "127.0.0.1" || hostname === "[::1]" || hostname === "localhost";
}

function parseAllowedBaseUrl(raw) {
  const value = raw === undefined ? DEFAULT_BASE_URL : raw;
  if (typeof value !== "string" || !value.trim() || value.trim() !== value) {
    throw new Error("OpenRouter policy base_url must be a non-empty URL string");
  }
  let parsed;
  try {
    parsed = new URL(value);
  } catch {
    throw new Error("OpenRouter policy base_url is not a valid URL");
  }
  if (parsed.username || parsed.password || parsed.search || parsed.hash) {
    throw new Error("OpenRouter policy base_url must not contain credentials, query, or hash");
  }
  const normalizedPath = parsed.pathname.replace(/\/+$/, "");
  const isProd =
    parsed.protocol === "https:" &&
    parsed.origin === "https://openrouter.ai" &&
    normalizedPath === "/api/v1";
  const isLoopback = parsed.protocol === "http:" && isLoopbackHost(parsed.hostname);
  if (!isProd && !isLoopback) {
    throw new Error(
      "OpenRouter policy base_url must be https://openrouter.ai/api/v1 or a loopback http URL",
    );
  }
  return Object.freeze({
    origin: parsed.origin,
    chatCompletionsPath: `${normalizedPath}/chat/completions`,
  });
}

function validateUniqueStringList(value, field, pattern, prefix = "provider.") {
  if (!Array.isArray(value) || value.length === 0) {
    throw new Error(`OpenRouter policy ${prefix}${field} must be a non-empty array`);
  }
  const seen = new Set();
  const out = [];
  for (const item of value) {
    if (
      typeof item !== "string" ||
      !item ||
      item.trim() !== item ||
      (pattern && !pattern.test(item))
    ) {
      throw new Error(`OpenRouter policy ${prefix}${field} contains an invalid entry`);
    }
    if (seen.has(item)) {
      throw new Error(`OpenRouter policy ${prefix}${field} contains a duplicate entry`);
    }
    seen.add(item);
    out.push(item);
  }
  return Object.freeze(out);
}

function loadPolicy() {
  const policyPath = fileURLToPath(new URL(`./${POLICY_FILENAME}`, import.meta.url));
  let raw;
  try {
    raw = readFileSync(policyPath, "utf8");
  } catch (error) {
    throw new Error(`OpenRouter policy file missing or unreadable: ${error.code || error.message}`);
  }
  let parsed;
  try {
    parsed = JSON.parse(raw);
  } catch {
    throw new Error("OpenRouter policy file is not valid JSON");
  }
  if (!isPlainObject(parsed)) {
    throw new Error("OpenRouter policy must be a JSON object");
  }
  for (const key of Object.keys(parsed)) {
    if (!ALLOWED_POLICY_KEYS.has(key)) {
      throw new Error(`OpenRouter policy contains unexpected field: ${key}`);
    }
  }
  if (
    typeof parsed.model !== "string" ||
    !parsed.model ||
    parsed.model.trim() !== parsed.model ||
    !MODEL_ID_RE.test(parsed.model)
  ) {
    throw new Error("OpenRouter policy model must be a pinned provider/model id");
  }
  const target = parseAllowedBaseUrl(parsed.base_url);
  if (!isPlainObject(parsed.provider)) {
    throw new Error("OpenRouter policy provider must be an object");
  }
  for (const key of Object.keys(parsed.provider)) {
    if (!ALLOWED_PROVIDER_KEYS.has(key)) {
      throw new Error(`OpenRouter policy provider contains unexpected field: ${key}`);
    }
  }
  if (parsed.provider.zdr !== true) {
    throw new Error("OpenRouter policy provider.zdr must be true");
  }
  if (parsed.provider.data_collection !== "deny") {
    throw new Error('OpenRouter policy provider.data_collection must be "deny"');
  }
  if (typeof parsed.provider.allow_fallbacks !== "boolean") {
    throw new Error("OpenRouter policy provider.allow_fallbacks must be a boolean");
  }
  const approvedProviders = new Set(
    validateUniqueStringList(parsed.approved_providers, "approved_providers", null, ""),
  );
  const only = validateUniqueStringList(parsed.provider.only, "only", ENDPOINT_SLUG_RE);
  const quantizations =
    parsed.provider.quantizations === undefined
      ? undefined
      : validateUniqueStringList(parsed.provider.quantizations, "quantizations", QUANT_RE);
  const providerPolicy = {
    zdr: true,
    data_collection: "deny",
    only,
    allow_fallbacks: parsed.provider.allow_fallbacks,
  };
  if (quantizations !== undefined) {
    providerPolicy.quantizations = quantizations;
  }
  return Object.freeze({
    model: parsed.model,
    target,
    approvedProviders,
    provider: Object.freeze(providerPolicy),
  });
}

function cloneProviderPolicy(provider) {
  const out = {
    zdr: provider.zdr,
    data_collection: provider.data_collection,
    only: [...provider.only],
    allow_fallbacks: provider.allow_fallbacks,
  };
  if (provider.quantizations !== undefined) {
    out.quantizations = [...provider.quantizations];
  }
  return out;
}

function hasRetryAfter(response) {
  const millis = response.headers.get("retry-after-ms");
  const after = response.headers.get("retry-after");
  return Boolean((millis && millis.trim()) || (after && after.trim()));
}

function classifyError(status, errorType, retryAfterPresent) {
  const normalizedType = typeof errorType === "string" ? errorType.trim().toLowerCase() : "";
  if (status === 401 || normalizedType === "authentication") return "authentication";
  if (status === 402 || normalizedType === "payment_required") {
    return retryAfterPresent ? "in_flight_budget" : "credits_exhausted";
  }
  if (status === 429 || normalizedType === "rate_limit_exceeded") return "rate_limited";
  if (status === 403 || normalizedType === "permission_denied") return "forbidden";
  if (status === 404) return "no_compliant_provider";
  if (status === 503) {
    return normalizedType === "provider_overloaded"
      ? "provider_overloaded"
      : "no_compliant_provider";
  }
  if (status === 502) return "provider_overloaded";
  if (normalizedType === "provider_overloaded") return "provider_overloaded";
  if (typeof status === "number" && status >= 500) return "provider_error";
  return status === null ? "in_stream_error" : "api_error";
}

function nonNegInt(value) {
  return typeof value === "number" && Number.isFinite(value) && value >= 0
    ? Math.trunc(value)
    : null;
}

function costToNanos(value) {
  if (typeof value !== "number" || !Number.isFinite(value) || value < 0) return null;
  const nanos = Math.round(value * 1_000_000_000);
  return Number.isSafeInteger(nanos) ? nanos : null;
}

function safeField(value, secrets) {
  if (typeof value !== "string") return null;
  const clean = sanitizeReason(value, secrets);
  if (!clean) return null;
  return clean.length > MAX_FIELD_LEN ? clean.slice(0, MAX_FIELD_LEN) : clean;
}

function newCaptureState(status, backoffMs) {
  return {
    status,
    errorClass: null,
    inStreamError: false,
    servingProvider: null,
    generationId: null,
    reportedCostNanos: null,
    promptTokens: null,
    cachedTokens: null,
    cacheWriteTokens: null,
    completionTokens: null,
    reasoningTokens: null,
    backoffMs,
  };
}

function applyChunkToCapture(state, chunk, secrets, approvedProviders) {
  if (!isPlainObject(chunk)) return true;
  const provider = safeField(chunk.provider, secrets);
  if (provider !== null) {
    state.servingProvider = provider;
    if (approvedProviders && !approvedProviders.has(provider)) {
      state.inStreamError = true;
      state.errorClass = "unapproved_provider";
      return false;
    }
  }
  const genId = safeField(chunk.id, secrets);
  if (genId !== null) state.generationId = genId;
  if (isPlainObject(chunk.usage)) {
    const u = chunk.usage;
    const cost = costToNanos(u.cost);
    if (cost !== null) state.reportedCostNanos = cost;
    const prompt = nonNegInt(u.prompt_tokens);
    if (prompt !== null) state.promptTokens = prompt;
    const completion = nonNegInt(u.completion_tokens);
    if (completion !== null) state.completionTokens = completion;
    if (isPlainObject(u.prompt_tokens_details)) {
      const cached = nonNegInt(u.prompt_tokens_details.cached_tokens);
      if (cached !== null) state.cachedTokens = cached;
      const cacheWrite = nonNegInt(u.prompt_tokens_details.cache_write_tokens);
      if (cacheWrite !== null) state.cacheWriteTokens = cacheWrite;
    }
    if (isPlainObject(u.completion_tokens_details)) {
      const reasoning = nonNegInt(u.completion_tokens_details.reasoning_tokens);
      if (reasoning !== null) state.reasoningTokens = reasoning;
    }
  }
  const choiceFinish =
    Array.isArray(chunk.choices) && isPlainObject(chunk.choices[0])
      ? chunk.choices[0].finish_reason
      : undefined;
  if (isPlainObject(chunk.error) || choiceFinish === "error") {
    state.inStreamError = true;
    if (isPlainObject(chunk.error)) {
      const { errorType } = extractErrorTypeAndMessage(chunk, "");
      const code =
        typeof chunk.error.code === "number" && Number.isFinite(chunk.error.code)
          ? chunk.error.code
          : null;
      state.errorClass = classifyError(code, errorType, false);
    } else if (state.errorClass === null) {
      state.errorClass = classifyError(null, undefined, false);
    }
  }
  return true;
}

function appendRequestRecord(home, callId, attempt, state) {
  try {
    appendJsonl(home, REQUESTS_FILENAME, {
      ts_ms: Date.now(),
      call_id: callId,
      attempt,
      status: state.status,
      error_class: state.errorClass,
      in_stream_error: state.inStreamError,
      serving_provider: state.servingProvider,
      generation_id: state.generationId,
      reported_cost_nanos: state.reportedCostNanos,
      prompt_tokens: state.promptTokens,
      cached_tokens: state.cachedTokens,
      cache_write_tokens: state.cacheWriteTokens,
      completion_tokens: state.completionTokens,
      reasoning_tokens: state.reasoningTokens,
      backoff_ms: state.backoffMs,
    });
  } catch {
    console.error("Boss OpenRouter request telemetry append failed");
  }
}

function extractErrorTypeAndMessage(parsed, rawText) {
  if (isPlainObject(parsed)) {
    const errObj = isPlainObject(parsed.error) ? parsed.error : parsed;
    const errorType = isPlainObject(errObj.metadata)
      ? (errObj.metadata.error_type ?? errObj.type)
      : errObj.type;
    const message = typeof errObj.message === "string" ? errObj.message : "";
    return { errorType, message };
  }
  return { errorType: undefined, message: typeof rawText === "string" ? rawText : "" };
}

const NON_RETRYABLE_ERROR_CLASSES = new Set([
  "authentication",
  "credits_exhausted",
  "forbidden",
  "no_compliant_provider",
  "unapproved_provider",
]);
const NON_RETRYABLE_SYNTHETIC_STATUS = 400;
const NON_RETRYABLE_SAFE_TEXT = "request refused";

function withErrorMarker(response, errorClass, parsed, rawText, secrets) {
  const prefix = `boss_openrouter_error=${errorClass}`;
  const headers = new Headers(response.headers);
  headers.delete("content-length");
  headers.delete("content-encoding");
  headers.set("content-type", "application/json");
  if (NON_RETRYABLE_ERROR_CLASSES.has(errorClass)) {
    headers.set("x-should-retry", "false");
    // opencode 1.19.6 retries status >= 500 and unanchored 429/5xx / "provider
    // returned error" matches in the body. A synthetic 400 with constant text
    // keeps the marker without those retry triggers. Sidecar status is the
    // upstream value recorded before this rewrite.
    return new Response(
      JSON.stringify({ error: { message: `${prefix} ${NON_RETRYABLE_SAFE_TEXT}` } }),
      {
        status: NON_RETRYABLE_SYNTHETIC_STATUS,
        statusText: "Bad Request",
        headers,
      },
    );
  }
  const { message: rawMessage } = extractErrorTypeAndMessage(parsed, rawText);
  const redacted = sanitizeReason(rawMessage, secrets).slice(0, MAX_ERROR_MESSAGE_LEN);
  const markedMessage = redacted ? `${prefix} ${redacted}` : prefix;
  return new Response(
    JSON.stringify({ error: { code: response.status, message: markedMessage } }),
    {
      status: response.status,
      statusText: response.statusText,
      headers,
    },
  );
}

function wrapSseResponse(response, home, callId, attempt, state, secrets, approvedProviders) {
  if (!response.body) {
    appendRequestRecord(home, callId, attempt, state);
    return response;
  }
  const reader = response.body.getReader();
  const decoder = new TextDecoder();
  let lineBuffer = "";
  let dataLines = [];
  let flushed = false;
  let rejectedUnapproved = false;
  const writeOnce = () => {
    if (flushed) return;
    flushed = true;
    appendRequestRecord(home, callId, attempt, state);
  };
  const processEvent = () => {
    if (!dataLines.length) return;
    const payload = dataLines.join("\n").trim();
    dataLines = [];
    if (!payload || payload === "[DONE]") return;
    try {
      const allowed = applyChunkToCapture(state, JSON.parse(payload), secrets, approvedProviders);
      if (!allowed) rejectedUnapproved = true;
    } catch {
      // Ignore malformed SSE JSON payload for telemetry; upstream bytes stay untouched.
    }
  };
  const processLine = (rawLine) => {
    const line = rawLine.endsWith("\r") ? rawLine.slice(0, -1) : rawLine;
    if (line === "") {
      processEvent();
      return;
    }
    if (line.startsWith(":")) return;
    if (line.startsWith("data:")) {
      const value = line.slice(5);
      dataLines.push(value.startsWith(" ") ? value.slice(1) : value);
    }
  };
  const ingestText = (text) => {
    if (!text) return;
    lineBuffer += text;
    let newlineIndex;
    while ((newlineIndex = lineBuffer.indexOf("\n")) !== -1) {
      const line = lineBuffer.slice(0, newlineIndex);
      lineBuffer = lineBuffer.slice(newlineIndex + 1);
      processLine(line);
    }
  };
  const finalizeParser = () => {
    ingestText(decoder.decode());
    if (lineBuffer) {
      processLine(lineBuffer);
      lineBuffer = "";
    }
    processEvent();
  };
  const stream = new ReadableStream({
    async pull(controller) {
      try {
        const { done, value } = await reader.read();
        if (done) {
          finalizeParser();
          writeOnce();
          if (rejectedUnapproved) {
            controller.error(
              new Error(`boss_openrouter_error=unapproved_provider ${NON_RETRYABLE_SAFE_TEXT}`),
            );
            return;
          }
          controller.close();
          return;
        }
        ingestText(decoder.decode(value, { stream: true }));
        if (rejectedUnapproved) {
          writeOnce();
          try {
            await reader.cancel("unapproved_provider");
          } catch {
            // Reader may already be closed or aborted.
          }
          controller.error(
            new Error(`boss_openrouter_error=unapproved_provider ${NON_RETRYABLE_SAFE_TEXT}`),
          );
          return;
        }
        controller.enqueue(value);
      } catch (error) {
        finalizeParser();
        if (!rejectedUnapproved) {
          state.errorClass = "transport_error";
        }
        writeOnce();
        controller.error(error);
      }
    },
    async cancel(reason) {
      finalizeParser();
      writeOnce();
      try {
        await reader.cancel(reason);
      } catch {
        // Reader may already be closed or aborted.
      }
    },
  });
  return new Response(stream, {
    status: response.status,
    statusText: response.statusText,
    headers: new Headers(response.headers),
  });
}

async function readRequestBodyText(url, init) {
  if (init && init.body !== undefined) {
    const body = init.body;
    if (typeof body === "string") return body;
    if (body instanceof ArrayBuffer) return new TextDecoder().decode(body);
    if (ArrayBuffer.isView(body)) {
      return new TextDecoder().decode(
        new Uint8Array(body.buffer, body.byteOffset, body.byteLength),
      );
    }
    throw new Error("OpenRouter plugin refuses unsupported request body type");
  }
  if (url instanceof Request) {
    try {
      return await url.clone().text();
    } catch {
      throw new Error("OpenRouter plugin could not read Request body");
    }
  }
  throw new Error("OpenRouter plugin requires a JSON request body");
}

function parseTargetUrl(url) {
  const raw = url instanceof Request ? url.url : url instanceof URL ? url.href : url;
  if (typeof raw !== "string" || !raw) {
    throw new Error("OpenRouter plugin refuses invalid request URL");
  }
  try {
    return new URL(raw);
  } catch {
    throw new Error("OpenRouter plugin refuses unparseable request URL");
  }
}

let initialized = false;
let cachedApiKey = "";
let cachedSecrets = [];
let cachedPolicy = null;
let cachedPolicyError = null;

function initOnce() {
  if (!initialized) {
    initialized = true;
    const rawKey = process.env[OPENROUTER_SECRET_ENV];
    delete process.env[OPENROUTER_SECRET_ENV];
    cachedApiKey = typeof rawKey === "string" ? rawKey.trim() : "";
    cachedSecrets = [
      ...new Set([rawKey, cachedApiKey].filter((s) => typeof s === "string" && s.length)),
    ];
    // Capture policy errors at load rather than throwing out of plugin init:
    // opencode skips a plugin that throws during initialization, which would
    // drop guards and the fetch wrapper. Throwing in assertReady() fails closed
    // on every request and tool execution instead.
    try {
      cachedPolicy = loadPolicy();
    } catch (error) {
      cachedPolicyError = error;
    }
  }
  return {
    apiKey: cachedApiKey,
    secrets: cachedSecrets,
    policy: cachedPolicy,
    policyError: cachedPolicyError,
  };
}

export default async function BossOpenRouterPlugin(context) {
  // opencode 1.19.6 may invoke a plugin's default export more than once per
  // process; capture key and policy once so deleting the env var on the first
  // call does not break subsequent invocations.
  const { apiKey, secrets, policy, policyError } = initOnce();

  return createOpencodePlugin(context, {
    label: "Boss OpenRouter",
    providerId: OPENROUTER_PROVIDER_ID,
    secretKeys: [OPENROUTER_SECRET_ENV],
    redactSecrets: () => secrets,
    // opencode counts reasoning apart from output for this provider.
    extraUsageFields: (tokens) => ({ reasoning_tokens: tokens.reasoning }),
    assertReady() {
      if (policyError) throw policyError;
      if (!policy) throw new Error("OpenRouter policy failed to load");
    },
    async configure({ client }) {
      // auth.loader is activated only for providers with a stored auth entry.
      // Store a nonsecret sentinel so the real key never enters persisted auth state.
      await client.auth.set({
        path: { id: OPENROUTER_PROVIDER_ID },
        body: { type: "api", key: "boss-plugin" },
      });
    },
    createFetch({ home, ready }) {
      return createOpencodeFetchWrapper({
        ready,
        async prepareRequest(url, init) {
          if (!apiKey) {
            throw new Error(`Boss OpenRouter plugin requires ${OPENROUTER_SECRET_ENV}`);
          }
          const method = String(
            init?.method ?? (url instanceof Request ? url.method : "GET"),
          ).toUpperCase();
          if (method !== "POST") {
            throw new Error(`OpenRouter plugin refuses non-POST request method: ${method}`);
          }
          const targetUrl = parseTargetUrl(url);
          if (
            targetUrl.username ||
            targetUrl.password ||
            targetUrl.search ||
            targetUrl.hash ||
            targetUrl.origin !== policy.target.origin ||
            targetUrl.pathname !== policy.target.chatCompletionsPath
          ) {
            throw new Error(
              "OpenRouter plugin refuses request outside allowed chat-completions endpoint",
            );
          }
          const rawBody = await readRequestBodyText(url, init);
          let body;
          try {
            body = JSON.parse(rawBody);
          } catch {
            throw new Error("OpenRouter plugin refuses non-JSON request body");
          }
          if (!isPlainObject(body)) {
            throw new Error("OpenRouter plugin requires a JSON object request body");
          }
          if (body.model !== policy.model) {
            throw new Error("OpenRouter plugin refuses request for unpinned model");
          }
          if (Object.hasOwn(body, "models") && body.models !== undefined) {
            throw new Error("OpenRouter plugin refuses request with models fallback list");
          }
          if (Object.hasOwn(body, "route") && body.route !== undefined) {
            throw new Error("OpenRouter plugin refuses request with route override");
          }
          if (Object.hasOwn(body, "preset") && body.preset !== undefined) {
            throw new Error("OpenRouter plugin refuses request with preset override");
          }
          if (Object.hasOwn(body, "plugins") && body.plugins !== undefined) {
            throw new Error("OpenRouter plugin refuses request with plugins override");
          }
          body.provider = cloneProviderPolicy(policy.provider);
          const headers = new Headers(
            init?.headers ?? (url instanceof Request ? url.headers : undefined),
          );
          headers.set("authorization", `Bearer ${apiKey}`);
          headers.set("content-type", "application/json");
          headers.delete("content-length");
          const signal = init?.signal ?? (url instanceof Request ? url.signal : undefined);
          return {
            url: targetUrl.href,
            init: {
              ...init,
              method: "POST",
              headers,
              body: JSON.stringify(body),
              redirect: "error",
              signal,
            },
          };
        },
        shouldRetry(response) {
          if (response.headers.get("x-should-retry")?.trim().toLowerCase() === "false") {
            return false;
          }
          if (response.status === 429) return true;
          if (response.status === 402 && hasRetryAfter(response)) return true;
          return false;
        },
        async onResponse({ response, callId, attempt, backoff, retrying }) {
          const state = newCaptureState(response.status, backoff);
          if (!response.ok) {
            let rawText = "";
            let parsed = null;
            try {
              rawText = await response.clone().text();
              if (rawText) parsed = JSON.parse(rawText);
            } catch {
              // Non-JSON or unreadable body; classify from HTTP status.
            }
            const { errorType } = extractErrorTypeAndMessage(parsed, rawText);
            state.errorClass = classifyError(response.status, errorType, hasRetryAfter(response));
            appendRequestRecord(home, callId, attempt, state);
            if (retrying) return response;
            return withErrorMarker(response, state.errorClass, parsed, rawText, secrets);
          }
          const contentType = (response.headers.get("content-type") || "").toLowerCase();
          if (contentType.includes("text/event-stream")) {
            return wrapSseResponse(
              response,
              home,
              callId,
              attempt,
              state,
              secrets,
              policy.approvedProviders,
            );
          }
          let allowed = true;
          if (contentType.includes("application/json")) {
            try {
              allowed = applyChunkToCapture(
                state,
                await response.clone().json(),
                secrets,
                policy.approvedProviders,
              );
            } catch {
              // Record the HTTP status even if JSON body parsing fails.
            }
          }
          appendRequestRecord(home, callId, attempt, state);
          if (!allowed) {
            return withErrorMarker(response, "unapproved_provider", null, "", secrets);
          }
          return response;
        },
      });
    },
  });
}
