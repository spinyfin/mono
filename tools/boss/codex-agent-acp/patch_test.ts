// Compiled against the same patched source as the shipped adapter.
import assert from "node:assert/strict";
import { dirname, join } from "node:path";
import { existsSync } from "node:fs";
import { CodexSubagentEventRouter } from "./subagents/CodexSubagentEventRouter.js";
import { CodexEventHandler, SessionFailureIds } from "./CodexEventHandler.js";
import { CodexSessionCompactions } from "./CodexSessionCompactions.js";
import { ACPSessionConnection } from "./ACPSessionConnection.js";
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
  const handler = new CodexEventHandler(
    connection as never,
    {
      sessionId: "root",
      clientCapabilities: {},
      compactions,
      asyncTasks: { handleNotification: async () => {}, reconcile: async () => {} },
    } as never,
    false,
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
        kind: "spawned",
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
      compactions.finishOutstanding("failed"),
      [],
      "prompt cleanup must finish compactions",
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
          kind: "spawned",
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

const override = "/tmp/codex-from-env";
assert.equal(resolveCodexExecutable(override), override);

const sibling = join(dirname(process.execPath), "codex-cli");
assert.equal(existsSync(sibling), true, `expected sibling CLI at ${sibling}`);
assert.equal(resolveCodexExecutable(""), sibling);
assert.equal(resolveCodexExecutable(), sibling);
console.log(
  "PASS: background child cleanup, late updates, terminal states; CODEX_PATH override and sibling lookup",
);
