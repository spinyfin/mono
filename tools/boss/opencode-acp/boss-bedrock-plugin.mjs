// Local, dependency-free Amazon Bedrock plugin for the pinned opencode ACP runtime.
// opencode treats every named export of a listed plugin file as a plugin
// function, so this module exports only its default.
import {
  appendJsonl,
  createOpencodeFetchWrapper,
  createOpencodePlugin,
} from "./boss-opencode-shared.mjs";

const BEDROCK_SECRET_ENV = "AWS_BEARER_TOKEN_BEDROCK";

// The qualified SDK reads body.type, while Bedrock supplies the exception
// class in x-amzn-errortype. Keep that identity in ACP errors so expired
// credentials cannot become an unclassified, retryable APIError.
async function withProviderErrorType(response) {
  const type = response.headers.get("x-amzn-errortype")?.split(":")[0];
  if (response.ok || !type) return response;
  try {
    const body = await response.clone().json();
    if (!body || typeof body !== "object" || Array.isArray(body) || body.type) return response;
    const headers = new Headers(response.headers);
    headers.delete("content-length");
    headers.delete("content-encoding");
    headers.set("content-type", "application/json");
    return new Response(JSON.stringify({ ...body, type }), {
      status: response.status,
      statusText: response.statusText,
      headers,
    });
  } catch {
    return response;
  }
}

export default async function BossBedrockPlugin(context) {
  return createOpencodePlugin(context, {
    label: "Boss Bedrock",
    providerId: "amazon-bedrock",
    secretKeys: [BEDROCK_SECRET_ENV],
    redactSecrets: () => [process.env[BEDROCK_SECRET_ENV], process.env[BEDROCK_SECRET_ENV]?.trim()],
    async configure({ client }) {
      // auth.loader is activated only for providers with a stored auth entry.
      // opencode 1.19.6 passes this stored api key to createAmazonBedrock,
      // overriding AWS_BEARER_TOKEN_BEDROCK, so the fetch wrapper replaces
      // Authorization with the in-process bearer token on every request.
      // This sentinel keeps the real token out of persisted auth state.
      await client.auth.set({
        path: { id: "amazon-bedrock" },
        body: { type: "api", key: "boss-plugin" },
      });
    },
    createFetch({ home, ready }) {
      return createOpencodeFetchWrapper({
        ready,
        prepareRequest(url, init) {
          const token = process.env[BEDROCK_SECRET_ENV]?.trim();
          if (!token) throw new Error(`Boss Bedrock plugin requires ${BEDROCK_SECRET_ENV}`);
          const headers = new Headers(
            init?.headers ?? (url instanceof Request ? url.headers : undefined),
          );
          headers.set("authorization", `Bearer ${token}`);
          return { url, init: { ...init, headers } };
        },
        shouldRetry: (response) => response.status === 429,
        async onResponse({ response, callId, attempt, backoff, retrying }) {
          if (response.status !== 429) {
            // Every non-429 response is recorded, first-try ones included: the engine
            // computes the rolling 429 share from this log, so it needs the denominator.
            try {
              appendJsonl(home, "throttle-events.jsonl", {
                ts_ms: Date.now(),
                call_id: callId,
                status: response.status,
                attempt,
                streak: 0,
                backoff_ms: 0,
                "x-amzn-requestid": response.headers.get("x-amzn-requestid"),
              });
            } catch {
              console.error("Boss Bedrock response telemetry append failed");
            }
            return withProviderErrorType(response);
          }
          appendJsonl(home, "throttle-events.jsonl", {
            ts_ms: Date.now(),
            call_id: callId,
            status: 429,
            attempt,
            streak: attempt + 1,
            backoff_ms: backoff,
            "x-amzn-requestid": response.headers.get("x-amzn-requestid"),
          });
          if (!retrying) return withProviderErrorType(response);
          return response;
        },
      });
    },
  });
}
