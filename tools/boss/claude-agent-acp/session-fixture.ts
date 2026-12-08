// Fake SDK transport around the production adapter; never starts Claude or reads credentials.
import type { AcpSessionNotification } from "./acp-subagents.js";
import { Pushable } from "./utils.js";
import { ClaudeAcpAgent } from "./v1/acp-agent.js";
import { SessionBackgroundWork } from "./v1/background-work.js";

type UsageEvent = Extract<AcpSessionNotification["update"], { sessionUpdate: "usage_update" }>;

export function makeLiveFixture(
  getContextUsage: (opts?: { detail?: "summary" | "full" }) => Promise<unknown>,
  publish?: (notification: AcpSessionNotification) => Promise<void>,
) {
  const updates: AcpSessionNotification[] = [];
  const input = new Pushable<{ uuid: string; message: unknown }>();
  const stream = new Pushable<Record<string, unknown>>();
  const models = {
    currentModelId: "claude-opus-4-6",
    availableModels: [
      { modelId: "claude-opus-4-6", name: "Claude Opus", description: "Capable" },
      { modelId: "claude-haiku-4-5", name: "Claude Haiku", description: "Fast" },
    ],
  };
  const agent = new ClaudeAcpAgent(
    {
      sessionUpdate: async (notification: AcpSessionNotification) => {
        updates.push(notification);
        await publish?.(notification);
      },
    } as unknown as ConstructorParameters<typeof ClaudeAcpAgent>[0],
    { log() {}, error() {} },
  );
  (agent as unknown as { authStatus: Record<string, unknown> }).authStatus = {
    useSettings() {},
    async probe() {},
    async publishSessionAccount() {},
    changed() {},
  };
  const streamIter = stream[Symbol.asyncIterator]();
  // Resolve an injected message only when the consumer asks for its next one,
  // after routing all of that message's updates. Tests need no guessed drain delay.
  const completions = new WeakMap<object, () => void>();
  let processed = () => {};
  const sendSdk = (message: Record<string, unknown>) =>
    new Promise<void>((resolve) => {
      completions.set(message, resolve);
      stream.push(message);
    });
  const query = Object.assign(stream, {
    next: async () => {
      processed();
      const result = await streamIter.next();
      processed = result.done ? () => {} : (completions.get(result.value) ?? (() => {}));
      return result;
    },
    initializationResult: async () => ({ models: [] }),
    setModel: async () => {},
    setPermissionMode: async () => {},
    supportedCommands: async () => [],
    mcpServerStatus: async () => [],
    setMcpServers: async () => ({ added: [], removed: [], errors: {} }),
    applyFlagSettings: async () => {},
    getContextUsage,
    getSettings: async () => ({ applied: {} }),
    close: () => stream.end(),
    interrupt: async () => undefined,
  });
  const sessionRecord: Record<string, unknown> = {
    query,
    input,
    cancelled: false,
    resumedFromHistory: false,
    cwd: "/tmp",
    settingsManager: {
      getCwd: () => "/tmp",
      getSettings: () => ({}),
      getCompactionSettings: () => ({ env: {} }),
      getShowClearContextOnPlanAccept: () => false,
      getApiKeyHelper: () => undefined,
      getManagedDeniedModels: () => [],
      getModelSelectionSettings: () => ({}),
    },
    titles: {
      onPrompt() {},
      onPromptQueued() {},
      onAssistantText() {},
      reset() {},
      async onTurnEnd() {},
      async setExplicitTitle() {},
      async publishCurrent() {},
      rememberStoredTitle() {},
    },
    accumulatedUsage: {
      inputTokens: 0,
      outputTokens: 0,
      cachedReadTokens: 0,
      cachedWriteTokens: 0,
    },
    accumulatedModelUsage: {},
    lastModelUsageReading: {},
    modes: {
      currentModeId: "default",
      availableModes: [{ id: "default", name: "Default", description: "Standard" }],
    },
    models: structuredClone(models),
    modelInfos: models.availableModels.map((m) => ({
      value: m.modelId,
      displayName: m.name,
      description: m.description,
      supportsEffort: true,
      supportedEffortLevels: ["low", "medium", "high"],
    })),
    configOptions: [
      {
        id: "model",
        name: "Model",
        type: "select",
        category: "model",
        currentValue: "claude-opus-4-6",
        options: models.availableModels.map((m) => ({
          value: m.modelId,
          name: m.name,
          description: m.description,
        })),
      },
      {
        id: "mode",
        name: "Mode",
        type: "select",
        category: "mode",
        currentValue: "default",
        options: [{ value: "default", name: "Default", description: "Standard" }],
      },
    ],
    agents: [],
    currentAgent: "default",
    fastModeEnabled: false,
    ultracodeEnabled: false,
    ultracodeWorkflowsEnabled: false,
    abortController: new AbortController(),
    emitRawSDKMessages: false,
    forwardSubagentText: false,
    contextWindowSize: 0,
    contextWindowAuthoritative: false,
    contextLimitEpoch: 0,
    providerCacheKey: "default",
    taskState: new Map(),
    subagentChecklists: new Set(),
    toolUseCache: {},
    emittedToolCalls: new Set(),
    eagerToolCallSessions: new Map(),
    liveBackgroundTasks: new Map(),
    background: new SessionBackgroundWork("s1"),
    stopsWorkflowsOnCancel: false,
    nativeSubagentsByTaskId: new Map(),
    nativeSubagentTaskIdByToolUseId: new Map(),
    nativeSubagentParentByToolUseId: new Map(),
    emittedAssistantText: false,
    owedTrailingIdles: 0,
    messageIdToUuid: new Map(),
    sessionFailureState: { failures: new Map() },
  };
  (agent as unknown as { sessions: Record<string, unknown> }).sessions["s1"] = sessionRecord;
  const usageUpdates = (): UsageEvent[] =>
    updates.map((n) => n.update).filter((u): u is UsageEvent => u.sessionUpdate === "usage_update");
  const refreshInBackground = () =>
    (
      agent as unknown as {
        refreshContextWindowInBackground(id: string, s: unknown): void;
      }
    ).refreshContextWindowInBackground("s1", sessionRecord);
  return {
    agent,
    input,
    stream,
    sendSdk,
    updates,
    usageUpdates,
    sessionRecord,
    refreshInBackground,
  };
}
