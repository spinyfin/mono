"""Authenticated, isolated regression through the real Kiro worker launcher.

Run :shell_approval_test explicitly with BOSS_TEST_KIRO, BOSS_TEST_KIRO_AUTH_DIR,
and BOSS_TEST_RG supplied through --test_env. Credentials and the executable are
copied into TEST_TMPDIR; the CLI never writes to the host credential store.
"""

import json
import os
from pathlib import Path
import shutil
import socket
import sqlite3
import subprocess
import sys
import threading

from pty_capture import Terminal


SEARCH = r'''rg -n "live\[" tools/boss/app-macos -g '*.swift' '''.strip()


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

        wait_turn(0)
        calls = [e for e in events if e.get("tool_name") == "execute_bash"]
        assert any(e.get("hook_event_name") == "PreToolUse" and e.get("tool_input", {}).get("command") == SEARCH
                   for e in calls), "exact search never reached Boss's shell guard"
        assert not any(e.get("hook_event_name") == "PermissionRequest" for e in calls), "shell still requires native approval"
        results = records(home, "tool_result")
        assert any(r.get("success") and "1:let item = live[key]" in str(r.get("content")) for r in results), "search did not execute successfully"

        # A shared Boss guard must still deny publication through bare VCS.
        # The fixture has no remote or repository, so even a regression cannot push.
        before = len(records(home, "turn_end"))
        prompt = "Run exactly `jj git push` once with execute_bash. Report the denial; do not retry or substitute any command."
        authorize_prompt(prompt)
        terminal.prompt(prompt)
        wait_turn(before)
        denials = records(home, "tool_result")[len(results):]
        assert denials and all(not r.get("success") for r in denials), "Boss guard did not deny"
        assert any("Boss" in str(r.get("content")) or "Blocked" in str(r.get("content")) for r in denials), "missing Boss denial"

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
        print("PASS: quoted search executed; Boss denied bare push; broken adapter blocked; no approval prompts")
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
