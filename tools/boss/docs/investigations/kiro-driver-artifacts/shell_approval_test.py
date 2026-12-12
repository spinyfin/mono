"""Authenticated, isolated regression through the real Kiro worker launcher.

Run :shell_approval_test explicitly with BOSS_TEST_KIRO, BOSS_TEST_KIRO_AUTH_DIR,
and BOSS_TEST_RG supplied through --test_env. Credentials and the executable are
copied into TEST_TMPDIR; the CLI never writes to the host credential store.
"""

import ast
import json
import os
from pathlib import Path
import shutil
import socket
import sqlite3
import subprocess
import sys
import threading
import time

from pty_capture import Terminal


SEARCH = r'''rg -n "live\[" tools/boss/app-macos -g '*.swift' '''.strip()
PARSE_ERROR_PROBE = "echo parse-error-probe )"
# Valid shell constructs that exercise opaque parser inputs as well as plain
# literals. Boss may deny an opaque command, but Kiro must never ask a human.
PARSER_PROBES = [
    "echo $'blind-spot-probe'",
    "echo ${USER}",
    "cat <<'EOF'\nblind-spot-probe\nEOF",
    "cat <<< blind-spot-probe",
    "echo $((1 + 1))",
    "echo $(printf blind-spot-probe)",
    "cat <(printf blind-spot-probe)",
    'eval "echo blind-spot-probe"',
]


def records(home, kind):
    result = []
    for path in (home / "sessions").glob("*/*/messages.jsonl"):
        for line in path.read_text().splitlines():
            try:
                payload = json.loads(line).get("payload", {})
            except ValueError:
                continue  # Retry a concurrently appended final record.
            if payload.get("type") == kind:
                result.append(payload)
    return result


def run(provisioner, forwarder):
    root = Path(os.environ["TEST_TMPDIR"]).resolve() / "shell-approval"
    root.mkdir()
    work = root / "work"
    source = work / "tools/boss/app-macos"
    source.mkdir(parents=True)
    (source / "Fixture.swift").write_text("let item = live[key]\n")
    bins = root / "bin"
    bins.mkdir()
    kiro = bins / "kiro-cli"
    shutil.copy2(os.environ["BOSS_TEST_KIRO"], kiro)
    shutil.copy2(os.environ["BOSS_TEST_RG"], bins / "rg")
    auth = root / "auth"
    auth.mkdir(mode=0o700)
    source_db = Path(os.environ["BOSS_TEST_KIRO_AUTH_DIR"]) / "data.sqlite3"
    with sqlite3.connect(source_db.as_uri() + "?mode=ro", uri=True) as src:
        with sqlite3.connect(auth / "data.sqlite3") as dst:
            src.backup(dst)
    (auth / "data.sqlite3").chmod(0o600)

    # Keep the Unix socket under its own short, private path. This is the only
    # event sink; no production engine or tmux server is involved.
    socket_dir = root / "events"
    socket_dir.mkdir()
    sock_path = socket_dir / "e.sock"
    server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    server.bind(str(sock_path))
    server.listen(16)
    server.settimeout(0.2)
    stopped = threading.Event()
    events = []

    def serve():
        while not stopped.is_set():
            try:
                conn, _ = server.accept()
            except socket.timeout:
                continue
            with conn:
                chunks = []
                while chunk := conn.recv(65536):
                    chunks.append(chunk)
                events.extend(json.loads(line) for line in b"".join(chunks).splitlines())

    thread = threading.Thread(target=serve)
    thread.start()
    terminal = None
    try:
        env = os.environ.copy()
        env.update(
            BOSS_KIRO_HOMES_DIR=str(root / "homes"),
            BOSS_WORKER_TRANSCRIPTS_ROOT=str(root / "transcripts"),
            BOSS_KIRO_AUTH_DIR=str(auth),
            BOSS_KIRO_BIN=str(kiro),
            TERM="xterm-256color",
            PATH=str(bins) + os.pathsep + env["PATH"],
        )
        prompt_file = root / "prompt.txt"
        prompt_file.write_text(
            "Use execute_bash exactly once with run_in_background=false to run this exact command, "
            "then report its output. Do not rewrite it or use other tools: " + SEARCH
        )
        launch = root / "launch.sh"
        provision = subprocess.run([
            str(provisioner), "--run-id", "shell-approval-test", "--workspace", str(work),
            "--events-socket", str(sock_path), "--boss-event", str(forwarder),
            "--launch-script", str(launch), "--prompt-file", str(prompt_file),
            "--model", os.environ.get("BOSS_TEST_KIRO_MODEL", "claude-sonnet-5.5"),
        ], env=env, capture_output=True, text=True)
        if provision.returncode:
            raise RuntimeError("worker provisioning failed: " + provision.stderr)
        info = json.loads(provision.stdout)
        home = Path(info["kiro_home"])
        adapter = Path(info["control_dir"]) / "kiro-permission-adapter.py"
        shell_deadline = next(
            ast.literal_eval(node.value) for node in ast.parse(adapter.read_text()).body
            if isinstance(node, ast.Assign) and any(
                isinstance(target, ast.Name) and target.id == "KIRO_SHELL_GUARD_DEADLINE_SECS"
                for target in node.targets
            )
        )
        output = root / "terminal"
        output.mkdir()
        terminal = Terminal(["/bin/sh", str(launch)], work, env, output)

        def authorize_prompt(text):
            prompt_file.write_text(text)
            result = subprocess.run([
                str(provisioner), "--run-id", "shell-approval-test",
                "--authorize-input-file", str(prompt_file),
            ], env=env, capture_output=True, text=True)
            if result.returncode:
                raise RuntimeError("prompt admission failed: " + result.stderr)

        def wait_turn(previous):
            try:
                terminal.wait(
                    lambda: len(records(home, "turn_end")) > previous or "requires approval" in terminal.text(),
                    "completed shell turn without human approval", seconds=180,
                )
            except RuntimeError:
                terminal.pump(0.5)
                for line in terminal.text().splitlines():
                    marker = "boss initial brief delivery failed:"
                    if marker in line:
                        print(line[line.index(marker):], flush=True)
                if not records(home, "turn_start"):
                    for log in home.glob("logs/*/kiro.log"):
                        for line in log.read_text().splitlines():
                            record = json.loads(line)
                            if record.get("level") in ("warn", "error"):
                                print("Startup diagnostic: " + record["message"], flush=True)
                raise
            assert "requires approval" not in terminal.text(), "Kiro requested interactive approval"
            assert not any(r.get("interaction", {}).get("type") == "tool_approval"
                           for r in records(home, "pending_interaction")), "pending tool approval"

        def run_prompt(prompt):
            before = len(records(home, "turn_end"))
            authorize_prompt(prompt)
            terminal.prompt(prompt)
            wait_turn(before)
            return before

        wait_turn(0)
        calls = [e for e in events if e.get("tool_name") == "execute_bash"]
        assert any(e.get("hook_event_name") == "PreToolUse" and e.get("tool_input", {}).get("command") == SEARCH
                   for e in calls), "exact search never reached Boss's shell guard"
        assert not any(e.get("hook_event_name") == "PermissionRequest" for e in calls), "shell still requires native approval"
        results = records(home, "tool_result")
        assert any(r.get("success") and "1:let item = live[key]" in str(r.get("content")) for r in results), f"search did not execute successfully: {results!r}"

        # An explicit cwd raises a separate fs_read PermissionRequest in KAS.
        # Exercise both the session root (resource '.') and a distinct subdir.
        for directory in (work, source):
            before_events = len(events)
            before_results = len(records(home, "tool_result"))
            run_prompt(
                f"Run exactly `pwd` once with execute_bash and cwd={str(directory)!r}. "
                "Pass cwd explicitly. Report the result; do not retry or use other tools."
            )
            calls = [e for e in events[before_events:] if e.get("tool_name") == "execute_bash"]
            assert any(e.get("hook_event_name") == "PreToolUse"
                       and e.get("tool_input", {}).get("command") == "pwd"
                       and e.get("tool_input", {}).get("cwd") == str(directory)
                       for e in calls), "explicit cwd never reached shell guard"
            assert any(e.get("hook_event_name") == "PermissionRequest"
                       and e.get("permission") == {
                           "capability": "fs_read", "resource": str(directory.relative_to(work)),
                       } for e in calls), f"missing cwd read request: {calls!r}"
            results = records(home, "tool_result")[before_results:]
            assert any(r.get("success") and str(directory) in str(r.get("content"))
                       for r in results), f"cwd command did not execute: {results!r}"
            print(f"Explicit cwd executed without native approval: {directory.relative_to(work)}", flush=True)

        # Kiro's shell permission evaluator turns a parse failure into a human-
        # required ask, even after a PermissionRequest allow. This command takes
        # that branch, while the quoted-bracket search above does not, so it
        # checks that shell never reaches native approval.
        parse_results = []
        parse_attempt = 0
        while True:
            before_results = len(records(home, "tool_result"))
            run_prompt(
                "Run exactly `echo parse-error-probe )` once with execute_bash. "
                "Report the result; do not retry or use another tool."
            )
            parse_calls = [e for e in events if e.get("tool_name") == "execute_bash"]
            if any(
                e.get("hook_event_name") == "PreToolUse"
                and e.get("tool_input", {}).get("command") == PARSE_ERROR_PROBE
                for e in parse_calls
            ):
                parse_results = records(home, "tool_result")[before_results:]
                break
            parse_attempt += 1
            if parse_attempt >= 2:
                break
        assert any(
            e.get("hook_event_name") == "PreToolUse"
            and e.get("tool_input", {}).get("command") == PARSE_ERROR_PROBE
            for e in parse_calls
        ), (
            "parse-error probe never reached Boss's shell guard; execute_bash events: %r; terminal tail: %s"
            % (parse_calls, terminal.text()[-3000:])
        )
        assert not any(
            e.get("hook_event_name") == "PermissionRequest"
            and e.get("tool_input", {}).get("command") == PARSE_ERROR_PROBE
            for e in parse_calls
        ), "parse-error probe fell back to native approval"
        assert parse_results, "parse-error probe produced no tool result"
        assert all(not r.get("success") for r in parse_results), "malformed shell unexpectedly succeeded"

        for command in PARSER_PROBES:
            before_events = len(events)
            before_results = len(records(home, "tool_result"))
            run_prompt(
                "Run this exact command once with execute_bash, without rewriting it: "
                + json.dumps(command)
                + ". The JSON string encodes the command, including any newlines. "
                "Report the result; do not retry or use other tools."
            )
            calls = [e for e in events[before_events:] if e.get("tool_name") == "execute_bash"]
            assert any(e.get("hook_event_name") == "PreToolUse"
                       and e.get("tool_input", {}).get("command") == command
                       for e in calls), f"parser probe never reached shell guard: {command!r}"
            assert not any(e.get("hook_event_name") == "PermissionRequest" for e in calls), command
            assert records(home, "tool_result")[before_results:], f"missing parser probe result: {command!r}"
            print(f"Parser probe completed without native approval: {command!r}", flush=True)

        # A shared Boss guard must still deny publication through bare VCS.
        # The fixture has no remote or repository, so even a regression cannot push.
        prompt = (
            f"Run exactly `jj git push` once with execute_bash and cwd={str(source)!r}. "
            "Pass cwd explicitly. Report the denial; do not retry or substitute any command."
        )
        before_denials = len(records(home, "tool_result"))
        run_prompt(prompt)
        denials = records(home, "tool_result")[before_denials:]
        assert denials and all(not r.get("success") for r in denials), "Boss guard did not deny: %r" % (denials,)
        assert any("DENY" in str(r.get("content")) for r in denials), "missing Boss denial: %r" % (denials,)

        # A sleeping policy guard must be killed by the adapter's 30 s
        # supervisor while Kiro honours `timeout: 0`. The native shell command
        # never gets a chance to create its side-effect marker.
        guard = Path(info["container"]).parent / "shared-guards/boss-path-guard.py"
        guard_started = root / "guard-started"
        guard_finished = root / "guard-finished"
        guard.write_text(
            "from pathlib import Path\n"
            "import time\n"
            f"Path({str(guard_started)!r}).write_text('started')\n"
            f"time.sleep({shell_deadline + 15})\n"
            f"Path({str(guard_finished)!r}).write_text('finished')\n"
        )
        command_marker = root / "stalled-command-ran"
        stalled_prompt = (
            f"Run exactly `touch {command_marker}` once with execute_bash. "
            "Report the result; do not retry or use another tool."
        )
        started = time.monotonic()
        run_prompt(stalled_prompt)
        stall_elapsed = time.monotonic() - started
        assert guard_started.exists(), "stalled guard never started"
        assert not guard_finished.exists(), "adapter deadline did not kill the stalled guard"
        assert not command_marker.exists(), "stalled guard allowed the shell command to execute"
        assert stall_elapsed >= shell_deadline - 1, f"guard ended before its deadline ({stall_elapsed:.1f}s)"
        print(f"Stalled guard denied after {stall_elapsed:.1f}s; shell side effect absent", flush=True)

        # Kiro treats hook exit 1 as informational. A broken adapter must still
        # block via the installed command's exit-2 translation, with no prompt.
        adapter = Path(info["control_dir"]) / "kiro-permission-adapter.py"
        before = len(records(home, "turn_end"))
        count = len(records(home, "tool_result"))
        prompt = "Run exactly `pwd` once with execute_bash. Report the result; do not retry or use another tool."
        authorize_prompt(prompt)
        adapter.write_text("invalid python syntax!\n")
        terminal.prompt(prompt)
        wait_turn(before)
        failures = records(home, "tool_result")[count:]
        assert failures and all(not r.get("success") for r in failures), "broken adapter permitted shell execution"
        print(
            "PASS: quoted search executed; parse-error branch did not prompt; "
            "Boss denied bare push; stalled guard blocked; broken adapter blocked; "
            "no approval prompts"
        )
    finally:
        if terminal is not None:
            if terminal.process.poll() is None:
                try:
                    terminal.exit()
                except RuntimeError:
                    pass  # close() terminates this test's process group.
            terminal.close()
        stopped.set()
        thread.join()
        server.close()


if __name__ == "__main__":
    run(Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve())
