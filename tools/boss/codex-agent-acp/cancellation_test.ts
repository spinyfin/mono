// Exercise shipped cancellation and native completion correlation without a login.
import assert from "node:assert/strict";
import { CodexAcpServer } from "./CodexAcpServer.js";
import { CodexAppServerClient } from "./CodexAppServerClient.js";
import { AppServerConnectionLostError } from "./app-server-recovery/ConnectionLoss.js";

const tick = () => new Promise<void>((resolve) => setImmediate(resolve));
for (const source of ["client", "request", "close", "native"]) {
  const interrupts: unknown[] = [];
  const server: any = new CodexAcpServer(
    { notify: async () => {} } as never,
    {
      appServerClient: {},
      turnInterrupt: async (target: unknown) => {
        interrupts.push(target);
      },
    } as never,
  );
  const session: any = {
    sessionId: "root",
    currentTurnId: "native-turn",
    interruptTurnId: "native-turn",
    currentModelId: "test",
    promptTokenUsage: null,
    totalTokenUsage: null,
    rateLimits: null,
  };
  server.sessions.set("root", session);
  server.runWithProcessCheck = (action: () => Promise<unknown>) => action();
  const active = server.trackActivePrompt("root", { kind: "prompt" });
  active.currentTurn = { threadId: "root", turnId: "native-turn", adopted: false };
  if (source === "client") {
    await server.cancel({ sessionId: "root" });
    assert.deepEqual(interrupts, [{ threadId: "root", turnId: "native-turn" }]);
  } else if (source === "request") {
    const request = new AbortController();
    const remove = server.observePromptRequestCancellation(request.signal, session, active);
    request.abort();
    await tick();
    remove();
    assert.deepEqual(interrupts, [{ threadId: "root", turnId: "native-turn" }]);
  } else if (source === "close") {
    active.requestClose();
    server.sessionIsClosing = () => true;
  }
  const result = server.cancelledPromptResponse(session, active);
  assert.equal(result.stopReason, "cancelled", "retain the actual terminal outcome");
  assert.deepEqual(result._meta.bossCancellation, {
    clientCancelRequested: source === "client",
    requestAborted: source === "request" || source === "close",
    sessionClosing: source === "close",
    turnId: "native-turn",
  });
  if (source === "native") assert.equal(interrupts.length, 0, "do not invent a Stop initiator");
}

// The real app-server client must wait for this turn, ignoring stale/root-child events.
let notify: (event: any) => void = () => {};
const disposed: (() => void)[] = [];
const client = new CodexAppServerClient({
  onUnhandledNotification: (callback: typeof notify) => {
    notify = callback;
  },
  onRequest: () => {},
  onDispose: (callback: () => void) => {
    disposed.push(callback);
  },
  onClose: () => {},
} as never);
const terminal = (threadId: string, id: string, status = "interrupted") => ({
  method: "turn/completed",
  params: { threadId, turn: { id, status, items: [] } },
});
let settled = false;
const completed = client.awaitTurnCompleted("root", "current").then((value) => {
  settled = true;
  return value;
});
notify(terminal("root", "old"));
notify(terminal("child", "current"));
await tick();
assert.equal(settled, false, "stale and child completions cannot end the current answer");
notify(terminal("root", "current"));
assert.equal((await completed).turn.status, "interrupted");
const lost = client.awaitTurnCompleted("root", "next");
const rejected = assert.rejects(lost, AppServerConnectionLostError);
for (const dispose of disposed) dispose();
await rejected;
console.log(
  "PASS: explicit Stop, request abort, close and native cancellation provenance; stale turns and transport loss",
);
