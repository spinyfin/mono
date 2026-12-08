// ACP child for the real host/chat-service regression. Only the SDK transport
// is fake: prompt handling and all task/turn notifications use ClaudeAcpAgent.
import assert from "node:assert/strict";
import { existsSync } from "node:fs";
import { createInterface } from "node:readline";
import { setTimeout as delay } from "node:timers/promises";
import { makeLiveFixture } from "./session-fixture.js";

const gate = process.argv[2];
const write = (value: unknown) => process.stdout.write(JSON.stringify(value) + "\n");
const phase = (value: string) =>
  write({ jsonrpc: "2.0", method: "_test/phase", params: { value } });
const f = makeLiveFixture(
  async () => ({}),
  async (notification) => {
    write({
      jsonrpc: "2.0",
      method: "session/update",
      params: { ...notification, sessionId: "sess-1" },
    });
  },
);
const input = f.input[Symbol.asyncIterator]();
let serial = 0;
const sdk = async (message: Record<string, unknown>) => {
  await f.sendSdk({ uuid: `sdk-${++serial}`, session_id: "s1", ...message });
};
const state = (value: string) =>
  sdk({ type: "system", subtype: "session_state_changed", state: value });
const result = (origin?: object) =>
  sdk({
    type: "result",
    subtype: "success",
    is_error: false,
    duration_ms: 1,
    duration_api_ms: 1,
    num_turns: 1,
    result: "Done",
    stop_reason: "end_turn",
    total_cost_usd: 0,
    usage: { input_tokens: 1, output_tokens: 1 },
    modelUsage: {},
    ...(origin ? { origin } : {}),
  });
const output = (text: string, parent: string | null = null) =>
  sdk({
    type: "assistant",
    parent_tool_use_id: parent,
    message: {
      id: `message-${serial}`,
      role: "assistant",
      model: "claude-opus-4-6",
      content: [{ type: "text", text }],
      usage: { input_tokens: 1, output_tokens: 1 },
    },
  });
const notification = () =>
  sdk({
    type: "system",
    subtype: "task_notification",
    task_id: "child",
    tool_use_id: "launch",
    status: "completed",
    summary:
      "Verify release signed worker: waiting on its own background work; result may be interim",
  });
const transcriptOnly = () =>
  sdk({
    type: "user",
    parent_tool_use_id: null,
    isReplay: true,
    queueTranscriptOnly: true,
    message: {
      role: "user",
      content:
        "<task-notification>waiting on its own background work; result may be interim</task-notification>",
    },
  });
async function waitGate(name: string) {
  while (!existsSync(`${gate}.${name}`)) await delay(5);
}

async function replayBoundary() {
  await waitGate("end");
  await result();
  await delay(3);
  await notification();
  await transcriptOnly();
  await state("idle");
  await delay(2300);
  // Session state also covers background wakes. This wake only records the
  // duplicate in the transcript: no root model request, output, or result.
  await state("running");
  await notification();
  await transcriptOnly();
  phase("duplicates-replayed");
  await waitGate("autonomous");
  // A real root request must still open a turn, even without a state change.
  await sdk({ type: "system", subtype: "status", status: "requesting" });
  phase("autonomous-requested");
  await waitGate("output");
  await output("Autonomous work");
  phase("autonomous-open");
  await waitGate("finish");
  await result({ kind: "task-notification" });
  await state("idle");
  phase("autonomous-finished");
}

async function handle(request: {
  id: number;
  method: string;
  params: Parameters<typeof f.agent.prompt>[0];
}) {
  switch (request.method) {
    case "initialize": {
      const response = await f.agent.initialize({
        protocolVersion: 1,
        clientCapabilities: {
          _meta: {
            jetbrains: {
              air: { version: 1, capabilities: ["asyncTasks", "nativeSubagentSessions"] },
            },
          },
        },
      });
      write({ jsonrpc: "2.0", id: request.id, result: response });
      break;
    }
    case "session/new":
      write({ jsonrpc: "2.0", id: request.id, result: { sessionId: "sess-1" } });
      break;
    case "session/prompt": {
      const response = f.agent.prompt({ ...request.params, sessionId: "s1" });
      const sent = await input.next();
      assert(!sent.done);
      await sdk({
        type: "user",
        uuid: sent.value.uuid,
        parent_tool_use_id: null,
        isReplay: true,
        message: sent.value.message,
      });
      await state("running");
      const text = request.params.prompt[0].text;
      await output(`Received: ${text}`);
      if (text === "initial") {
        phase("initial-output");
        void replayBoundary().catch(fail);
      } else {
        await result();
        await state("idle");
      }
      write({ jsonrpc: "2.0", id: request.id, result: await response });
      break;
    }
    default:
      throw new Error(`Unexpected request: ${request.method}`);
  }
}
function fail(error: unknown) {
  console.error(error);
  process.exit(1);
}
for await (const line of createInterface({ input: process.stdin })) {
  void handle(JSON.parse(line)).catch(fail);
}
f.stream.end();
process.exit(0);
