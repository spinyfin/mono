import type { SessionNotification } from "@agentclientprotocol/sdk/unstable";
import { apiRetryWarning } from "./session-failure-extension.js";

export const API_RETRY_META = "dev.spinyfin.boss/apiRetry";

/** Forward every retry, including legacy CLI events absent from SDKMessage.
 * Standard text is a fallback for clients that do not interpret the metadata.
 * Boss consumes the metadata as transient state rather than assistant prose. */
export async function forwardApiRetry(
  sessionId: string,
  message: unknown,
  publish: (notification: SessionNotification) => Promise<void>,
): Promise<boolean> {
  if (!message || typeof message !== "object") return false;
  const event = message as Record<string, unknown>;
  if (event.type !== "system" || !["api_retry", "api_error"].includes(String(event.subtype))) {
    return false;
  }
  const attempt = nonnegativeInteger(event.retryAttempt ?? event.attempt);
  const maxRetries = nonnegativeInteger(event.maxRetries ?? event.max_retries);
  const retryDelayMs = nonnegativeInteger(event.retryInMs ?? event.retry_delay_ms);
  const error = event.error;
  const formatted =
    error && typeof error === "object" ? (error as Record<string, unknown>).formatted : undefined;
  const messageText =
    typeof formatted === "string" && formatted.trim()
      ? formatted
      : event.subtype === "api_retry"
        ? apiRetryWarning(event as unknown as Parameters<typeof apiRetryWarning>[0]).details
        : typeof error === "string"
          ? error
          : "Claude API request failed";
  const retrying = attempt !== undefined && maxRetries !== undefined && retryDelayMs !== undefined;
  const title = retrying ? `Retrying (${attempt}/${maxRetries}): ${messageText}` : messageText;
  await publish({
    sessionId,
    update: {
      sessionUpdate: "agent_message_chunk",
      content: { type: "text", text: `\n\n${title}\n\n` },
      _meta: {
        [API_RETRY_META]: {
          message: messageText,
          retrying,
          ...(retrying ? { attempt, maxRetries, retryDelayMs } : {}),
        },
      },
    },
  });
  return true;
}

function nonnegativeInteger(value: unknown): number | undefined {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 0 ? value : undefined;
}
