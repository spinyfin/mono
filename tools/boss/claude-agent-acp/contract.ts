// Compiled against the same patched source/dependencies as the shipped adapter.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { NativeSubagentRuntime, type NativeSubagentSession } from "./native-subagents.js";
import type { AcpSessionNotification } from "./acp-subagents.js";
import { NATIVE_SUBAGENT_LAUNCH_MODE_CAPABILITY } from "./native-launch.js";
import { AcpToolCallRenderer } from "./tool-calls/renderer.js";
import { ToolCallFieldTracker } from "./tool-calls/field-tracker.js";
import { ClaudeAcpAgent, taskNotificationDuration } from "./v1/acp-agent.js";

const renderer = AcpToolCallRenderer.for({
  _meta: { jetbrains: { air: { version: 1, nativeSubagentSessions: true } } },
});

function launch(event: AcpSessionNotification | undefined) {
  assert(event);
  assert(
    event.update.sessionUpdate === "subagent_spawned" ||
      event.update.sessionUpdate === "subagent_launch_update",
  );
  return event.update;
}

function fixture(restored = false) {
  const events: AcpSessionNotification[] = [];
  const state: NativeSubagentSession = {};
  const publish = async (event: AcpSessionNotification) => {
    events.push(event);
  };
  const runtime = new NativeSubagentRuntime(
    "air",
    "root",
    state,
    publish,
    { log() {} },
    restored
      ? async () => [{ agentId: "restored", launchId: "old-call", agentType: "Explore" }]
      : undefined,
  );
  const tracker = new ToolCallFieldTracker();
  const route = async (update: AcpSessionNotification["update"], parent?: string) => {
    if (parent) {
      update._meta = {
        ...update._meta,
        claudeCode: {
          ...(update._meta?.claudeCode as object),
          parentToolUseId: parent,
        },
      };
    }
    if (tracker.apply(update as Parameters<typeof tracker.apply>[0])) {
      const routed = await runtime.route({ sessionId: "root", update }, publish);
      if (routed) await publish(routed);
    }
  };
  const start = async (
    id: string,
    call?: string,
    extra?: { isBackgrounded?: boolean; launchTool?: string },
  ) =>
    runtime.taskStarted(
      {
        taskId: id,
        toolUseId: call,
        subagentType: "Explore",
        ...extra,
      },
      publish,
    );
  return { events, runtime, publish, route, start };
}

for (const tool of ["Agent", "Task"]) {
  for (const [input, mode] of [
    [{ run_in_background: false }, "foreground"],
    [{ run_in_background: true }, "background"],
    [{}, "foreground"],
    [{ run_in_background: "true" }, "unknown"],
  ] as const) {
    const f = fixture();
    await f.route(renderer.toolCall({ id: "launch", name: tool, input }));
    await f.start("child", "launch");
    assert.equal(f.events.length, 1);
    assert.deepEqual(
      { ...f.events[0].update },
      {
        sessionUpdate: "subagent_spawned",
        subagentSessionId: "child",
        name: "Explore",
        task: "Delegated task",
        capabilities: {},
        launchMode: mode,
        launchTool: tool,
        launchToolCallId: "launch",
      },
    );
    await f.runtime.finishTask("child", "completed", f.publish);
    assert.equal(f.events.at(-1)?.update.sessionUpdate, "subagent_state_update");
    assert.equal(f.events.length, 2);
    console.log(`PASS: ${tool} ${JSON.stringify(input)} -> ${mode}; native completion retained`);
  }
}

for (const input of [{ run_in_background: true }, { run_in_background: false }, {}]) {
  const f = fixture();
  const call = { id: "late", name: "Agent", input: {} };
  await f.route(renderer.toolCall(call, { inputComplete: false }));
  await f.start("child", "late");
  assert.equal(launch(f.events[0]).launchMode, "unknown");
  await f.route(renderer.partialRefinement(call, { description: "partial" }));
  assert.equal(f.events.length, 1, "partial input must not invent foreground");
  await f.route(renderer.refinement({ ...call, input }));
  const expected =
    "run_in_background" in input && input.run_in_background ? "background" : "foreground";
  assert.equal(f.events.at(-1)?.update.sessionUpdate, "subagent_launch_update");
  assert.equal(launch(f.events.at(-1)).launchMode, expected);
  const count = f.events.length;
  await f.route(renderer.refinement({ ...call, input }));
  assert.equal(f.events.length, count, "duplicate input must not repeat launch updates");
  await f.runtime.finishTask("child", "completed", f.publish);
  assert.equal(f.events.at(-1)?.update.sessionUpdate, "subagent_state_update");
  console.log(`PASS: late complete ${JSON.stringify(input)} -> ${expected}; partial stays unknown`);
}

{
  const f = fixture();
  await f.route(
    renderer.toolCall({ id: "outer-call", name: "Agent", input: { run_in_background: true } }),
  );
  await f.start("outer", "outer-call");
  // SDK task_started may beat the nested tool input.
  await f.start("inner", "inner-call");
  assert.equal(f.events.length, 1);
  await f.route(renderer.toolCall({ id: "inner-call", name: "Task", input: {} }), "outer-call");
  const inner = f.events.at(-1)!;
  assert.equal(inner.sessionId, "outer");
  assert.equal(launch(inner).launchMode, "foreground");
  assert.equal(launch(inner).launchTool, "Task");
  await f.runtime.finishTask("inner", "completed", f.publish);
  await f.runtime.finishTask("outer", "completed", f.publish);
  assert.equal(
    f.events.filter((e) => e.update.sessionUpdate === "subagent_state_update").length,
    2,
  );
  console.log("PASS: nested child retains immediate parent and independent launch mode/lifecycle");
}

{
  const f = fixture();
  await f.start("unattributed");
  assert.equal(launch(f.events[0]).launchMode, "unknown");
  assert.equal(launch(f.events[0]).launchTool, undefined);
  const restored = fixture(true);
  await restored.runtime.taskResumed("restored", restored.publish);
  assert.equal(restored.events[0].update.sessionUpdate, "subagent_spawned");
  assert.equal(launch(restored.events[0]).launchMode, "unknown");
  assert.equal(launch(restored.events[0]).launchTool, undefined);
  console.log("PASS: unknown and restored launches remain unknown without original input");
}

{
  const f = fixture();
  const call = { id: "launch", name: "Agent", input: { run_in_background: true } };
  await f.route(renderer.toolCall(call));
  await f.start("child", "launch");
  await f.runtime.finishTask("child", "completed", f.publish);
  const count = f.events.length;
  await f.route({
    sessionUpdate: "tool_call_update",
    toolCallId: "launch",
    status: "completed",
    _meta: { claudeCode: { toolName: "Agent" } },
  });
  assert.equal(f.events.length, count, "late result must not erase known launch facts");
  await f.runtime.taskResumed("child", f.publish);
  assert.equal(f.events.at(-1)?.update.sessionUpdate, "subagent_spawned");
  assert.equal(launch(f.events.at(-1)).launchMode, "unknown");
  await f.route({
    sessionUpdate: "tool_call_update",
    toolCallId: "launch",
    status: "completed",
    _meta: { claudeCode: { toolName: "Agent", toolResponse: { late: true } } },
  });
  assert.equal(launch(f.events.at(-1)).launchMode, "unknown");
  console.log("PASS: late terminal result preserves mode; resumed generation does not inherit it");
}

{
  const f = fixture();
  const call = { id: "launch", name: "Task", input: {} };
  await f.route(renderer.toolCall(call, { inputComplete: false }));
  await f.start("child", "launch");
  await f.runtime.finishTask("child", "completed", f.publish);
  await f.route(renderer.refinement(call));
  assert.equal(f.events.at(-1)?.update.sessionUpdate, "subagent_launch_update");
  assert.equal(launch(f.events.at(-1)).launchMode, "foreground");
  assert.equal(f.events.filter((e) => e.update.sessionUpdate === "subagent_spawned").length, 1);
  assert.equal(
    f.events.filter((e) => e.update.sessionUpdate === "subagent_state_update").length,
    1,
  );
  console.log("PASS: late input enriches a finished child without reopening it");
}

const { replayedLaunch } = await import("./native-launch.js");
for (const [input, mode] of [
  [undefined, "unknown"],
  [{}, "foreground"],
  [{ run_in_background: true }, "background"],
] as const) {
  assert.deepEqual(replayedLaunch("Task", "persisted", input), {
    launchMode: mode,
    launchTool: "Task",
    launchToolCallId: "persisted",
  });
}
console.log("PASS: replay uses persisted launch input and keeps missing input unknown");

{
  const f = fixture();
  await f.route(
    renderer.toolCall({ id: "original", name: "Agent", input: { run_in_background: true } }),
  );
  await f.start("child", "original");
  await f.runtime.finishTask("child", "completed", f.publish);
  await f.route({
    sessionUpdate: "tool_call_update",
    toolCallId: "original",
    status: "completed",
    _meta: { claudeCode: { toolName: "Agent" } },
  });
  await f.start("child", "original", { isBackgrounded: true });
  assert.equal(launch(f.events.at(-1)).launchMode, "unknown");
  assert.equal(launch(f.events.at(-1)).launchTool, undefined);
  assert.equal(launch(f.events.at(-1)).launchToolCallId, undefined);
  console.log(
    "PASS: task_started with a reused launch ID does not inherit original launch facts or SDK backgrounded flag",
  );
}

// SDK task_started.is_backgrounded is authoritative for non-resumed generations.
{
  const fBg = fixture();
  await fBg.route(renderer.toolCall({ id: "sdk-bg", name: "Agent", input: {} }));
  await fBg.start("child", "sdk-bg", { isBackgrounded: true });
  assert.equal(launch(fBg.events[0]).launchMode, "background");
  assert.equal(launch(fBg.events[0]).launchTool, "Agent");

  const fFg = fixture();
  await fFg.route(renderer.toolCall({ id: "sdk-fg", name: "Agent", input: {} }));
  await fFg.start("child", "sdk-fg", { isBackgrounded: false });
  assert.equal(launch(fFg.events[0]).launchMode, "foreground");

  // Disagreement rule: SDK is_backgrounded wins over tool input.
  const fDisagree = fixture();
  await fDisagree.route(
    renderer.toolCall({ id: "sdk-wins", name: "Task", input: { run_in_background: true } }),
  );
  await fDisagree.start("child", "sdk-wins", { isBackgrounded: false });
  assert.equal(launch(fDisagree.events[0]).launchMode, "foreground");

  // SDK is_backgrounded with partial/late input emits authoritative mode at spawn
  // and is not overwritten by late complete input.
  const fLate = fixture();
  const lateCall = { id: "sdk-late", name: "Agent", input: {} };
  await fLate.route(renderer.toolCall(lateCall, { inputComplete: false }));
  await fLate.start("child", "sdk-late", { isBackgrounded: true });
  assert.equal(launch(fLate.events[0]).launchMode, "background");
  await fLate.route(renderer.refinement({ ...lateCall, input: {} }));
  assert.equal(fLate.events.length, 1, "late input must not override authoritative SDK launchMode");

  // SDK task_started before tool_call: late tool_call adds launchTool while keeping SDK mode.
  const fLateTool = fixture();
  await fLateTool.start("child", "sdk-before-tool", { isBackgrounded: true });
  await fLateTool.route(renderer.toolCall({ id: "sdk-before-tool", name: "Task", input: {} }));
  const spawned = fLateTool.events.find((e) => e.update.sessionUpdate === "subagent_spawned");
  assert.equal(launch(spawned).launchMode, "background");
  assert.equal(launch(spawned).launchTool, "Task");

  // toolUseCache fallback path: task.launchTool populates launchTool without any routed tool_call.
  const fCacheTool = fixture();
  await fCacheTool.start("child", undefined, { isBackgrounded: true, launchTool: "Agent" });
  assert.equal(fCacheTool.events.length, 1);
  assert.equal(launch(fCacheTool.events[0]).launchMode, "background");
  assert.equal(launch(fCacheTool.events[0]).launchTool, "Agent");
  console.log("PASS: SDK is_backgrounded is authoritative over empty, conflicting, and late input");
}

// Capability advertisement in initialize response and saved-history replay wiring.
{
  const replayed: AcpSessionNotification[] = [];
  const agent = new ClaudeAcpAgent(
    {
      sessionUpdate: async (update: AcpSessionNotification) => {
        replayed.push(update);
      },
    } as unknown as ConstructorParameters<typeof ClaudeAcpAgent>[0],
    { log() {}, error() {} },
  );

  const plainInit = await agent.initialize({ protocolVersion: 1, clientCapabilities: {} });
  const plainMeta = (plainInit._meta ?? {}) as { jetbrains?: unknown };
  assert.equal(plainMeta.jetbrains, undefined);

  const airInit = await agent.initialize({
    protocolVersion: 1,
    clientCapabilities: {
      _meta: {
        jetbrains: {
          air: { version: 1, capabilities: ["nativeSubagentSessions"] },
        },
      },
    },
  });
  const airCaps =
    (airInit._meta as { jetbrains?: { air?: { capabilities?: string[] } } } | undefined)?.jetbrains
      ?.air?.capabilities ?? [];
  assert(
    airCaps.includes(NATIVE_SUBAGENT_LAUNCH_MODE_CAPABILITY),
    `expected ${NATIVE_SUBAGENT_LAUNCH_MODE_CAPABILITY} in AIR capabilities: ${JSON.stringify(airCaps)}`,
  );
  console.log("PASS: initialize advertises nativeSubagentLaunchMode for AIR clients only");

  const history = [
    {
      type: "assistant",
      uuid: "root-launches",
      session_id: "s-replay",
      message: {
        id: "msg-root",
        role: "assistant",
        type: "message",
        content: [
          {
            type: "tool_use",
            id: "replay-bg",
            name: "Agent",
            input: { run_in_background: true, prompt: "Inspect logs" },
          },
          {
            type: "tool_use",
            id: "replay-no-input",
            name: "Task",
          },
        ],
      },
    },
    {
      type: "assistant",
      uuid: "child-bg-msg",
      session_id: "s-replay",
      parent_tool_use_id: "replay-bg",
      message: {
        id: "msg-child-bg",
        role: "assistant",
        type: "message",
        content: [{ type: "text", text: "bg progress" }],
      },
    },
    {
      type: "assistant",
      uuid: "child-no-input-msg",
      session_id: "s-replay",
      parent_tool_use_id: "replay-no-input",
      message: {
        id: "msg-child-no-input",
        role: "assistant",
        type: "message",
        content: [{ type: "text", text: "no-input progress" }],
      },
    },
    {
      type: "assistant",
      uuid: "child-orphan-msg",
      session_id: "s-replay",
      parent_tool_use_id: "replay-orphan",
      message: {
        id: "msg-child-orphan",
        role: "assistant",
        type: "message",
        content: [{ type: "text", text: "orphan progress" }],
      },
    },
  ];
  await (
    agent as unknown as {
      replaySessionHistory(sessionId: string, messages: unknown[], pending: unknown): Promise<void>;
    }
  ).replaySessionHistory("s-replay", history, {
    state: { cwd: "/tmp", taskState: new Map(), messageIdToUuid: new Map() },
    stopped: false,
  });

  const spawns = replayed
    .map((e) => e.update)
    .filter(
      (u): u is Extract<AcpSessionNotification["update"], { sessionUpdate: "subagent_spawned" }> =>
        u.sessionUpdate === "subagent_spawned",
    );
  const bgSpawn = spawns.find((u) => u.subagentSessionId === "s-replay:replay-subagent:replay-bg");
  assert(bgSpawn, "expected replayed subagent_spawned for replay-bg");
  assert.equal(bgSpawn.launchMode, "background");
  assert.equal(bgSpawn.launchTool, "Agent");
  assert.equal(bgSpawn.launchToolCallId, "replay-bg");

  const noInputSpawn = spawns.find(
    (u) => u.subagentSessionId === "s-replay:replay-subagent:replay-no-input",
  );
  assert(noInputSpawn, "expected replayed subagent_spawned for replay-no-input");
  assert.equal(noInputSpawn.launchMode, "unknown");
  assert.equal(noInputSpawn.launchTool, "Task");
  assert.equal(noInputSpawn.launchToolCallId, "replay-no-input");

  const orphanSpawn = spawns.find(
    (u) => u.subagentSessionId === "s-replay:replay-subagent:replay-orphan",
  );
  assert(orphanSpawn, "expected replayed subagent_spawned for replay-orphan");
  assert.equal(orphanSpawn.launchMode, "unknown");
  assert.equal(orphanSpawn.launchTool, undefined);
  assert.equal(orphanSpawn.launchToolCallId, undefined);
  console.log(
    "PASS: replaySessionHistory emits persisted launch metadata and keeps missing input unknown",
  );
}

const recordings: unknown[] = [];

// Background launch completion must not finish the native child. The SDK can
// report terminal state before its notification supplies authoritative usage.
for (const mode of [true, false]) {
  for (const status of ["completed", "failed", "stopped"]) {
    const f = fixture();
    await f.route(
      renderer.toolCall({ id: "launch", name: "Agent", input: { run_in_background: mode } }),
    );
    await f.start("child", "launch", { isBackgrounded: mode });
    await f.route({ sessionUpdate: "tool_call_update", toolCallId: "launch", status: "completed" });
    assert.equal(
      f.events.filter((e) => e.update.sessionUpdate === "subagent_state_update").length,
      0,
    );
    await f.runtime.finishTask("child", status, f.publish, "launch");
    const notification = {
      type: "system",
      subtype: "task_notification",
      task_id: "child",
      tool_use_id: "launch",
      status,
      usage: { duration_ms: 12345, total_tokens: 42 },
    };
    await f.runtime.finishTask(
      notification.task_id,
      notification.status,
      f.publish,
      notification.tool_use_id,
      taskNotificationDuration(notification),
    );
    const end = f.events.at(-1)?.update;
    assert(end?.sessionUpdate === "subagent_state_update");
    assert.equal(end.state, status === "stopped" ? "cancelled" : status);
    assert.equal(end.durationMs, 12345);
    recordings.push({ mode, status, events: f.events });
  }
}

for (const duration of [0, 12345, -1, NaN, Infinity]) {
  const f = fixture();
  await f.route(renderer.toolCall({ id: "launch", name: "Agent", input: {} }));
  await f.start("child", "launch");
  await f.runtime.finishTask("child", "completed", f.publish, "launch", { foreground: true });
  await f.runtime.finishTask("child", "completed", f.publish, "launch", { durationMs: duration });
  await f.runtime.finishAll("disconnected", f.publish);
  const end = f.events.at(-1)?.update;
  assert(end?.sessionUpdate === "subagent_state_update");
  assert.equal(end.state, "completed");
  assert.equal(
    end.durationMs,
    Number.isSafeInteger(duration) && duration >= 0 ? duration : undefined,
  );
}
console.log(
  "PASS: foreground held completion retains late duration; invalid durations remain absent",
);

assert.deepEqual(taskNotificationDuration({}), { durationMs: undefined });
assert.deepEqual(
  recordings,
  readFileSync(process.argv[2], "utf8")
    .trim()
    .split("\n")
    .map((line) => JSON.parse(line)),
);
console.log("PASS: SDK duration mapping and emitted lifecycle sequences match reducer fixture");

{
  const f = fixture();
  await f.route(renderer.toolCall({ id: "launch-a", name: "Agent", input: {} }));
  await f.start("child", "launch-a");
  const original = launch(f.events.at(-1)).subagentSessionId;
  await f.runtime.finishTask("child", "completed", f.publish, "launch-a");
  await f.route(renderer.toolCall({ id: "launch-b", name: "Agent", input: {} }));
  await f.start("child", "launch-b");
  const resumed = launch(f.events.at(-1)).subagentSessionId;
  assert.notEqual(original, resumed);
  const count = f.events.length;
  // Older SDK frames omit run_id, so the launch identity must select the generation.
  await f.runtime.finishTask("child", "failed", f.publish, "launch-a", { durationMs: 12345 });
  assert.deepEqual(f.events.slice(count), [
    {
      sessionId: "root",
      update: {
        sessionUpdate: "subagent_state_update",
        subagentSessionId: original,
        state: "completed",
        durationMs: 12345,
      },
    },
  ]);
  await f.runtime.finishTask("child", "completed", f.publish, "launch-b");
  const finished = f.events.at(-1)?.update;
  assert(finished?.sessionUpdate === "subagent_state_update");
  assert.equal(finished.subagentSessionId, resumed);
  console.log("PASS: late launch A completion enriches A while resumed launch B stays running");
}
