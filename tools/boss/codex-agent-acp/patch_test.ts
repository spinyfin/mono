// Compiled against the same patched source as the shipped adapter.
import assert from "node:assert/strict";
import "./steering_test.js";
import "./cancellation_test.js";
import { dirname, join } from "node:path";
import { existsSync } from "node:fs";
import { CodexSubagentEventRouter } from "./subagents/CodexSubagentEventRouter.js";
import { CodexEventHandler, SessionFailureIds } from "./CodexEventHandler.js";
import { CodexSessionCompactions } from "./CodexSessionCompactions.js";
import { ACPSessionConnection } from "./ACPSessionConnection.js";
import { AppServerUnavailableError } from "./app-server-recovery/AppServerExit.js";
import { CodexAcpServer } from "./CodexAcpServer.js";
import { resolveCodexExecutable } from "./CodexJsonRpcConnection.js";

// Exercise the production cleanup and notification path with real native routers.
for (const outcome of ["completed", "cancelled", "failed", "disconnected"] as const) {
  const updates: Array<{
    sessionId: string;
    update: { sessionUpdate: string; state?: string; content?: { text: string } };
  }> = [];
  const connection = {
    notify: async (_method: unknown, params: unknown) => {
      updates.push(params as never);
    },
  };
  const session = new ACPSessionConnection(connection as never, "root");
  const router = new CodexSubagentEventRouter(
    "root",
    true,
    session,
    () => {},
    () => null,
  );
  const compactions = new CodexSessionCompactions();
  const sessionState = {
    sessionId: "root",
    currentTurnId: null,
    clientCapabilities: {},
    compactions,
    asyncTasks: { handleNotification: async () => {}, reconcile: async () => {} },
  } as any;
  const handler = new CodexEventHandler(
    connection as never,
    sessionState,
    true,
    new SessionFailureIds("test"),
    router,
    false,
    true,
    false,
  );
  await router.handle({
    method: "item/started",
    params: {
      threadId: "root",
      turnId: "turn",
      item: {
        type: "subAgentActivity",
        id: "spawn",
        agentThreadId: "child",
        agentPath: "root/child",
        model: null,
        kind: "started",
      },
    },
  } as never);
  // A second spawn is still waiting for its first activity notification.
  await router.handle({
    method: "item/completed",
    params: {
      threadId: "root",
      turnId: "turn",
      item: {
        type: "collabAgentToolCall",
        id: "pending-spawn",
        tool: "spawnAgent",
        status: "completed",
        receiverThreadIds: ["pending"],
        agentsStates: {},
        prompt: "delegated",
      },
    },
  } as never);
  compactions.start("root", "turn", "compaction");
  compactions.start("child", "child-turn", "child-compaction");
  const started = Date.now();
  await handler.waitForNativeSubagents(new AbortController().signal);
  assert.ok(Date.now() - started < 1000, "background children must not hold the prompt open");
  if (outcome === "disconnected") await router.finishOutstanding(outcome);
  else await handler.finishPromptSubagents(outcome);
  const terminal = () =>
    updates.filter((event) => event.update.sessionUpdate === "subagent_state_update");
  if (outcome === "completed") {
    assert.equal(terminal().length, 0, "successful prompt cleanup must not terminate children");
    assert.equal(router.hasOutstanding(), true);
    assert.deepEqual(
      compactions.finishOutstanding("failed", "root"),
      [],
      "prompt cleanup must finish compactions",
    );
    assert.equal(
      compactions.complete("child", "child-turn", "child-compaction")?.status,
      "completed",
    );
    await handler.handleSessionScopedNotification({
      method: "error",
      params: {
        threadId: "child",
        turnId: "child-turn",
        willRetry: false,
        error: { message: "child failed", codexErrorInfo: null, additionalDetails: null },
      },
    } as never);
    assert.equal(
      sessionState.sessionFailure,
      undefined,
      "late child errors must not become root failures",
    );
    assert.ok(
      updates.some(
        (event) =>
          event.sessionId === "child" && JSON.stringify(event.update).includes("child failed"),
      ),
      "late child errors must still reach the child session",
    );
    await handler.handleNotification({
      method: "item/agentMessage/delta",
      params: {
        threadId: "child",
        turnId: "child-turn",
        itemId: "message",
        delta: "still working",
      },
    } as never);
    assert.ok(
      updates.some(
        (event) => event.sessionId === "child" && event.update.content?.text === "still working",
      ),
    );
    await router.handle({
      method: "item/started",
      params: {
        threadId: "root",
        turnId: "turn",
        item: {
          type: "subAgentActivity",
          id: "late-spawn",
          agentThreadId: "pending",
          agentPath: "root/pending",
          model: null,
          kind: "started",
        },
      },
    } as never);
    assert.ok(router.childSessionIds().includes("pending"), "pending spawns survive cleanup");
    await handler.handleNotification({
      method: "turn/completed",
      params: {
        threadId: "child",
        turn: { id: "child-turn", status: "completed" },
      },
    } as never);
    assert.equal(terminal()[0].update.state, "completed");
  } else {
    assert.equal(router.hasOutstanding(), false);
    assert.equal(terminal()[0].update.state, outcome);
    assert.equal(router.shouldIgnore({ params: { threadId: "child" } } as never), true);
    assert.equal(router.shouldIgnore({ params: { threadId: "pending" } } as never), true);
  }
}

// Mock the app-server boundary; run the real server prompt and crash callbacks.
for (const command of ["/status", "/compact", "crash", "idle-crash"]) {
  const updates: any[] = [];
  const connection = {
    notify: async (_method: unknown, params: unknown) => {
      updates.push(params);
    },
  };
  let notify: (event: any) => Promise<void> = async () => {};
  const client = {
    appServerClient: {},
    subscribeToSessionEvents: async (_id: string, callback: typeof notify) => {
      notify = callback;
    },
    waitForSessionNotifications: async () => {},
  };
  // Private hooks are accessed only to install fake transport responses and drive a process exit.
  const server: any = new CodexAcpServer(connection as never, client as never);
  const session = {
    sessionId: "root",
    cwd: "/tmp",
    additionalDirectories: [],
    clientCapabilities: {},
    currentTurnId: null,
    codexReportedRunningTurnId: null,
    currentModelId: "test",
    lastTokenUsage: null,
    totalTokenUsage: null,
    promptTokenUsage: null,
    rateLimits: null,
    compactions: new CodexSessionCompactions(),
    asyncTasks: {
      handleNotification: async () => {},
      reconcile: async () => {},
      finishAll: async () => {},
    },
  } as any;
  const router = new CodexSubagentEventRouter(
    "root",
    true,
    new ACPSessionConnection(server.connection, "root"),
    () => {},
    () => null,
  );
  session.subagents = router;
  server.sessions.set("root", session);
  await router.handle({
    method: "item/started",
    params: {
      threadId: "root",
      turnId: "turn",
      item: {
        type: "subAgentActivity",
        id: "spawn",
        agentThreadId: "child",
        agentPath: "root/child",
        model: null,
        kind: "started",
      },
    },
  } as never);
  const crash = () => {
    // Use the host callback installed by createRecovery, with a transport-free supervisor.
    server.codexProcessState = {
      supervisor: { generation: 0, onExit: () => {}, onDeath: () => {} },
    };
    server.recovery = server.createRecovery();
    server.recovery.host.crashed();
  };
  const openChildTool = async () => {
    await server.connection.notify("session/update", {
      sessionId: "child",
      update: {
        sessionUpdate: "tool_call",
        toolCallId: "open-child-tool",
        title: "Working",
        status: "in_progress",
      },
    });
  };
  server.availableCommands.tryHandleCommand = async () => {
    if (command === "crash") {
      await openChildTool();
      crash();
      assert.equal(
        session.subagents,
        router,
        "active prompt retains its native router for loss cleanup",
      );
      throw new AppServerUnavailableError("simulated app-server exit", {
        exitCode: 1,
        signal: null,
        restartable: true,
      });
    }
    return command === "/compact"
      ? {
          handled: true,
          turnCompleted: { threadId: "root", turn: { id: "compact-turn", status: "completed" } },
        }
      : { handled: true };
  };
  if (command === "idle-crash") {
    await openChildTool();
    crash();
    await session.subagentTransition;
  } else if (command === "crash") {
    await assert.rejects(
      server.prompt({ sessionId: "root", prompt: [{ type: "text", text: command }] }),
      /simulated app-server exit/,
    );
  } else {
    const response = await server.prompt({
      sessionId: "root",
      prompt: [{ type: "text", text: command }],
    });
    assert.equal(response.stopReason, "end_turn");
    assert.equal(router.hasOutstanding(), true, `${command} preserves background children`);
    await notify({
      method: "item/agentMessage/delta",
      params: {
        threadId: "child",
        turnId: "child-turn",
        itemId: "message",
        delta: "after command",
      },
    });
    assert.ok(
      updates.some(
        (event) => event.sessionId === "child" && event.update.content?.text === "after command",
      ),
    );
  }
  if (command.endsWith("crash")) {
    const failed = updates.findIndex(
      (event) =>
        event.sessionId === "child" &&
        event.update.toolCallId === "open-child-tool" &&
        event.update.status === "failed",
    );
    const ended = updates.findIndex(
      (event) => event.update.sessionUpdate === "subagent_state_update",
    );
    assert.ok(failed >= 0 && ended > failed, "child tools fail before child sessions finish");
    assert.equal(updates[ended].update.state, command === "crash" ? "failed" : "disconnected");
  }
}

const override = "/tmp/codex-from-env";
assert.equal(resolveCodexExecutable(override), override);

const sibling = join(dirname(process.execPath), "codex-cli");
assert.equal(existsSync(sibling), true, `expected sibling CLI at ${sibling}`);
assert.equal(resolveCodexExecutable(""), sibling);
assert.equal(resolveCodexExecutable(), sibling);
console.log(
  "PASS: background child cleanup, late updates, terminal states; CODEX_PATH override and sibling lookup",
);

// Supported native starts are asynchronous; waits are ordinary tool activity,
// not a new launch mode. Missing/unsupported activity facts stay unknown.
for (const source of ["started", "pending-spawn", "unsupported", "missing"] as const) {
  const updates: any[] = [];
  const connection = {
    notify: async (_method: unknown, params: unknown) => {
      updates.push(params);
    },
  };
  const router = new CodexSubagentEventRouter(
    "root",
    true,
    new ACPSessionConnection(connection as never, "root"),
    () => {},
    () => null,
  );
  const collab = (tool: string, states: Record<string, unknown> = {}) => ({
    method: "item/completed",
    params: {
      threadId: "root",
      turnId: "turn",
      item: {
        type: "collabAgentToolCall",
        id: tool,
        tool,
        status: "completed",
        senderThreadId: "root",
        receiverThreadIds: ["child"],
        agentsStates: states,
      },
    },
  });
  if (source === "pending-spawn") await router.handle(collab("spawnAgent") as never);
  await router.handle({
    method: "item/started",
    params: {
      threadId: "root",
      turnId: "turn",
      item: {
        type: "subAgentActivity",
        id: "activity",
        agentThreadId: "child",
        agentPath: "root/child",
        model: null,
        ...(source === "missing" ? {} : { kind: source === "started" ? "started" : "future" }),
      },
    },
  } as never);
  const spawn = updates.find((event) => event.update.sessionUpdate === "subagent_spawned");
  assert.equal(
    spawn.update.launchMode,
    source === "started" || source === "pending-spawn" ? "background" : undefined,
  );
  const beforeWait = updates.length;
  assert.equal(
    await router.handle(collab("wait") as never),
    false,
    "explicit waits keep their tool row",
  );
  assert.equal(updates.length, beforeWait, "waiting does not relabel a child launch");
  await router.handle({
    method: "turn/completed",
    params: {
      threadId: "child",
      turn: { id: "child-turn", status: "completed" },
    },
  } as never);
  await router.handle(collab("resumeAgent", { child: { status: "running" } }) as never);
  const resumed = updates
    .filter((event) => event.update.sessionUpdate === "subagent_spawned")
    .at(-1);
  assert.equal(resumed.update.subagentSessionId, "child:generation:2");
  assert.equal(resumed.update.launchMode, "background");
}

// A spawn that ended before materialization can still resume as an independent turn.
{
  const updates: any[] = [];
  const router = new CodexSubagentEventRouter(
    "root",
    true,
    new ACPSessionConnection(
      {
        notify: async (_method: unknown, params: unknown) => {
          updates.push(params);
        },
      } as never,
      "root",
    ),
    () => {},
    () => null,
  );
  await router.handle({
    method: "item/completed",
    params: {
      threadId: "root",
      turnId: "turn",
      item: {
        type: "collabAgentToolCall",
        id: "spawn",
        tool: "spawnAgent",
        status: "completed",
        senderThreadId: "root",
        receiverThreadIds: ["pending"],
        agentsStates: {},
      },
    },
  } as never);
  await router.handle({
    method: "turn/completed",
    params: {
      threadId: "pending",
      turn: { id: "first", status: "completed" },
    },
  } as never);
  await router.handle({
    method: "turn/started",
    params: { threadId: "pending", turn: { id: "second" } },
  } as never);
  assert.equal(updates[0].update.launchMode, "background");
  assert.equal(updates[0].update.subagentSessionId, "pending:generation:2");
}
console.log("PASS: native launch modes, explicit waits, missing metadata and resumed generations");

// The actual AIR initialize response enables the reducer's capability gate.
{
  const server: any = new CodexAcpServer(
    { notify: async () => {} } as never,
    { appServerClient: {} } as never,
  );
  server.capabilities.airClient = true;
  const capabilities = server.initializeExtensionsMeta(1).jetbrains.air.capabilities;
  assert.ok(capabilities.includes("nativeSubagentLaunchMode"));
  assert.ok(capabilities.includes("backgroundSubagents"));
}
