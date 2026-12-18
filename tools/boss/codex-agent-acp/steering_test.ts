// Drive the shipped steering implementation with a controlled app-server boundary.
import assert from "node:assert/strict";
import { CodexAcpServer } from "./CodexAcpServer.js";
import { CodexAcpClient } from "./CodexAcpClient.js";

const tick = () => new Promise<void>((resolve) => setImmediate(resolve));
const native: any[] = [];
const runtime = {
  turnSteer: async (params: any) => {
    native.push(params);
    return { turnId: params.expectedTurnId };
  },
};
const client = {
  appServerClient: {},
  steerTurn: (params: any) =>
    CodexAcpClient.prototype.steerTurn.call({ codexClient: runtime } as never, params),
  waitForSessionNotifications: async () => {},
};
const server: any = new CodexAcpServer({ notify: async () => {} } as never, client as never);
const session: any = {
  sessionId: "root",
  currentTurnId: "original",
  interruptTurnId: "original",
  supportedInputModalities: ["text"],
  clientCapabilities: {},
};
server.sessions.set("root", session);
server.runWithProcessCheck = (action: () => Promise<unknown>) => action();
server.prompt = () => {
  throw new Error("steering must never start a fallback turn");
};
const request = (text: string, turnId = "original") => ({
  sessionId: "root",
  prompt: [{ type: "text", text }],
  _meta: {
    steering: {
      idleBehavior: "promptRequired",
      expectedTurnId: turnId,
      acknowledgeInsertion: true,
    },
  },
});
const insertion = (input: any, turnId = "original") =>
  server.trackSteerLanding(session, {
    method: "item/started",
    params: {
      threadId: "root",
      turnId,
      item: {
        type: "userMessage",
        id: input.clientUserMessageId,
        clientId: input.clientUserMessageId,
        content: [],
      },
    },
  });

let acknowledged = false;
const first = server
  .executeOrQueueSteeringRequest(request("permissions?"))
  .then((result: unknown) => {
    acknowledged = true;
    return result;
  });
const second = server.executeOrQueueSteeringRequest(request("continue verification"));
await tick();
assert.equal(native.length, 1, "serialize input while the original tool is waiting");
assert.equal(
  native[0].expectedTurnId,
  "original",
  "native turn/steer uses the active turn identity",
);
assert.equal(acknowledged, false, "RPC acceptance alone is not an insertion acknowledgement");
await insertion(native[0], "different-turn");
await tick();
assert.equal(acknowledged, false, "a different turn cannot acknowledge this input");
await insertion(native[0]);
assert.deepEqual(await first, { outcome: "injected", turnId: "original" });
await tick();
assert.equal(native.length, 2);
assert.equal(session.currentTurnId, "original", "both inputs join the unfinished original turn");
await insertion(native[1]);
assert.deepEqual(await second, { outcome: "injected", turnId: "original" });

// Completion while a third input is waiting for insertion leaves it with the host.
const dropped = server.executeOrQueueSteeringRequest(request("another question"));
await tick();
await server.trackSteerLanding(session, {
  method: "turn/completed",
  params: { threadId: "root", turn: { id: "original", status: "completed" } },
});
session.currentTurnId = "next";
session.interruptTurnId = "next";
assert.deepEqual(await dropped, { outcome: "promptRequired", reason: "noRunningTurn" });
const before = native.length;
assert.deepEqual(await server.executeOrQueueSteeringRequest(request("stale")), {
  outcome: "promptRequired",
  reason: "noRunningTurn",
});
assert.equal(native.length, before, "turn rollover must not route stale input into the next turn");
session.currentTurnId = null;
assert.deepEqual(await server.executeOrQueueSteeringRequest(request("idle")), {
  outcome: "promptRequired",
  reason: "noRunningTurn",
});
console.log(
  "PASS: acknowledged steering during a controlled tool wait; FIFO, native turn identity, completion race, no fallback turn",
);
