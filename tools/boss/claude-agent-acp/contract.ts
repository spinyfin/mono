// Compiled against the same patched source/dependencies as the shipped adapter.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { NativeSubagentRuntime, type NativeSubagentSession } from "./native-subagents.js";
import type { AcpSessionNotification } from "./acp-subagents.js";
import { NATIVE_SUBAGENT_LAUNCH_MODE_CAPABILITY } from "./native-launch.js";
import {
  contextLimitFromModelUsage,
  contextLimitFromUsageResponse,
  SESSION_CONTEXT_LIMIT_CAPABILITY,
} from "./context-window.js";
import { AcpToolCallRenderer } from "./tool-calls/renderer.js";
import { ToolCallFieldTracker } from "./tool-calls/field-tracker.js";
import { BossResultUsage, ClaudeAcpAgent, taskNotificationDuration } from "./v1/acp-agent.js";
import { makeLiveFixture } from "./session-fixture.js";

// Missing classes must not reset a cumulative baseline or manufacture zero spend.
{
  const usage = new BossResultUsage();
  assert.deepEqual(usage.increment({ opus: { inputTokens: 100, outputTokens: 10 } }), {
    opus: { inputTokens: 100, outputTokens: 10 },
  });
  assert.deepEqual(usage.increment({ opus: { outputTokens: 15 } }), { opus: { outputTokens: 5 } });
  assert.deepEqual(usage.increment({ opus: { inputTokens: 150, outputTokens: 20 } }), {
    opus: { inputTokens: 50, outputTokens: 5 },
  });
  assert.deepEqual(usage.increment({ opus: { inputTokens: 25, outputTokens: 10 } }), {
    opus: { inputTokens: 25, outputTokens: 10 },
  });
  assert.equal(usage.increment(undefined), undefined);
}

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
    [{}, "background"],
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
  assert.equal(f.events.length, 1, "partial input must not invent a mode");
  await f.route(renderer.refinement({ ...call, input }));
  const expected =
    "run_in_background" in input && !input.run_in_background ? "foreground" : "background";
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
  assert.equal(launch(inner).launchMode, "background");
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
  assert.equal(launch(restored.events[0]).launchMode, "background");
  assert.equal(launch(restored.events[0]).launchTool, undefined);
  console.log(
    "PASS: a launch without facts stays unknown; an agent resumed after a restart is background",
  );
}

{
  const f = fixture();
  const call = { id: "launch", name: "Agent", input: { run_in_background: false } };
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
  assert.equal(launch(f.events.at(-1)).launchMode, "background");
  await f.route({
    sessionUpdate: "tool_call_update",
    toolCallId: "launch",
    status: "completed",
    _meta: { claudeCode: { toolName: "Agent", toolResponse: { late: true } } },
  });
  assert.equal(launch(f.events.at(-1)).launchMode, "background");
  console.log("PASS: late terminal result preserves mode; a resumed generation is background");
}

{
  const f = fixture();
  const call = { id: "launch", name: "Task", input: {} };
  await f.route(renderer.toolCall(call, { inputComplete: false }));
  await f.start("child", "launch");
  await f.runtime.finishTask("child", "completed", f.publish);
  await f.route(renderer.refinement(call));
  assert.equal(f.events.at(-1)?.update.sessionUpdate, "subagent_launch_update");
  assert.equal(launch(f.events.at(-1)).launchMode, "background");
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
  [{}, "background"],
  [{ run_in_background: false }, "foreground"],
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
    renderer.toolCall({ id: "original", name: "Agent", input: { run_in_background: false } }),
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
  assert.equal(launch(f.events.at(-1)).launchMode, "background");
  assert.equal(launch(f.events.at(-1)).launchTool, undefined);
  assert.equal(launch(f.events.at(-1)).launchToolCallId, undefined);
  console.log(
    "PASS: task_started with a reused launch ID is background and does not inherit original launch facts",
  );
}

// Claude Code sends a resumed run's lifecycle under the SendMessage call, but its
// messages and tool calls under the Agent call that first launched the agent.
{
  const f = fixture();
  const bash = async (id: string, parent: string) => {
    const call = renderer.toolCall({ id, name: "Bash", input: { command: "true" } });
    await f.route(call, parent);
    const event = f.events.at(-1)!;
    assert.equal(event.update.sessionUpdate, "tool_call");
    return event.sessionId;
  };
  await f.route(
    renderer.toolCall({ id: "launch", name: "Agent", input: { run_in_background: false } }),
  );
  await f.start("child", "launch", { isBackgrounded: false });
  assert.equal(launch(f.events[0]).launchMode, "foreground");
  assert.equal(await bash("first-run", "launch"), "child");
  await f.runtime.finishTask("child", "completed", f.publish, "launch", { foreground: true });

  for (const generation of [2, 3]) {
    const resume = `resume-${generation}`;
    const session = `child:generation:${generation}`;
    await f.start("child", resume, { launchTool: "SendMessage" });
    const spawned = launch(f.events.at(-1));
    assert.equal(spawned.subagentSessionId, session);
    assert.equal(spawned.launchMode, "background", "a resume needs no flag to be background");
    assert.equal(await bash(`run-${generation}`, "launch"), session);

    // A child that the resumed run launches belongs to that run.
    const nested = `nested-${generation}`;
    await f.route(renderer.toolCall({ id: nested, name: "Agent", input: {} }), "launch");
    await f.start(nested, nested);
    assert.equal(f.events.at(-1)?.sessionId, session);
    await f.runtime.finishTask(nested, "completed", f.publish, nested, { foreground: true });

    await f.runtime.finishTask("child", "completed", f.publish, resume, { foreground: true });
    const ended = f.events.at(-1)!.update;
    assert.equal(ended.sessionUpdate, "subagent_state_update");
    assert.equal(ended.subagentSessionId, session);
  }
  console.log("PASS: output of every resumed run reaches that run's own generation");
}

{
  // Output that arrives while a resumed generation is being announced waits for it.
  const f = fixture();
  await f.route(renderer.toolCall({ id: "launch", name: "Agent", input: {} }));
  await f.start("child", "launch");
  await f.runtime.finishTask("child", "completed", f.publish, "launch", { foreground: true });
  // The adapter delivers a buffered update by routing it again.
  const starting = f.runtime.taskStarted(
    { taskId: "child", toolUseId: "resume", subagentType: "Explore" },
    (event) => f.route(event.update),
  );
  await f.route(
    renderer.toolCall({ id: "early", name: "Bash", input: { command: "true" } }),
    "launch",
  );
  await starting;
  const early = f.events.filter((event) => event.update.sessionUpdate === "tool_call");
  assert.deepEqual(
    early.map((event) => event.sessionId),
    ["child:generation:2"],
  );
  console.log("PASS: output that beats a resumed generation's announcement is delivered once");
}

{
  // An agent from before a restart, then resumed again in this process.
  const f = fixture(true);
  await f.runtime.taskResumed("restored", f.publish);
  const first = launch(f.events.at(-1)).subagentSessionId;
  await f.runtime.finishTask("restored", "completed", f.publish, "old-call", { foreground: true });
  await f.start("restored", "resume");
  const second = launch(f.events.at(-1));
  assert.notEqual(second.subagentSessionId, first);
  assert.equal(second.launchMode, "background");
  await f.route(
    renderer.toolCall({ id: "after", name: "Bash", input: { command: "true" } }),
    "old-call",
  );
  assert.equal(f.events.at(-1)?.update.sessionUpdate, "tool_call");
  assert.equal(f.events.at(-1)?.sessionId, second.subagentSessionId);
  console.log("PASS: a restored agent's second resume keeps its output and is background");
}

{
  const f = fixture();
  await f.route(
    renderer.toolCall({ id: "launch", name: "Agent", input: { run_in_background: false } }),
  );
  await f.start("child", "launch", { isBackgrounded: false });
  await f.runtime.taskBackgrounded("child");
  assert.equal(f.events.at(-1)?.update.sessionUpdate, "subagent_launch_update");
  assert.equal(launch(f.events.at(-1)).launchMode, "background");
  assert.equal(launch(f.events.at(-1)).launchTool, "Agent");
  const count = f.events.length;
  await f.runtime.taskBackgrounded("child");
  await f.runtime.taskBackgrounded("not-an-agent");
  assert.equal(f.events.length, count, "only a change of mode is published");
  console.log("PASS: an agent moved to the background is reported as background");
}

// SDK task_started.is_backgrounded is authoritative when present.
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
  assert(
    airCaps.includes(SESSION_CONTEXT_LIMIT_CAPABILITY),
    `expected ${SESSION_CONTEXT_LIMIT_CAPABILITY} in AIR capabilities: ${JSON.stringify(airCaps)}`,
  );
  console.log(
    "PASS: initialize advertises nativeSubagentLaunchMode and sessionContextLimit for AIR clients only",
  );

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
            id: "replay-omitted",
            name: "Agent",
            input: { prompt: "Build the app" },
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
      uuid: "child-omitted-msg",
      session_id: "s-replay",
      parent_tool_use_id: "replay-omitted",
      message: {
        id: "msg-child-omitted",
        role: "assistant",
        type: "message",
        content: [{ type: "text", text: "build progress" }],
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

  const omittedSpawn = spawns.find(
    (u) => u.subagentSessionId === "s-replay:replay-subagent:replay-omitted",
  );
  assert.equal(omittedSpawn?.launchMode, "background");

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

// Both CLI wire vocabularies must publish each event, without capability gates.
{
  const { forwardApiRetry, API_RETRY_META } = await import("./api-retry.js");
  const events: AcpSessionNotification[] = [];
  const publish = async (event: AcpSessionNotification) => {
    events.push(event);
  };
  const legacy = {
    type: "system",
    subtype: "api_error",
    error: { formatted: "Connection dropped (ECONNRESET)", isNetworkDown: false },
    retryInMs: 534,
    retryAttempt: 3,
    maxRetries: 10,
  };
  assert.equal(await forwardApiRetry("root", legacy, publish), true);
  assert.deepEqual(events[0], {
    sessionId: "root",
    update: {
      sessionUpdate: "agent_message_chunk",
      content: { type: "text", text: "\n\nRetrying (3/10): Connection dropped (ECONNRESET)\n\n" },
      _meta: {
        [API_RETRY_META]: {
          message: "Connection dropped (ECONNRESET)",
          retrying: true,
          attempt: 3,
          maxRetries: 10,
          retryDelayMs: 534,
        },
      },
    },
  });
  await forwardApiRetry("root", legacy, publish);
  assert.equal(events.length, 2, "even identical retries must be forwarded");
  await forwardApiRetry(
    "root",
    {
      type: "system",
      subtype: "api_retry",
      attempt: 1,
      max_retries: 2,
      retry_delay_ms: 0,
      error_status: 401,
      error: "authentication_failed",
    },
    publish,
  );
  const modern = events[2].update._meta?.[API_RETRY_META] as Record<string, unknown>;
  assert.equal(modern.attempt, 1);
  assert.equal(modern.maxRetries, 2);
  assert.equal(modern.retryDelayMs, 0);
  assert.equal(modern.retrying, true);
  assert.match(String(modern.message), /HTTP 401/);
  await forwardApiRetry(
    "root",
    {
      type: "system",
      subtype: "api_error",
      error: { formatted: "Retries exhausted" },
    },
    publish,
  );
  assert.deepEqual(events[3].update._meta?.[API_RETRY_META], {
    message: "Retries exhausted",
    retrying: false,
  });
  assert.equal(await forwardApiRetry("root", { type: "assistant" }, publish), false);
  assert.equal(events.length, 4);
  console.log(
    "PASS: API retries and errors emit standard session updates with structured metadata",
  );
}

// Check the patched production loop as well as the forwarding helper above.
{
  const patchedAgentSource = readFileSync(process.argv[2], "utf8");
  assert.match(patchedAgentSource, /import \{ forwardApiRetry \} from "\.\.\/api-retry\.js"/);
  assert.match(
    patchedAgentSource,
    /if \(reported\) await reported;\s*\/\/[^\n]*\n\s*if \(await forwardApiRetry\(\s*params\.sessionId, message,\s*\(notification\) => this\.client\.sessionUpdate\(notification\),\s*\)\) continue;\s*switch \(message\.type\)/,
    "the SDK loop must forward retries immediately after reporting, before filters and dispatch",
  );
  console.log("PASS: patched SDK message loop forwards API retries before filtering and dispatch");
}

// Session context limit extraction from runtime responses (never guessed constants).
{
  assert.deepEqual(
    contextLimitFromUsageResponse({
      autoCompactThreshold: 367_000,
      isAutoCompactEnabled: true,
      rawMaxTokens: 400_000,
    }),
    {
      size: 367_000,
      kind: "auto_compact",
      window: 400_000,
      authoritativeContextUsage: true,
    },
  );
  assert.deepEqual(
    contextLimitFromUsageResponse({
      autoCompactThreshold: 367_000,
      isAutoCompactEnabled: false,
      rawMaxTokens: 1_000_000,
    }),
    {
      size: 1_000_000,
      kind: "context_window",
      authoritativeContextUsage: true,
    },
  );
  assert.deepEqual(
    contextLimitFromUsageResponse({
      isAutoCompactEnabled: true,
      rawMaxTokens: 200_000,
    }),
    {
      size: 200_000,
      kind: "context_window",
      authoritativeContextUsage: true,
    },
  );
  assert.equal(contextLimitFromUsageResponse({ rawMaxTokens: 0 }), undefined);
  assert.equal(contextLimitFromUsageResponse({}), undefined);
  assert.deepEqual(contextLimitFromModelUsage(1_000_000), {
    size: 1_000_000,
    kind: "context_window",
    authoritativeContextUsage: false,
  });
  assert.equal(contextLimitFromModelUsage(0), undefined);
  console.log(
    "PASS: contextLimitFromUsageResponse and contextLimitFromModelUsage map runtime limits accurately",
  );
}

// End-to-end ClaudeAcpAgent session context limit wiring:
// - Unreported (size: 0, no _claude/contextLimit) before runtime reports a limit
// - Authoritative getContextUsage autoCompactThreshold preserved across result.modelUsage
// - Fallback result.modelUsage.contextWindow tagged context_window, then upgraded by late getContextUsage
// - Mid-session model switch clears stale limit and publishes new model's limit (or 0 on failure)
{
  async function runTurn(
    f: ReturnType<typeof makeLiveFixture>,
    opts: {
      model: string;
      usedInput: number;
      usedOutput: number;
      resultContextWindow: number;
      costUsd?: number;
    },
  ) {
    const promptPromise = f.agent.prompt({
      sessionId: "s1",
      prompt: [{ type: "text", text: "Hello" }],
    });
    const iter = f.input[Symbol.asyncIterator]();
    const sent = await Promise.race([
      iter.next(),
      promptPromise.then(
        () => {
          throw new Error("prompt settled before writing user input");
        },
        (err) => {
          throw err;
        },
      ),
    ]);
    assert(!sent.done);
    f.stream.push({
      type: "user",
      uuid: sent.value.uuid,
      session_id: "s1",
      parent_tool_use_id: null,
      message: sent.value.message,
      isReplay: true,
    });
    f.stream.push({
      type: "stream_event",
      uuid: `se-${sent.value.uuid}`,
      session_id: "s1",
      parent_tool_use_id: null,
      event: {
        type: "message_start",
        message: {
          id: `msg-${sent.value.uuid}`,
          model: opts.model,
          usage: {
            input_tokens: opts.usedInput,
            output_tokens: opts.usedOutput,
            cache_read_input_tokens: 0,
            cache_creation_input_tokens: 0,
          },
        },
      },
    });
    f.stream.push({
      type: "result",
      subtype: "success",
      uuid: `res-${sent.value.uuid}`,
      session_id: "s1",
      is_error: false,
      duration_ms: 10,
      duration_api_ms: 10,
      num_turns: 1,
      result: "ok",
      stop_reason: "end_turn",
      total_cost_usd: opts.costUsd ?? 0.05,
      usage: {
        input_tokens: opts.usedInput,
        output_tokens: opts.usedOutput,
        cache_read_input_tokens: 0,
        cache_creation_input_tokens: 0,
      },
      modelUsage:
        opts.resultContextWindow > 0
          ? {
              [`${opts.model}[1m]`]: {
                inputTokens: opts.usedInput,
                outputTokens: opts.usedOutput,
                cacheReadInputTokens: 0,
                cacheCreationInputTokens: 0,
                webSearchRequests: 0,
                costUSD: opts.costUsd ?? 0.05,
                contextWindow: opts.resultContextWindow,
                maxOutputTokens: 20_000,
              },
            }
          : {},
    });
    await promptPromise;
  }

  // Case A: Slow getContextUsage — unreported during stream, raw window fallback at result,
  // then upgraded to auto_compact once getContextUsage settles; subsequent result does NOT
  // overwrite 367k with 1M.
  {
    let resolveContextUsage!: (val: unknown) => void;
    let callCount = 0;
    const f = makeLiveFixture((opts) => {
      assert.deepEqual(opts, { detail: "summary" });
      callCount += 1;
      if (callCount === 1) {
        return new Promise((resolve) => {
          resolveContextUsage = resolve;
        });
      }
      return Promise.resolve({
        autoCompactThreshold: 367_000,
        isAutoCompactEnabled: true,
        rawMaxTokens: 400_000,
      });
    });
    await f.agent.initialize({
      protocolVersion: 1,
      clientCapabilities: {
        _meta: { jetbrains: { air: { version: 1, capabilities: ["nativeSubagentSessions"] } } },
      },
    });
    f.refreshInBackground();

    await runTurn(f, {
      model: "claude-opus-4-6",
      usedInput: 160_000,
      usedOutput: 1_000,
      resultContextWindow: 1_000_000,
      costUsd: 0.12,
    });

    const initialUpdates = f.usageUpdates();
    assert.equal(initialUpdates.length, 2);
    // Mid-stream before getContextUsage or result: size is 0 (never guessed 1M), no contextLimit meta.
    assert.equal(initialUpdates[0].used, 161_000);
    assert.equal(initialUpdates[0].size, 0);
    assert.equal(
      (initialUpdates[0]._meta as Record<string, unknown> | undefined)?.["_claude/contextLimit"],
      undefined,
    );
    // At result before getContextUsage settles: fallback raw contextWindow (1M) tagged context_window.
    assert.equal(initialUpdates[1].used, 161_000);
    assert.equal(initialUpdates[1].size, 1_000_000);
    assert.deepEqual(
      (initialUpdates[1]._meta as Record<string, unknown> | undefined)?.["_claude/contextLimit"],
      { kind: "context_window" },
    );

    // Once getContextUsage resolves with 367k, adapter immediately upgrades the client to auto_compact.
    resolveContextUsage({
      autoCompactThreshold: 367_000,
      isAutoCompactEnabled: true,
      rawMaxTokens: 400_000,
    });
    await new Promise((r) => setTimeout(r, 20));

    const afterUpgrade = f.usageUpdates();
    assert.equal(afterUpgrade.length, 3);
    assert.equal(afterUpgrade[2].used, 161_000);
    assert.equal(afterUpgrade[2].size, 367_000);
    assert.deepEqual(afterUpgrade[2].cost, { amount: 0.12, currency: "USD" });
    assert.deepEqual(
      (afterUpgrade[2]._meta as Record<string, unknown> | undefined)?.["_claude/contextLimit"],
      { kind: "auto_compact", window: 400_000 },
    );

    // Next turn's result carries modelUsage.contextWindow = 1M again — must NOT overwrite 367k!
    await runTurn(f, {
      model: "claude-opus-4-6",
      usedInput: 200_000,
      usedOutput: 2_000,
      resultContextWindow: 1_000_000,
      costUsd: 0.25,
    });
    await new Promise((r) => setTimeout(r, 20));
    const afterSecondTurn = f.usageUpdates();
    assert.equal(afterSecondTurn.at(-1)?.size, 367_000);
    assert.deepEqual(
      (afterSecondTurn.at(-1)?._meta as Record<string, unknown> | undefined)?.[
        "_claude/contextLimit"
      ],
      { kind: "auto_compact", window: 400_000 },
    );
    f.stream.end();
    console.log(
      "PASS: unreported before runtime answer, raw-window fallback at result, upgraded to 367k auto_compact and preserved across turns",
    );
  }

  // Case B: Mid-session model switch updates the limit from the runtime, and clears to 0 if runtime fails.
  {
    let mode: "opus" | "haiku" | "fail" = "opus";
    const f = makeLiveFixture(async () => {
      if (mode === "opus") {
        return {
          autoCompactThreshold: 367_000,
          isAutoCompactEnabled: true,
          rawMaxTokens: 400_000,
        };
      }
      if (mode === "haiku") {
        return {
          autoCompactThreshold: 167_000,
          isAutoCompactEnabled: true,
          rawMaxTokens: 200_000,
        };
      }
      throw new Error("control channel unavailable");
    });
    await f.agent.initialize({
      protocolVersion: 1,
      clientCapabilities: {
        _meta: { jetbrains: { air: { version: 1, capabilities: ["nativeSubagentSessions"] } } },
      },
    });
    f.refreshInBackground();
    await new Promise((r) => setTimeout(r, 20));

    await runTurn(f, {
      model: "claude-opus-4-6",
      usedInput: 150_000,
      usedOutput: 0,
      resultContextWindow: 1_000_000,
    });
    await new Promise((r) => setTimeout(r, 20));
    assert.equal(f.usageUpdates().at(-1)?.size, 367_000);

    // Switch to Haiku mid-session -> immediately publishes Haiku's 167k limit.
    mode = "haiku";
    await f.agent.setSessionConfigOption({
      sessionId: "s1",
      configId: "model",
      value: "claude-haiku-4-5",
    });
    await new Promise((r) => setTimeout(r, 20));
    assert.equal(f.usageUpdates().at(-1)?.size, 167_000);
    assert.deepEqual(
      (f.usageUpdates().at(-1)?._meta as Record<string, unknown> | undefined)?.[
        "_claude/contextLimit"
      ],
      { kind: "auto_compact", window: 200_000 },
    );

    // Switch back when getContextUsage fails -> clears stale 167k to 0 (never retains previous model's limit).
    mode = "fail";
    await f.agent.setSessionConfigOption({
      sessionId: "s1",
      configId: "model",
      value: "claude-opus-4-6",
    });
    await new Promise((r) => setTimeout(r, 20));
    assert.equal(f.usageUpdates().at(-1)?.size, 0);
    assert.equal(
      (f.usageUpdates().at(-1)?._meta as Record<string, unknown> | undefined)?.[
        "_claude/contextLimit"
      ],
      undefined,
    );
    f.stream.end();
    console.log(
      "PASS: mid-session model switch refreshes limit from runtime and clears stale limit on failure",
    );
  }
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
  readFileSync(process.argv[3], "utf8")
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

// Stale task_notification summaries must not label a later unrelated autonomous turn,
// while a notification whose own follow-up request follows an owed idle keeps its summary.
{
  const f = makeLiveFixture(async () => ({}));
  await f.agent.initialize({
    protocolVersion: 1,
    clientCapabilities: {
      _meta: {
        jetbrains: {
          air: { version: 1, capabilities: ["asyncTasks", "nativeSubagentSessions"] },
        },
      },
    },
  });
  const iter = f.input[Symbol.asyncIterator]();
  let serial = 0;
  const send = (message: Record<string, unknown>) =>
    f.sendSdk({ uuid: `nt-${++serial}`, session_id: "s1", ...message });
  const resultFrame = () => ({
    type: "result",
    subtype: "success",
    is_error: false,
    duration_ms: 1,
    duration_api_ms: 1,
    num_turns: 1,
    result: "ok",
    stop_reason: "end_turn",
    total_cost_usd: 0,
    usage: { input_tokens: 1, output_tokens: 1 },
    modelUsage: { "claude-opus-4-6": { inputTokens: 123, outputTokens: 45 } },
  });
  const runUserPrompt = async (text: string) => {
    const promptPromise = f.agent.prompt({
      sessionId: "s1",
      prompt: [{ type: "text", text }],
    });
    const sent = await iter.next();
    assert(!sent.done);
    await send({
      type: "user",
      uuid: sent.value.uuid,
      parent_tool_use_id: null,
      isReplay: true,
      message: sent.value.message,
    });
    await send({ type: "system", subtype: "session_state_changed", state: "running" });
    await send(resultFrame());
    await promptPromise;
  };
  const autonomousSpawns = () =>
    f.updates
      .map((e) => e.update)
      .filter(
        (
          u,
        ): u is Extract<
          AcpSessionNotification["update"],
          { sessionUpdate: "async_task_spawned" }
        > => u.sessionUpdate === "async_task_spawned" && u.taskType === "turn",
      );

  // Case 1: Transcript-only notification before a user prompt is discarded when the prompt activates.
  await runUserPrompt("first");
  const reportedUsage = () =>
    f.updates
      .map(
        (event) =>
          event.update._meta?.["dev.spinyfin.boss/modelUsage"] as
            | { resultId: string; models: Record<string, unknown> }
            | undefined,
      )
      .filter((usage) => usage !== undefined);
  assert.deepEqual(reportedUsage().at(-1)?.models, resultFrame().modelUsage);
  const noAssistantUsage = f.updates
    .map((e) => e.update)
    .find((u) => u._meta?.["dev.spinyfin.boss/modelUsage"] !== undefined);
  assert.equal(
    noAssistantUsage?._meta?.["dev.spinyfin.boss/contextKnown"],
    false,
    "a result without an assistant reports spend without inventing a context reading",
  );
  assert.equal(typeof reportedUsage().at(-1)?.resultId, "string");
  await send({
    type: "system",
    subtype: "task_notification",
    task_id: "bg-1",
    status: "completed",
    summary: "stale summary from transcript-only wake",
  });
  await send({ type: "system", subtype: "session_state_changed", state: "idle" });
  f.sessionRecord.contextUsedTokens = 321;
  await runUserPrompt("second");
  const preservedContext = f.usageUpdates().at(-1);
  assert.equal(
    preservedContext?.used,
    321,
    "a result without an assistant preserves the session's last known context",
  );
  assert.equal(preservedContext?._meta?.["dev.spinyfin.boss/contextKnown"], true);
  await send({ type: "system", subtype: "session_state_changed", state: "idle" });
  await send({ type: "system", subtype: "status", status: "requesting" });
  assert.equal(autonomousSpawns().length, 1);
  assert.equal(
    autonomousSpawns().at(-1)?.description,
    "Claude Code started a turn without a prompt.",
  );
  await send({
    ...resultFrame(),
    origin: { kind: "task-notification" },
    modelUsage: { "claude-opus-4-6": { inputTokens: 223, outputTokens: 75 } },
  });
  assert.equal(
    reportedUsage().length,
    3,
    "both prompt results and the autonomous result report usage",
  );
  assert.deepEqual(
    reportedUsage().at(-1)?.models,
    { "claude-opus-4-6": { inputTokens: 100, outputTokens: 30 } },
    "autonomous increments include spend without normalizing absent cache counters to zero",
  );
  await send({ type: "system", subtype: "session_state_changed", state: "idle" });

  // Case 2: Transcript-only notification followed by an un-owed idle is discarded when the cycle ends.
  await send({ type: "system", subtype: "session_state_changed", state: "running" });
  await send({
    type: "system",
    subtype: "task_notification",
    task_id: "bg-2",
    status: "completed",
    summary: "stale summary ended by idle",
  });
  await send({ type: "system", subtype: "session_state_changed", state: "idle" });
  await send({ type: "system", subtype: "status", status: "requesting" });
  assert.equal(autonomousSpawns().length, 2);
  assert.equal(
    autonomousSpawns().at(-1)?.description,
    "Claude Code started a turn without a prompt.",
  );
  await send({ ...resultFrame(), origin: { kind: "task-notification" } });
  await send({ type: "system", subtype: "session_state_changed", state: "idle" });

  // Case 3: Notification whose own follow-up request starts after an owed idle keeps its summary.
  await runUserPrompt("third");
  await send({
    type: "system",
    subtype: "task_notification",
    task_id: "bg-3",
    status: "completed",
    summary: "follow-up summary preserved across owed idle",
  });
  await send({ type: "system", subtype: "session_state_changed", state: "idle" });
  await send({ type: "system", subtype: "session_state_changed", state: "running" });
  await send({ type: "system", subtype: "status", status: "requesting" });
  assert.equal(autonomousSpawns().length, 3);
  assert.equal(
    autonomousSpawns().at(-1)?.description,
    "follow-up summary preserved across owed idle",
  );
  await send({ ...resultFrame(), origin: { kind: "task-notification" } });
  await send({ type: "system", subtype: "session_state_changed", state: "idle" });

  f.stream.end();
  console.log(
    "PASS: stale notification summaries are discarded across prompts and un-owed idles while follow-ups keep theirs",
  );
}

process.exit(0);
