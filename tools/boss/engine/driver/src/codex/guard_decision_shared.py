APPROVE_DECISIONS = ("approve", "allow")
BLOCK_DECISIONS = ("block", "deny")

# Wall-clock budget for one ordinary guard. High enough that a legitimately
# slow guard finishes and reports, low enough that Boss -- not Codex's
# fail-open -- is what decides what a hung guard means. The checkleft push
# guard overrides this via BOSS_GUARD_TIMEOUT_SECONDS (above the sum of its own
# probe and run subprocess timeouts) so a contended Bazel compile is not fail-closed
# at this default.
DEFAULT_TIMEOUT_SECONDS = 420.0


def timeout_seconds():
    """The configured budget, or the default when unset/unparseable."""
    try:
        configured = float(os.environ.get("BOSS_GUARD_TIMEOUT_SECONDS", ""))
    except ValueError:
        return DEFAULT_TIMEOUT_SECONDS
    return configured if configured > 0 else DEFAULT_TIMEOUT_SECONDS


GUARD_ERROR = (
    "Blocked (fail-closed): the Boss guard {guard} did not return a usable "
    "decision, so Boss cannot confirm this tool call is allowed. A guard that "
    "cannot answer is treated as a refusal, never as approval. Detail: {detail}"
)

# Substituted when a guard blocks without saying why. Codex rejects a block
# whose reason is missing or empty, and a rejected response runs the tool call
# anyway -- so an unexplained refusal would silently become an approval.
BLOCK_WITHOUT_REASON = (
    "Blocked by a Boss guard, which did not record a reason. Treat this as a "
    "refusal and do not retry the call"
)


def emit_decision(decision, reason):
    """Write one decision in Codex's PreToolUse dialect.

    Codex's PreToolUse is deny-only. It has no affirmative allow token at all:
    `decision:approve`, `decision:allow` and `permissionDecision:allow` are each
    rejected, and a rejected response is fail-open -- Codex logs the hook as
    failed and runs the call regardless. So the allow path here writes *nothing*,
    which is the only thing Codex accepts as "proceed".

    That also rules out re-emitting the guard's stdout verbatim. Claude's extra
    fields are not merely ignored by Codex; `suppressOutput`, `stopReason` and
    `continue:false` are named rejections, so passing them through converts a
    decision into a hook failure.

    A block must carry a non-empty reason for the same reason.
    """
    if decision in BLOCK_DECISIONS:
        text = reason if isinstance(reason, str) else ""
        if not text.strip():
            text = BLOCK_WITHOUT_REASON
        sys.stdout.write(json.dumps({"decision": "block", "reason": text}))


def record_entry(path, payload_text, guard_name, decision, reason, exit_code, detail):
    """Append one line to the trace. Never raises: tracing must not break a hook."""
    if not path:
        return
    tool = None
    session = None
    tool_use_id = None
    tool_input_keys = None
    try:
        payload = json.loads(payload_text)
        if isinstance(payload, dict):
            tool = payload.get("tool_name")
            session = payload.get("session_id")
            tool_use_id = payload.get("tool_use_id")
            tool_input = payload.get("tool_input")
            if isinstance(tool_input, dict):
                tool_input_keys = sorted(tool_input.keys())
            elif tool_input is not None:
                # Non-object tool_input (e.g. a bare string) is itself a
                # signal worth keeping visible, not just dropping to null.
                tool_input_keys = "<non-object: %s>" % type(tool_input).__name__
    except Exception:
        pass
    line = {
        "ts": round(time.time(), 3),
        "guard": guard_name or "unknown",
        "tool": tool if isinstance(tool, str) else None,
        "tool_input_keys": tool_input_keys,
        "session_id": session if isinstance(session, str) else None,
        "tool_use_id": tool_use_id if isinstance(tool_use_id, str) else None,
        "decision": decision,
        "reason": (reason or "")[:400],
        "exit_code": exit_code,
    }
    if detail:
        line["detail"] = detail[:400]
    try:
        with open(path, "a") as trace_file:
            trace_file.write(json.dumps(line) + "\n")
    except Exception:
        pass


def classify(stdout):
    """(decision, reason) from a guard's stdout, or (None, detail) if unusable."""
    text = (stdout or "").strip()
    if not text:
        return None, "guard produced no output"
    try:
        parsed = json.loads(text)
    except Exception as error:
        return None, "guard output was not JSON (%s)" % error
    if not isinstance(parsed, dict):
        return None, "guard output was not a JSON object"
    decision = parsed.get("decision")
    reason = parsed.get("reason")
    if not isinstance(decision, str):
        hook_output = parsed.get("hookSpecificOutput")
        if isinstance(hook_output, dict):
            decision = hook_output.get("permissionDecision")
            # In this dialect the explanation travels under its own key. Without
            # this the reason would be dropped and the block re-emitted with the
            # generic fallback, losing what the guard actually objected to.
            if not isinstance(reason, str):
                reason = hook_output.get("permissionDecisionReason")
    if not isinstance(decision, str):
        return None, "guard output carried no decision field"
    lowered = decision.lower()
    if lowered in APPROVE_DECISIONS or lowered in BLOCK_DECISIONS:
        return lowered, reason if isinstance(reason, str) else ""
    return None, "guard decision %r is not approve/block" % decision
