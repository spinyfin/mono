#!/usr/bin/env python3
"""Deterministic pre-push checkleft gate (Claude Code PreToolUse hook).

Boss workers push with jj. `jj git push` is a native implementation that does
not run git's pre-push hook, so an installed git hook is inert for the worker
fleet. This hook restores the gate at the harness layer: it inspects every Bash
command and, when the command is a push (`jj git push` or `git push`), runs the
repository's checkleft against the outgoing changes before the push proceeds.
If checkleft reports errors the push is blocked and the findings are echoed
back so the worker can fix them and retry. A genuine false positive that
needs a human decision is escalated with propose blocked -- workers do not
add BYPASS_ directives themselves.

All policy lives in checkleft: this script shells out and trusts the exit code
(0 = allow, non-zero = block). Non-push commands and repos that neither
declare checkleft in REPOBIN.toml nor have bin/checkleft are approved; for a
repo that declares or installs checkleft, resolution and execution failures
block with a diagnostic, and a declared repo never falls back to a PATH
checkleft.

The PreToolUse payload arrives as JSON on stdin; a decision JSON is written to
stdout. The checkleft invocation is resolved from (in order) the
BOSS_CHECKLEFT_BIN env var (used as-is), `$BOSS_WORKER_BIN_DIR/checkleft` (the
launcher the engine pinned for this worker), `repobin exec checkleft` via a
`repobin` found at `$BOSS_BIN_DIR/repobin` or `<repo-root>/bin/repobin` --
gated on a `repobin exec checkleft --version` probe succeeding first -- then
`<repo-root>/bin/checkleft` (a repobin-installed tool symlink), and finally a
bare `checkleft` on PATH only when the workspace does not require checkleft.
See resolve_checkleft_command()'s docstring for why
repobin is preferred and why it is probed rather than trusted outright.
"""
import json
import os
import re
import shlex
import shutil
import subprocess
import sys

try:
    import tomllib
except ImportError:
    tomllib = None

# The probe (`repobin exec checkleft --version`) is what pays a cold
# dispatch-cache miss: a full `bazel build //tools/checkleft:checkleft`, which
# can run into tens of minutes on a host already running several Bazel
# compiles. Budget at least two hours: a short wall-clock kill cancels the
# Bazel client and throws away the partly finished compile. On timeout the
# probe is treated as failed and resolution falls through to
# `<repo-root>/bin/checkleft`. A workspace that requires checkleft (a pinned
# `$BOSS_WORKER_BIN_DIR/checkleft`, a REPOBIN.toml declaration, or an
# installed bin/checkleft) never falls through to a PATH checkleft and
# blocks if no runnable binary remains.
CHECKLEFT_PROBE_TIMEOUT_SECONDS = 7200

# Keep in lockstep with `repobin::app::EXIT_NOT_CONFIGURED`. Only
# ConfigNotFound / ToolNotConfigured / ToolNotConfiguredAnywhere use this
# code. Parse, version, pin, and lock errors stay on exit 2 and must be
# treated as probe failure so the gate cannot skip checkleft on a broken
# `repobin.yaml`.
REPOBIN_NOT_CONFIGURED_EXIT = 3

# Once the probe above has (if needed) warmed the dispatch cache, `checkleft
# run` can still wait on Bazel (content-hash cache miss, lock contention,
# a slow compile sharing the machine). Two hours is the floor so a still-
# compiling build is not fail-opened into an unchecked push. A workspace
# that requires checkleft (declared or installed) blocks on timeout rather
# than silently approving; any other repo fails open (approve) rather than
# strand the session -- the cube verb gates are the belt for that rare
# case. A timeout must never be treated as a reason to rerun the same
# command under the same cap.
CHECKLEFT_TIMEOUT_SECONDS = 7200

ENV_ASSIGN_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*=")
DELIMS = {"&&", "||", ";", "|", "&"}


def emit(decision, reason=None):
    out = {"decision": decision}
    if reason is not None:
        out["reason"] = reason
    sys.stdout.write(json.dumps(out))
    sys.exit(0)


def command_groups(command):
    try:
        tokens = shlex.split(command, posix=True)
    except Exception:
        tokens = command.split()
    groups = []
    cur = []
    for tok in tokens:
        if tok in DELIMS:
            if cur:
                groups.append(cur)
            cur = []
        else:
            cur.append(tok)
    if cur:
        groups.append(cur)
    return groups


def is_push_command(command):
    # shlex tokenisation means a push phrase inside a quoted argument (a commit
    # message, a --body string) is a single token and never matches, so
    # `jj describe -m "git push the fix"` is correctly not treated as a push.
    for group in command_groups(command):
        i = 0
        while i < len(group) and ENV_ASSIGN_RE.match(group[i]):
            i += 1
        rest = group[i:]
        if not rest:
            continue
        prog = os.path.basename(rest[0])
        if prog == "jj":
            for j in range(1, len(rest) - 1):
                if rest[j] == "git" and rest[j + 1] == "push":
                    return True
        elif prog == "git":
            if "push" in rest[1:]:
                return True
    return False


def find_repo_root(start):
    cur = os.path.abspath(start)
    while True:
        if os.path.isdir(os.path.join(cur, ".jj")) or os.path.exists(os.path.join(cur, ".git")):
            return cur
        parent = os.path.dirname(cur)
        if parent == cur:
            return os.path.abspath(start)
        cur = parent


def resolve_repobin(root):
    # The repobin that ships with Boss comes first, by absolute path: a bare
    # PATH search finds whichever repobin the user's dotfiles put first, which
    # can be a stale or differently-pinned copy of the bundled one.
    bundle_dir = os.environ.get("BOSS_BIN_DIR", "").strip()
    if bundle_dir:
        bundled = os.path.join(bundle_dir, "repobin")
        if os.path.isfile(bundled) and os.access(bundled, os.X_OK):
            return bundled
    candidate = os.path.join(root, "bin", "repobin")
    if os.path.isfile(candidate) and os.access(candidate, os.X_OK):
        return candidate
    return None


def is_repobin_multiplexer(path):
    if not path:
        return False
    if os.path.basename(path) in ("repobin", "repobin-shim.sh"):
        return True
    try:
        return os.path.basename(os.path.realpath(path)) in ("repobin", "repobin-shim.sh")
    except OSError:
        return False


def probe_repobin_checkleft(repobin):
    """Confirm `repobin exec checkleft` can actually dispatch before the
    gate trusts it for the real `run` invocation.

    Returns `"ready"` on exit 0, `"not_configured"` on
    `REPOBIN_NOT_CONFIGURED_EXIT` (repobin's `ConfigNotFound` /
    `ToolNotConfigured` / `ToolNotConfiguredAnywhere` code), and `"failed"`
    on any other non-zero exit, including parse/pin/lock errors (exit 2),
    build/materialization/exec failure, or timeout.
    """
    try:
        proc = subprocess.run(
            [repobin, "exec", "checkleft", "--version"],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=CHECKLEFT_PROBE_TIMEOUT_SECONDS,
        )
        if proc.returncode == 0:
            return "ready"
        if proc.returncode == REPOBIN_NOT_CONFIGURED_EXIT:
            return "not_configured"
        return "failed"
    except Exception:
        return "failed"


def pinned_checkleft_required():
    """Return True/False when `$BOSS_WORKER_BIN_DIR` is set, else None.

    The engine writes `$BOSS_WORKER_BIN_DIR/checkleft` iff
    `workspace_declares_repo_tool` parsed REPOBIN.toml as TOML, so the
    launcher's presence is the spawn-time source of truth. None means the
    signal is absent (tests, non-worker invocations) and callers fall back
    to parsing REPOBIN.toml.
    """
    worker_bin = os.environ.get("BOSS_WORKER_BIN_DIR", "").strip()
    if not worker_bin:
        return None
    return os.path.isfile(os.path.join(worker_bin, "checkleft"))


def toml_declares_checkleft(text):
    """Match the engine's `toml_declares_tool` for the name `checkleft`.

    Parse as TOML when tomllib is available (Python 3.11+). macOS
    /usr/bin/python3 is 3.9, so fall back to a line match there.
    """
    if tomllib is not None:
        try:
            config = tomllib.loads(text)
        except Exception:
            return False
        if not isinstance(config, dict):
            return False
        tools = config.get("tools")
        pins = config.get("pins")
        return (isinstance(tools, dict) and "checkleft" in tools) or (
            isinstance(pins, dict) and "checkleft" in pins
        )
    return any(line.strip() in ("[tools.checkleft]", "[pins.checkleft]") for line in text.splitlines())


def repobin_toml_declares_checkleft(root):
    try:
        with open(os.path.join(root, "REPOBIN.toml"), encoding="utf-8") as config:
            return toml_declares_checkleft(config.read())
    except OSError:
        return False


def repobin_declares_checkleft(root):
    """True when this workspace requires checkleft because it is declared.

    Prefer the engine's spawn-time launcher under `$BOSS_WORKER_BIN_DIR`.
    Parse REPOBIN.toml only when that env is unset.
    """
    pinned = pinned_checkleft_required()
    if pinned is not None:
        return pinned
    return repobin_toml_declares_checkleft(root)


def repo_requires_checkleft(root):
    return repobin_declares_checkleft(root) or os.path.isfile(os.path.join(root, "bin", "checkleft"))


def repair_hint(root):
    installer = os.path.join(root, "tools", "repobin", "shim", "install-workspace-shims.sh")
    if os.path.isfile(installer):
        return ("Run bash tools/repobin/shim/install-workspace-shims.sh from the "
                "workspace root, then retry.")
    return "Run `repobin install --bin-dir bin/` from the workspace root, then retry."


def resolve_checkleft_command(root):
    """Return the argv prefix that runs checkleft's `run` subcommand.

    Resolution order, first match wins:

    1. `BOSS_CHECKLEFT_BIN`, an explicit override.
    2. `$BOSS_WORKER_BIN_DIR/checkleft`, the launcher the engine pinned for
       this worker. It is NOT probed: when the engine resolved no repobin the
       launcher is an exit-127 stub, so the gate fails closed (the push is
       blocked as a checkleft internal error) rather than silently running
       some other checkleft.
    3. The bundle repobin at `$BOSS_BIN_DIR/repobin`, or otherwise
       `<root>/bin/repobin` (never PATH), probed via `probe_repobin_checkleft`:
       - `"ready"` (exit 0): use `[repobin, "exec", "checkleft"]` immediately.
       - `"not_configured"` (exit 3: `ConfigNotFound` / `ToolNotConfigured` /
         `ToolNotConfiguredAnywhere`): checkleft is not configured via repobin
         for this workspace, so fall through to step 4 (still refusing to fall
         back to a stale repobin multiplexer on PATH).
       - `"failed"` (any other non-zero exit, timeout, or exec error): still
         allow `<root>/bin/checkleft` or a standalone (non-repobin) `checkleft`
         on PATH (unless `REPOBIN.toml` declares checkleft, which forbids PATH
         fallback). When `REPOBIN.toml` declares checkleft and
         `<root>/bin/checkleft` is missing, or the PATH candidate is a
         repobin multiplexer, or no fallback exists, keep
         `[repobin, "exec", "checkleft"]` so the gate runs it and blocks
         loudly with the underlying build or materialization error instead of
         a generic "bin/checkleft missing" message, a stale peer, or failing
         open.
    4. `<root>/bin/checkleft`, then a `checkleft` on PATH. The PATH lookup is
       last because it can resolve an unrelated, stale build that fails the
       gate closed with "unknown implementation" errors. A workspace that
       requires checkleft never falls through to it.
    """
    override = os.environ.get("BOSS_CHECKLEFT_BIN", "").strip()
    if override:
        return [override] if os.path.exists(override) else None

    worker_bin = os.environ.get("BOSS_WORKER_BIN_DIR", "").strip()
    if worker_bin:
        pinned = os.path.join(worker_bin, "checkleft")
        if os.path.isfile(pinned) and os.access(pinned, os.X_OK):
            return [pinned]

    repobin = resolve_repobin(root)
    probe = probe_repobin_checkleft(repobin) if repobin else None
    if repobin and probe == "ready":
        return [repobin, "exec", "checkleft"]

    candidate = os.path.join(root, "bin", "checkleft")
    if os.path.isfile(candidate) and os.access(candidate, os.X_OK):
        return [candidate]
    if repobin_declares_checkleft(root):
        return [repobin, "exec", "checkleft"] if repobin and probe == "failed" else None
    which = shutil.which("checkleft")
    if which:
        if repobin and is_repobin_multiplexer(which):
            return [repobin, "exec", "checkleft"] if probe == "failed" else None
        return [which]
    if repobin and probe == "failed":
        return [repobin, "exec", "checkleft"]
    return None


def main():
    try:
        payload = json.load(sys.stdin)
    except Exception:
        emit("approve")
    if not isinstance(payload, dict):
        emit("approve")
    if (payload.get("tool_name") or "") != "Bash":
        emit("approve")
    tool_input = payload.get("tool_input")
    if not isinstance(tool_input, dict):
        emit("approve")
    command = tool_input.get("command")
    if not isinstance(command, str) or not command.strip():
        emit("approve")
    if not is_push_command(command):
        emit("approve")

    cwd = payload.get("cwd") or os.getcwd()
    root = find_repo_root(cwd)
    checkleft_cmd = resolve_checkleft_command(root)
    if not checkleft_cmd:
        override = os.environ.get("BOSS_CHECKLEFT_BIN", "").strip()
        if override and repo_requires_checkleft(root):
            emit("block", "Push blocked: BOSS_CHECKLEFT_BIN is set to " + override
                 + " which is missing or not usable. Unset it or point it at a runnable checkleft, then retry.")
        if repobin_declares_checkleft(root):
            emit("block", "Push blocked: this repository requires checkleft, but "
                 + os.path.join(root, "bin", "checkleft") + " is missing or not executable. "
                 + repair_hint(root))
        # No checkleft available -> nothing to enforce (repo may not use it).
        emit("approve")

    try:
        # Clear Bazel's `bazel run` directory vars so checkleft checks `root`
        # rather than an inherited engine checkout.
        checkleft_env = {
            k: v
            for k, v in os.environ.items()
            if k not in ("BUILD_WORKING_DIRECTORY", "BUILD_WORKSPACE_DIRECTORY")
        }
        proc = subprocess.run(
            checkleft_cmd + ["run"],
            cwd=root,
            env=checkleft_env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=CHECKLEFT_TIMEOUT_SECONDS,
        )
    except Exception as error:
        if repo_requires_checkleft(root):
            reason = "Push blocked: the required workspace checkleft did not complete: " + str(error)
            if isinstance(error, subprocess.TimeoutExpired):
                reason += ". Run bin/checkleft run once to warm the Bazel build, then retry the push."
            else:
                reason += ". " + repair_hint(root)
            emit("block", reason)
        # Could not run checkleft in a repo that does not require it -> fail open.
        emit("approve")

    if proc.returncode == 0:
        emit("approve")

    findings = (proc.stdout or "").strip()
    extra = (proc.stderr or "").strip()
    # Empty stdout with non-empty stderr means checkleft exited nonzero before
    # producing any findings -- this is an internal/operational error (e.g. a
    # VCS detection failure), not a policy violation. Use a clearly distinct
    # message so users don't try to fix policy or reach for BYPASS unnecessarily.
    if not findings:
        reason = (
            "Push blocked: checkleft internal error — this is "
            "a bug, not a policy violation. Retry after a clean "
            "`checkleft run`. If it keeps failing, use "
            "`\"$BOSS_BIN\" propose blocked --reason \"<specific question>\"` "
            "naming the error.\n\n"
            + extra
        )
    else:
        reason = (
            "Push blocked: checkleft found errors that must be fixed before "
            "pushing to GitHub.\n\n"
            + findings
            + "\n\nFix the findings above and retry the push. Do not add a "
            "`BYPASS_<CHECK_NAME>` line yourself — workers do not bypass "
            "checks. If a finding is a genuine false positive that needs a "
            "human decision, use "
            "`\"$BOSS_BIN\" propose blocked --reason \"<specific question>\"`."
        )
    emit("block", reason)


if __name__ == "__main__":
    main()
