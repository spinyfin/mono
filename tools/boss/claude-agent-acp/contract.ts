// Compiled against the same patched source/dependencies as the shipped adapter.
import assert from "node:assert/strict";
import { NativeSubagentRuntime, type NativeSubagentSession } from "./native-subagents.js";
import type { AcpSessionNotification } from "./acp-subagents.js";
import { AcpToolCallRenderer } from "./tool-calls/renderer.js";
import { ToolCallFieldTracker } from "./tool-calls/field-tracker.js";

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
  const start = async (id: string, call?: string) =>
    runtime.taskStarted(
      {
        taskId: id,
        toolUseId: call,
        subagentType: "Explore",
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
  await f.start("child", "original");
  assert.equal(launch(f.events.at(-1)).launchMode, "unknown");
  assert.equal(launch(f.events.at(-1)).launchTool, undefined);
  assert.equal(launch(f.events.at(-1)).launchToolCallId, undefined);
  console.log("PASS: task_started with a reused launch ID does not inherit original launch facts");
}
