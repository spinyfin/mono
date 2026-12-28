/** Advertised under `_meta.jetbrains.air.capabilities` so clients can detect this extension. */
export const NATIVE_SUBAGENT_LAUNCH_MODE_CAPABILITY = "nativeSubagentLaunchMode";

/** Boss extension: facts about the launch, never deductions from child lifetime. */
export type NativeLaunch = {
  launchMode: "foreground" | "background" | "unknown";
  launchTool?: string;
  launchToolCallId?: string;
};

/** Authoritative SDK `task_started.is_backgrounded` flag, when boolean. */
export function sdkLaunchMode(
  isBackgrounded: unknown,
): Exclude<NativeLaunch["launchMode"], "unknown"> | undefined {
  if (isBackgrounded === true) return "background";
  if (isBackgrounded === false) return "foreground";
  return undefined;
}

/**
 * Called only for complete Agent/Task input. Claude Code runs an agent in the
 * background unless `run_in_background` is false, so callers normally omit it.
 */
export function launchMode(input: unknown): NativeLaunch["launchMode"] {
  if (typeof input !== "object" || input === null || Array.isArray(input)) return "unknown";
  const value = (input as { run_in_background?: unknown }).run_in_background;
  if (value === true || value === undefined) return "background";
  if (value === false) return "foreground";
  return "unknown";
}

/** Partial frames can identify the tool, but cannot establish its default mode. */
export function nativeLaunch(
  meta: unknown,
  toolCallId: string,
  previous?: NativeLaunch,
): NativeLaunch {
  const value = (meta ?? {}) as { toolName?: unknown; launchMode?: unknown };
  const mode = value.launchMode;
  return {
    launchMode:
      mode === "foreground" || mode === "background" || mode === "unknown"
        ? mode
        : (previous?.launchMode ?? "unknown"),
    ...(previous?.launchTool ? { launchTool: previous.launchTool } : {}),
    ...(typeof value.toolName === "string" ? { launchTool: value.toolName } : {}),
    launchToolCallId: toolCallId,
  };
}

/** Persisted launch blocks contain complete input; absent input is still unknown. */
export function replayedLaunch(tool: unknown, id: string, input: unknown): NativeLaunch {
  return {
    launchMode: launchMode(input),
    ...(typeof tool === "string" ? { launchTool: tool } : {}),
    launchToolCallId: id,
  };
}
