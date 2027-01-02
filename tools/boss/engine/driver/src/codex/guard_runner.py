import sys

sys.path[:] = [p for p in sys.path if p]

import contextlib
import hashlib
import io
import json
import os
import re
import signal
import time
import traceback

# GUARD_DECISION_SHARED_FRAGMENT

SUCCESS_EXIT_CODE = 86
try:
    SUCCESS_EXIT_CODE = int(os.environ.get("BOSS_GUARD_CHAIN_SUCCESS_EXIT_CODE", SUCCESS_EXIT_CODE))
except ValueError:
    pass

DEFAULT_CHAIN_TIMEOUT_SECONDS = 540.0

MANIFEST_ERROR = (
    "Blocked (fail-closed): the Boss guard chain manifest is missing or does "
    "not match its attested content hash, so Boss cannot confirm this tool "
    "call was guarded. Detail: {detail}"
)


class GuardTimeout(BaseException):
    pass


def chain_timeout_seconds(manifest):
    """Overall chain wall-clock budget, strictly below the Codex hook timeout."""
    configured = os.environ.get("BOSS_GUARD_CHAIN_TIMEOUT_SECONDS", "")
    if configured:
        try:
            value = float(configured)
            if value > 0:
                return value
        except ValueError:
            pass
    if isinstance(manifest, dict):
        manifest_budget = manifest.get("chain_timeout_seconds")
        if isinstance(manifest_budget, (int, float)) and manifest_budget > 0:
            return float(manifest_budget)
    return DEFAULT_CHAIN_TIMEOUT_SECONDS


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


def run_guard(guard, payload_text, trace_path, max_budget=None):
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
        record_entry(trace_path, payload_text, name, "guard_error", message, None, detail)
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
        if max_budget is not None:
            budget = min(budget, max_budget)
        if budget <= 0:
            timed_out = True
            code = None
        else:
            sys.stdin = io.StringIO(payload_text)
            sys.argv = [path]
            sys.path = [os.path.dirname(path) or "."] + saved_path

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
        record_entry(trace_path, payload_text, name, "guard_error", message, None, detail)
        return "guard_error", message

    decision, reason_or_detail = classify(stdout.getvalue())
    if decision is None or code != 0:
        detail = reason_or_detail if decision is None else "guard exited %s" % code
        if stderr.getvalue():
            detail = "%s; stderr: %s" % (detail, stderr.getvalue().strip()[:200])
        message = GUARD_ERROR.format(guard=os.path.basename(path), detail=detail)
        record_entry(trace_path, payload_text, name, "guard_error", message, code, detail)
        return "guard_error", message

    record_entry(trace_path, payload_text, name, decision, reason_or_detail, code, None)
    if decision in BLOCK_DECISIONS:
        return "block", reason_or_detail
    return "approve", reason_or_detail


def main():
    trace_path = sys.argv[3] if len(sys.argv) >= 4 else ""
    if len(sys.argv) < 3:
        detail = "runner invoked without a manifest path and content hash"
        message = MANIFEST_ERROR.format(detail=detail)
        record_entry(trace_path, "", "boss_guard_chain", "guard_error", message, None, detail)
        emit_decision("block", message)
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
        message = MANIFEST_ERROR.format(detail=detail)
        record_entry(trace_path, "", "boss_guard_chain", "guard_error", message, None, detail)
        emit_decision("block", message)
        return SUCCESS_EXIT_CODE
    try:
        manifest = json.loads(manifest_bytes.decode("utf-8"))
    except Exception as error:
        detail = "manifest was not JSON (%s)" % error
        message = MANIFEST_ERROR.format(detail=detail)
        record_entry(trace_path, "", "boss_guard_chain", "guard_error", message, None, detail)
        emit_decision("block", message)
        return SUCCESS_EXIT_CODE

    payload_text = sys.stdin.read()
    try:
        payload = json.loads(payload_text)
        tool_name = payload.get("tool_name") if isinstance(payload, dict) else None
        parseable = True
    except Exception:
        tool_name = None
        parseable = False
    trace_path = manifest.get("trace") or trace_path
    chain_budget = chain_timeout_seconds(manifest)
    deadline = time.monotonic() + chain_budget
    first_refusal = None
    for guard in manifest.get("guards") or []:
        if parseable and isinstance(tool_name, str) and not tool_matches(guard.get("matcher"), tool_name):
            continue
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            guard_name = guard.get("name") or os.path.basename(guard.get("path", "")) or "unknown"
            detail = "guard chain timed out after %gs before running %s" % (chain_budget, guard_name)
            message = GUARD_ERROR.format(guard=guard_name, detail=detail)
            record_entry(trace_path, payload_text, guard_name, "guard_error", message, None, detail)
            if first_refusal is None:
                first_refusal = message
            break
        outcome, message = run_guard(guard, payload_text, trace_path, max_budget=remaining)
        if outcome in ("block", "guard_error") and first_refusal is None:
            first_refusal = message
        if time.monotonic() >= deadline:
            break
    if first_refusal is not None:
        emit_decision("block", first_refusal)
    return SUCCESS_EXIT_CODE


if __name__ == "__main__":
    sys.exit(main())
