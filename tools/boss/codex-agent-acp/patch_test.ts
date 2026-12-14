// Compiled against the same patched source as the shipped adapter.
import assert from "node:assert/strict";
import { dirname, join } from "node:path";
import { existsSync } from "node:fs";
import { CodexSubagentEventRouter } from "./subagents/CodexSubagentEventRouter.js";
import { resolveCodexExecutable } from "./CodexJsonRpcConnection.js";

const session = {
  update: async () => {},
};

const router = new CodexSubagentEventRouter(
  "root",
  true,
  session as never,
  () => {},
  () => null,
);
const pending = (router as unknown as { pendingSpawns: Map<string, unknown> }).pendingSpawns;
pending.set("child", {
  parentThreadId: "root",
  parentSessionId: "root",
  task: "delegated",
  buffered: {
    take() {
      return [];
    },
  },
});
assert.equal(router.hasOutstanding(), true);
const started = Date.now();
const result = await router.wait(new AbortController().signal, 30_000);
assert.equal(result, "settled");
assert.ok(Date.now() - started < 1000, "wait() must return at once with an outstanding child");

const override = "/tmp/codex-from-env";
assert.equal(resolveCodexExecutable(override), override);

const sibling = join(dirname(process.execPath), "codex-cli");
assert.equal(existsSync(sibling), true, `expected sibling CLI at ${sibling}`);
assert.equal(resolveCodexExecutable(""), sibling);
assert.equal(resolveCodexExecutable(), sibling);
console.log("PASS: wait() settled immediately; CODEX_PATH override and sibling lookup");
