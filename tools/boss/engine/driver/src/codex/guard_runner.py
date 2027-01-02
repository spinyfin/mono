import contextlib
import hashlib
import io
import json
import os
import re
import signal
import sys
import time
import traceback

APPROVE_DECISIONS = ("approve", "allow")
BLOCK_DECISIONS = ("block", "deny")
DEFAULT_TIMEOUT_SECONDS = 420.0
SUCCESS_EXIT_CODE = 86
try:
    SUCCESS_EXIT_CODE = int(os.environ.get("BOSS_GUARD_CHAIN_SUCCESS_EXIT_CODE", SUCCESS_EXIT_CODE))
except ValueError:
    pass

GUARD_ERROR = (
    "Blocked (fail-closed): the Boss guard {guard} did not return a usable "
    "decision, so Boss cannot confirm this tool call is allowed. A guard that "
    "cannot answer is treated as a refusal, never as approval. Detail: {detail}"
)

BLOCK_WITHOUT_REASON = (
    "Blocked by a Boss guard, which did not record a reason. Treat this as a "
    "refusal and do not retry the call"
)

MANIFEST_ERROR = (
    "Blocked (fail-closed): the Boss guard chain manifest is missing or does "
    "not match its attested content hash, so Boss cannot confirm this tool "
    "call was guarded. Detail: {detail}"
)


class GuardTimeout(BaseException):
    pass


def timeout_seconds():
    try:
        configured = float(os.environ.get("BOSS_GUARD_TIMEOUT_SECONDS", ""))
    except ValueError:
        return DEFAULT_TIMEOUT_SECONDS
    return configured if configured > 0 else DEFAULT_TIMEOUT_SECONDS


def emit_decision(decision, reason):
    if decision in BLOCK_DECISIONS:
        text = reason if isinstance(reason, str) else ""
        if not text.strip():
            text = BLOCK_WITHOUT_REASON
        sys.stdout.write(json.dumps({"decision": "block", "reason": text}))


def classify(stdout):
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
            if not isinstance(reason, str):
                reason = hook_output.get("permissionDecisionReason")
    if not isinstance(decision, str):
        return None, "guard output carried no decision field"
    lowered = decision.lower()
    if lowered in APPROVE_DECISIONS or lowered in BLOCK_DECISIONS:
        return lowered, reason if isinstance(reason, str) else ""
    return None, "guard decision %r is not approve/block" % decision


def record(path, payload_text, guard_name, decision, reason, exit_code, detail):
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
                tool_input_keys = "<non-object: %s>" % type(tool_input).__name__
    except Exception:
        pass
    line = {
        "ts": round(time.time(), 3),
        "guard": guard_name,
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


def tool_matches(matcher, tool_name):
    if not isinstance(matcher, str) or matcher in ("", ".*", "*"):
        return True
    if not isinstance(tool_name, str):
        return False
    try:
        return re.fullmatch(matcher, tool_name) is not None
    except Exception:
        return False


def exit_code_of(error):
    code = error.code
    if code is None:
        return 0
    return code if isinstance(code, int) else 1


def run_guard(guard, payload_text, trace_path):
    path = guard["path"]
    name = guard.get("name") or os.path.basename(path)
    expected = guard.get("sha256") or ""
    try:
        with open(path, "rb") as source:
            data = source.read()
        digest = "sha256:" + hashlib.sha256(data).hexdigest()
    except Exception as error:
        data = None
        digest = "unreadable (%s)" % error
    if expected and digest != expected:
        detail = "guard bytes do not match the attested content hash (%s)" % digest
        message = GUARD_ERROR.format(guard=os.path.basename(path), detail=detail)
        record(trace_path, payload_text, name, "guard_error", message, None, detail)
        return "guard_error", message

    saved_env = os.environ.copy()
    saved_stdin = sys.stdin
    saved_argv = sys.argv
    saved_path = list(sys.path)
    try:
        saved_cwd = os.getcwd()
    except Exception:
        saved_cwd = None
    stdout = io.StringIO()
    stderr = io.StringIO()
    code = 0
    timed_out = False
    budget = DEFAULT_TIMEOUT_SECONDS
    previous_handler = None
    try:
        os.environ.update(guard.get("env") or {})
        budget = timeout_seconds()
        sys.stdin = io.StringIO(payload_text)
        sys.argv = [path]
        sys.path = [os.path.dirname(path) or "."] + saved_path[1:]

        def on_alarm(signum, frame):
            raise GuardTimeout()

        if hasattr(signal, "setitimer"):
            previous_handler = signal.signal(signal.SIGALRM, on_alarm)
            signal.setitimer(signal.ITIMER_REAL, budget)
        namespace = {
            "__name__": "__main__",
            "__file__": path,
            "__package__": None,
            "__spec__": None,
            "__loader__": None,
            "__cached__": None,
        }
        try:
            with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
                exec(compile(data, path, "exec"), namespace)
        except SystemExit as error:
            code = exit_code_of(error)
            if error.code is not None and not isinstance(error.code, int):
                stderr.write(str(error.code) + "\n")
        except GuardTimeout:
            timed_out = True
            code = None
        except BaseException:
            code = 1
            traceback.print_exc(file=stderr)
    finally:
        if hasattr(signal, "setitimer"):
            signal.setitimer(signal.ITIMER_REAL, 0)
            if previous_handler is not None:
                signal.signal(signal.SIGALRM, previous_handler)
        os.environ.clear()
        os.environ.update(saved_env)
        sys.stdin = saved_stdin
        sys.argv = saved_argv
        sys.path = saved_path
        if saved_cwd is not None:
            try:
                os.chdir(saved_cwd)
            except Exception:
                pass

    if timed_out:
        detail = "guard timed out after %gs and was killed" % budget
        message = GUARD_ERROR.format(guard=os.path.basename(path), detail=detail)
        record(trace_path, payload_text, name, "guard_error", message, None, detail)
        return "guard_error", message

    decision, reason_or_detail = classify(stdout.getvalue())
    if decision is None or code != 0:
        detail = reason_or_detail if decision is None else "guard exited %s" % code
        if stderr.getvalue():
            detail = "%s; stderr: %s" % (detail, stderr.getvalue().strip()[:200])
        message = GUARD_ERROR.format(guard=os.path.basename(path), detail=detail)
        record(trace_path, payload_text, name, "guard_error", message, code, detail)
        return "guard_error", message

    record(trace_path, payload_text, name, decision, reason_or_detail, code, None)
    if decision in BLOCK_DECISIONS:
        return "block", reason_or_detail
    return "approve", reason_or_detail


def main():
    if len(sys.argv) < 3:
        detail = "runner invoked without a manifest path and content hash"
        emit_decision("block", MANIFEST_ERROR.format(detail=detail))
        return SUCCESS_EXIT_CODE
    manifest_path = sys.argv[1]
    expected_manifest = sys.argv[2]
    try:
        with open(manifest_path, "rb") as source:
            manifest_bytes = source.read()
        digest = "sha256:" + hashlib.sha256(manifest_bytes).hexdigest()
    except Exception as error:
        digest = "unreadable (%s)" % error
        manifest_bytes = None
    if manifest_bytes is None or digest != expected_manifest:
        detail = "manifest bytes do not match the attested content hash (%s)" % digest
        emit_decision("block", MANIFEST_ERROR.format(detail=detail))
        return SUCCESS_EXIT_CODE
    try:
        manifest = json.loads(manifest_bytes.decode("utf-8"))
    except Exception as error:
        detail = "manifest was not JSON (%s)" % error
        emit_decision("block", MANIFEST_ERROR.format(detail=detail))
        return SUCCESS_EXIT_CODE

    payload_text = sys.stdin.read()
    try:
        payload = json.loads(payload_text)
        tool_name = payload.get("tool_name") if isinstance(payload, dict) else None
        parseable = True
    except Exception:
        tool_name = None
        parseable = False
    trace_path = manifest.get("trace") or ""
    first_refusal = None
    for guard in manifest.get("guards") or []:
        if parseable and isinstance(tool_name, str) and not tool_matches(guard.get("matcher"), tool_name):
            continue
        outcome, message = run_guard(guard, payload_text, trace_path)
        if outcome in ("block", "guard_error") and first_refusal is None:
            first_refusal = message
    if first_refusal is not None:
        emit_decision("block", first_refusal)
    return SUCCESS_EXIT_CODE


if __name__ == "__main__":
    sys.exit(main())
