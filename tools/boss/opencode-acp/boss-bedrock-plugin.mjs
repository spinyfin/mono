// Local, dependency-free plugin for the pinned opencode ACP runtime.
import { appendFileSync, chmodSync, readFileSync } from "node:fs";
import { basename, isAbsolute, join, resolve } from "node:path";
import { spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import { setTimeout as sleep } from "node:timers/promises";

const secretKeys = ["AWS_BEARER_TOKEN_BEDROCK", "OPENCODE_BOSS_HOME", "OPENCODE_BOSS_GUARDS"];
const defaultGuardTimeoutSec = 30;
const maxTimeoutMs = 2147483647;
const allowedDecisions = new Set(["allow", "approve"]);
const toolNames = {
  bash: "Bash",
  read: "Read",
  write: "Write",
  edit: "Edit",
  apply_patch: "apply_patch",
  glob: "Glob",
  grep: "Grep",
  task: "Task",
  todowrite: "TodoWrite",
  webfetch: "WebFetch",
  websearch: "WebSearch",
  question: "AskUserQuestion",
};

function scrub(env) {
  const clean = { ...env };
  for (const key of secretKeys) clean[key] = "";
  return clean;
}

function guardApplies(matcher, toolName) {
  return matcher === "*" || matcher === ".*" || matcher === "" || matcher === toolName;
}

function sanitizeReason(reason, secrets) {
  if (typeof reason !== "string") return "";
  let text = reason.trim();
  if (!text) return "";
  for (const secret of secrets) {
    if (secret) text = text.replaceAll(secret, "[REDACTED]");
  }
  return text.length > 4000 ? text.slice(0, 2000) + "..." + text.slice(-2000) : text;
}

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

function parseGuardEntry(entry) {
  if (!entry || typeof entry !== "object" || Array.isArray(entry)) {
    throw new Error("Boss PreToolUse guard entry must be an object");
  }
  const { argv, matcher = "*", timeout_sec: timeoutSec = defaultGuardTimeoutSec } = entry;
  if (
    !Array.isArray(argv) ||
    !argv.length ||
    !argv.every((x) => typeof x === "string") ||
    !isAbsolute(argv[0])
  ) {
    throw new Error("Boss PreToolUse guard argv must be an absolute argv");
  }
  const resolvedMatcher = matcher === null ? "*" : matcher;
  if (typeof resolvedMatcher !== "string") {
    throw new Error("Boss PreToolUse guard matcher must be a string");
  }
  const resolvedTimeoutSec = timeoutSec === null ? defaultGuardTimeoutSec : timeoutSec;
  if (
    typeof resolvedTimeoutSec !== "number" ||
    !Number.isFinite(resolvedTimeoutSec) ||
    resolvedTimeoutSec <= 0 ||
    resolvedTimeoutSec * 1000 > maxTimeoutMs
  ) {
    throw new Error("Boss PreToolUse guard timeout_sec must be a positive number");
  }
  return { argv, matcher: resolvedMatcher, timeoutMs: resolvedTimeoutSec * 1000 };
}

function runGuard(argv, payload, cwd, env, timeoutMs) {
  return new Promise((resolvePromise) => {
    const started = performance.now();
    const child = spawn(argv[0], argv.slice(1), {
      cwd,
      env,
      stdio: ["pipe", "pipe", "pipe"],
      detached: true,
    });
    let stdout = "";
    let stderrChunks = [];
    let stderrHead = 0;
    let retainedStderrBytes = 0;
    let stdoutBytes = 0;
    let stderrBytes = 0;
    let settled = false;
    const maxBuffer = 1024 * 1024;
    const killGroup = () => {
      if (child.pid) {
        try {
          process.kill(-child.pid, "SIGKILL");
          return;
        } catch {}
      }
      try {
        child.kill("SIGKILL");
      } catch {}
    };
    const finish = (outcome, code = null, detail = "") => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      let tail = Buffer.concat(stderrChunks.slice(stderrHead), retainedStderrBytes);
      if (stderrBytes > maxBuffer) {
        // Drop a partial leading UTF-8 character at the truncated boundary.
        let start = 0;
        while (start < tail.length && (tail[start] & 0xc0) === 0x80) start++;
        tail = tail.subarray(start);
      }
      const stderr = tail.toString("utf8");
      resolvePromise({
        outcome,
        code,
        detail,
        stdout,
        stderr: stderrBytes > maxBuffer ? `[guard stderr truncated]\n${stderr}` : stderr,
        durationMs: Math.round(performance.now() - started),
      });
    };
    const abort = (outcome, detail) => {
      killGroup();
      child.stdout.destroy();
      child.stderr.destroy();
      finish(outcome, null, detail);
    };
    const timer = setTimeout(
      () => abort("timeout", `guard timed out after ${timeoutMs} ms`),
      timeoutMs,
    );
    child.stdout.setEncoding("utf8");
    child.stdout.on("data", (chunk) => {
      stdoutBytes += Buffer.byteLength(chunk, "utf8");
      if (stdoutBytes > maxBuffer) {
        abort("output_limit", "guard failed: stdout exceeded 1 MiB");
        return;
      }
      stdout += chunk;
    });
    child.stderr.on("data", (chunk) => {
      // Bound retained stderr without denying successful, verbose guards.
      stderrBytes += chunk.length;
      retainedStderrBytes += chunk.length;
      stderrChunks.push(chunk);
      while (retainedStderrBytes > maxBuffer) {
        const first = stderrChunks[stderrHead];
        const excess = retainedStderrBytes - maxBuffer;
        if (first.length <= excess) {
          retainedStderrBytes -= first.length;
          stderrChunks[stderrHead++] = null;
        } else {
          stderrChunks[stderrHead] = first.subarray(excess);
          retainedStderrBytes -= excess;
        }
      }
      if (stderrHead > 1024 && stderrHead * 2 > stderrChunks.length) {
        stderrChunks = stderrChunks.slice(stderrHead);
        stderrHead = 0;
      }
    });
    child.stdin.on("error", () => {});
    child.on("error", (error) => {
      finish("crash", null, `guard failed to start: ${error.message}`);
    });
    child.on("close", (code, signal) => {
      finish(
        signal ? "crash" : code === 0 ? "success" : "exit_code",
        code,
        signal
          ? `guard crashed with signal ${signal}`
          : code
            ? `guard exited with code ${code}`
            : "",
      );
    });
    child.stdin.end(payload);
  });
}

function append(home, file, record) {
  const path = join(home, file);
  appendFileSync(path, JSON.stringify(record) + "\n", { mode: 0o600 });
  chmodSync(path, 0o600);
}

function retryDelay(response, attempt) {
  const millis = Number(response.headers.get("retry-after-ms"));
  const after = response.headers.get("retry-after");
  const seconds = after === null ? 0 : Number(after);
  const server =
    millis > 0
      ? millis
      : Number.isFinite(seconds)
        ? seconds * 1000
        : Math.max(0, Date.parse(after) - Date.now());
  return Math.max(server || 0, Math.floor(Math.random() * Math.min(20000, 2000 * 2 ** attempt)));
}

export default async function BossBedrockPlugin({ client, directory }) {
  const home = process.env.OPENCODE_BOSS_HOME;
  const guardsFile = process.env.OPENCODE_BOSS_GUARDS;
  const sessions = new Map();
  const messages = new Map();
  const seen = new Set();
  let telemetryError;
  // Keep the hook registered even when provisioning is incomplete: throwing
  // during plugin initialization would make opencode skip this plugin.
  function ready() {
    if (!home || !isAbsolute(home) || !guardsFile || !isAbsolute(guardsFile)) {
      throw new Error("Boss Bedrock plugin requires absolute telemetry and guard paths");
    }
    if (telemetryError) throw new Error("Boss Bedrock telemetry failed; refusing further work");
  }
  return {
    async config(config) {
      // ACP session/new does not forward a title in opencode 1.19.6.
      config.agent ??= {};
      config.agent.title = { ...config.agent.title, disable: true };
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
    "shell.env": async (_input, output) => {
      for (const key of secretKeys) output.env[key] = "";
    },
    "tool.execute.before": async (input, output) => {
      // The internal repair tool only returns argument errors to the model.
      if (input.tool === "invalid") return;
      const started = performance.now();
      const redact = (text) =>
        sanitizeReason(text, [
          process.env.AWS_BEARER_TOKEN_BEDROCK,
          process.env.AWS_BEARER_TOKEN_BEDROCK?.trim(),
        ]);
      const recordDenial = (record) => {
        console.error(`Boss PreToolUse denial ${JSON.stringify(record)}`);
        append(home, "guard-denials.jsonl", record);
      };
      const deny = (
        outcome,
        reason,
        guardName = "guard-suite",
        durationMs = Math.round(performance.now() - started),
      ) => {
        const safeReason = redact(reason) || "guard denied the tool call without a reason";
        const record = {
          guard: guardName,
          outcome,
          duration_ms: durationMs,
          session_id: redact(input.sessionID),
          call_id: redact(input.callID),
          reason: safeReason,
        };
        let persistenceError = "";
        try {
          recordDenial(record);
        } catch (error) {
          persistenceError = `; denial diagnostic persistence failed: ${redact(error.message)}`;
        }
        throw new Error(
          `Boss PreToolUse guard denied tool execution (${guardName}, ${outcome}): ${safeReason}${persistenceError}`,
        );
      };
      let guards;
      const name = toolNames[input.tool];
      try {
        ready();
        if (!name) throw new Error("Boss PreToolUse denied unsupported tool");
        guards = JSON.parse(readFileSync(guardsFile, "utf8"));
        if (!Array.isArray(guards) || !guards.length)
          throw new Error("Boss PreToolUse guard suite missing");
        guards = guards.map((entry) => ({ ...parseGuardEntry(entry), name: entry.name }));
      } catch (error) {
        deny("setup_failure", error.message);
      }
      const args = { ...output.args };
      if (args.filePath !== undefined) args.file_path = args.filePath;
      if (args.oldString !== undefined) args.old_string = args.oldString;
      if (args.newString !== undefined) args.new_string = args.newString;
      if (input.tool === "apply_patch") args.input = args.patchText;
      const cwd =
        input.tool === "bash" && args.workdir ? resolve(directory, args.workdir) : directory;
      if (input.tool === "bash" && args.workdir) args.path = cwd;
      const payload = JSON.stringify({
        hook_event_name: "PreToolUse",
        session_id: input.sessionID,
        tool_use_id: input.callID,
        cwd,
        tool_name: name,
        tool_input: args,
      });
      for (const entry of guards) {
        const { argv, matcher, timeoutMs } = entry;
        if (!guardApplies(matcher, name)) continue;
        const result = await runGuard(argv, payload, directory, scrub(process.env), timeoutMs);
        const guardName = redact(typeof entry.name === "string" ? entry.name : basename(argv[0]));
        const denyGuard = (outcome, reason) => deny(outcome, reason, guardName, result.durationMs);
        const invalid = (reason) =>
          denyGuard(
            result.outcome === "exit_code" ? "exit_code" : "invalid_response",
            result.outcome === "exit_code"
              ? `${result.detail}: ${result.stderr || result.stdout || reason}`
              : reason,
          );
        // Inner guards emit searchable diagnostics on stderr. Preserve them in
        // the adapter log without ever forwarding credentials or raw commands.
        for (const line of result.stderr.split("\n")) {
          if (!line.startsWith("Boss PreToolUse denial ")) continue;
          let record;
          try {
            record = JSON.parse(line.slice("Boss PreToolUse denial ".length));
            if (!record || typeof record !== "object") continue;
          } catch {
            console.error(redact(line));
            continue;
          }
          try {
            recordDenial({
              guard: redact(record.guard),
              outcome: redact(record.outcome),
              duration_ms: Number.isFinite(record.duration_ms) ? record.duration_ms : 0,
              call_id: redact(record.call_id),
              session_id: redact(input.sessionID),
              reason: redact(record.reason),
            });
          } catch (error) {
            denyGuard("diagnostic_failure", `cannot retain inner denial: ${error.message}`);
          }
        }
        if (["timeout", "crash", "output_limit"].includes(result.outcome)) {
          denyGuard(
            result.outcome,
            `${result.detail}${result.stderr.trim() ? `: ${result.stderr}` : ""}`,
          );
        }
        if (result.stdout.trim()) {
          let decision;
          try {
            decision = JSON.parse(result.stdout);
          } catch {
            invalid("invalid guard response: expected JSON");
          }
          if (!decision || typeof decision !== "object" || Array.isArray(decision))
            invalid("invalid guard response: expected an object");
          if (
            decision.hookSpecificOutput !== undefined &&
            (!decision.hookSpecificOutput ||
              typeof decision.hookSpecificOutput !== "object" ||
              Array.isArray(decision.hookSpecificOutput))
          ) {
            invalid("invalid guard response: hookSpecificOutput must be an object");
          }
          if (
            decision.continue === false ||
            (decision.decision !== undefined && !allowedDecisions.has(decision.decision)) ||
            (decision.hookSpecificOutput?.permissionDecision !== undefined &&
              !allowedDecisions.has(decision.hookSpecificOutput.permissionDecision))
          ) {
            const rawReason = [
              decision.reason,
              decision.hookSpecificOutput?.permissionDecisionReason,
              decision.stopReason,
              result.stderr,
            ].find((candidate) => typeof candidate === "string" && candidate.trim());
            denyGuard("structured_denial", rawReason);
          }
        }
        // An allow response never overrides a failed process.
        if (result.outcome !== "success") {
          denyGuard(
            result.outcome,
            `${result.detail}${result.stderr.trim() ? `: ${result.stderr}` : ""}`,
          );
        }
      }
    },
    auth: {
      provider: "amazon-bedrock",
      methods: [],
      loader: async () => ({
        fetch: async (url, init) => {
          ready();
          const token = process.env.AWS_BEARER_TOKEN_BEDROCK?.trim();
          if (!token) throw new Error("Boss Bedrock plugin requires AWS_BEARER_TOKEN_BEDROCK");
          const headers = new Headers(
            init?.headers ?? (url instanceof Request ? url.headers : undefined),
          );
          headers.set("authorization", `Bearer ${token}`);
          const requestInit = { ...init, headers };
          // Shared by all attempts, so concurrent requests' retries stay distinct.
          const callId = randomUUID();
          for (let attempt = 0; ; attempt++) {
            const response = await fetch(url, requestInit);
            if (response.status !== 429) {
              // Every non-429 response is recorded, first-try ones included: the engine
              // computes the rolling 429 share from this log, so it needs the denominator.
              try {
                append(home, "throttle-events.jsonl", {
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
            const backoff = attempt < 6 ? retryDelay(response, attempt) : 0;
            append(home, "throttle-events.jsonl", {
              ts_ms: Date.now(),
              call_id: callId,
              status: 429,
              attempt,
              streak: attempt + 1,
              backoff_ms: backoff,
              "x-amzn-requestid": response.headers.get("x-amzn-requestid"),
            });
            if (attempt === 6) return withProviderErrorType(response);
            await response.body?.cancel();
            await sleep(backoff, undefined, { signal: init?.signal });
          }
        },
      }),
    },
    event: async ({ event }) => {
      try {
        const p = event.properties;
        if (event.type === "session.created" || event.type === "session.updated")
          sessions.set(p.info.id, p.info);
        if (event.type === "message.updated") messages.set(p.info.id, p.info);
        if (event.type !== "message.part.updated" || p.part.type !== "step-finish") return;
        ready();
        const part = p.part;
        const key = `${part.sessionID}/${part.messageID}/${part.id}`;
        if (seen.has(key)) return;
        // Reserve before any async SDK lookup; duplicate deliveries can overlap.
        seen.add(key);
        const message =
          messages.get(part.messageID) ??
          (
            await client.session.message({
              path: { id: part.sessionID, messageID: part.messageID },
            })
          ).data?.info;
        const session =
          sessions.get(part.sessionID) ??
          (await client.session.get({ path: { id: part.sessionID } })).data;
        if (!message || !session) throw new Error("Missing usage context");
        const t = part.tokens;
        append(home, "usage.jsonl", {
          session_id: part.sessionID,
          message_id: part.messageID,
          part_id: part.id,
          model: message.modelID,
          finish_reason: part.reason,
          is_subagent: Boolean(session.parentID),
          is_compaction: message.agent === "compaction",
          input_tokens: t.input,
          cache_write_tokens: t.cache.write,
          cache_read_tokens: t.cache.read,
          output_tokens: t.output,
          ts_ms: p.time,
          started_at_ms: message.time.created,
        });
      } catch (error) {
        telemetryError = error;
        // No event payloads or provider response bodies (which may contain secrets).
        process.stderr.write("Boss Bedrock usage capture failed\n");
      }
    },
  };
}
