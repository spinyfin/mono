// Local, dependency-free plugin for the pinned opencode ACP runtime.
import { appendFileSync, chmodSync, readFileSync } from "node:fs";
import { isAbsolute, join, resolve } from "node:path";
import { spawnSync } from "node:child_process";
import { setTimeout as sleep } from "node:timers/promises";

const secretKeys = ["AWS_BEARER_TOKEN_BEDROCK", "OPENCODE_BOSS_HOME", "OPENCODE_BOSS_GUARDS"];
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
      // This sentinel is not a credential; the bearer token remains in memory.
      await client.auth.set({
        path: { id: "amazon-bedrock" },
        body: { type: "api", key: "boss-plugin" },
      });
    },
    "shell.env": async (_input, output) => {
      for (const key of secretKeys) output.env[key] = "";
    },
    "tool.execute.before": async (input, output) => {
      ready();
      const name = toolNames[input.tool];
      if (!name) throw new Error("Boss PreToolUse denied unsupported tool");
      const guards = JSON.parse(readFileSync(guardsFile, "utf8"));
      if (!Array.isArray(guards) || !guards.length)
        throw new Error("Boss PreToolUse guard suite missing");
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
      for (const command of guards) {
        if (
          !Array.isArray(command) ||
          !command.length ||
          !command.every((x) => typeof x === "string") ||
          !isAbsolute(command[0])
        ) {
          throw new Error("Boss PreToolUse guard command must be an absolute argv");
        }
        const result = spawnSync(command[0], command.slice(1), {
          input: payload,
          encoding: "utf8",
          env: scrub(process.env),
          cwd: directory,
          timeout: 30000,
          maxBuffer: 1024 * 1024,
        });
        if (result.error || result.status !== 0)
          throw new Error("Boss PreToolUse guard denied tool execution");
        if (result.stdout.trim()) {
          let decision;
          try {
            decision = JSON.parse(result.stdout);
          } catch {
            throw new Error("Boss PreToolUse invalid guard response");
          }
          if (!decision || typeof decision !== "object" || Array.isArray(decision))
            throw new Error("Boss PreToolUse invalid guard response");
          if (
            decision.continue === false ||
            (decision.decision !== undefined && decision.decision !== "allow") ||
            (decision.hookSpecificOutput?.permissionDecision !== undefined &&
              decision.hookSpecificOutput.permissionDecision !== "allow")
          ) {
            throw new Error("Boss PreToolUse guard denied tool execution");
          }
        }
      }
    },
    auth: {
      provider: "amazon-bedrock",
      methods: [],
      loader: async () => ({
        fetch: async (url, init) => {
          ready();
          for (let attempt = 0; ; attempt++) {
            const response = await fetch(url, init);
            if (response.status !== 429) {
              if (attempt)
                append(home, "throttle-events.jsonl", {
                  ts_ms: Date.now(),
                  status: response.status,
                  attempt,
                  streak: 0,
                  backoff_ms: 0,
                  "x-amzn-requestid": response.headers.get("x-amzn-requestid"),
                });
              return response;
            }
            const backoff = attempt < 6 ? retryDelay(response, attempt) : 0;
            append(home, "throttle-events.jsonl", {
              ts_ms: Date.now(),
              status: 429,
              attempt,
              streak: attempt + 1,
              backoff_ms: backoff,
              "x-amzn-requestid": response.headers.get("x-amzn-requestid"),
            });
            if (attempt === 6) return response;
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
