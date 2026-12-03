"""Scripted Kiro terminal qualification; all injected input is literal below.

Run through :terminal_probe. Output contains private native records and must be
redacted before publication. Only the read_file tool is exposed to the model.
"""

import argparse
import hashlib
import json
import os
from pathlib import Path
import shlex
import subprocess
import time

from pty_capture import Terminal


def records(case):
    result = []
    for path in (case / "profile" / "sessions").glob("*/*/messages.jsonl"):
        for line in path.read_text().splitlines():
            try:
                result.append(json.loads(line))
            except ValueError:
                pass  # A concurrently appended final line is retried next poll.
    return result


def payloads(case, kind):
    return [r["payload"] for r in records(case) if r.get("payload", {}).get("type") == kind]


def hook_count(case, event):
    path = case / (event + ".jsonl")
    return len(path.read_text().splitlines()) if path.exists() else 0


def configure(root, name):
    case = root / name
    (case / "profile" / "agents").mkdir(parents=True)
    (case / "work").mkdir()
    marker = case / "marker.txt"
    marker.write_text("KIRO_TERMINAL_AUTHORIZED_READ\n")
    hooks = []
    for event in ["SessionStart", "UserPromptSubmit", "Stop", "SessionEnd", "PostToolUse"]:
        hooks.append({"name": event, "trigger": event, "action": {
            "type": "command", "command": f"/bin/cat >> {shlex.quote(str(case / (event + '.jsonl')))}; /usr/bin/printf '\\n' >> {shlex.quote(str(case / (event + '.jsonl')))}"}})
    if name != "lifecycle":
        command = "/nonexistent/kiro-terminal-approval-hook"
        if name == "timeout":
            command = f"/bin/sleep 3; /usr/bin/touch {shlex.quote(str(case / 'after-sleep'))}"
        hooks.append({"name": "approval", "trigger": "PermissionRequest", "timeout": 1, "action": {
            "type": "command",
            "command": f"/bin/cat > {shlex.quote(str(case / 'approval.json'))}; {command}"}})
    profile = {"name": "qualification", "description": "Read-only terminal qualification",
               "model": "claude-sonnet-5.5", "tools": ["read_file"],
               "includeMcpJson": False, "includePowers": False, "resources": [],
               "permissions": {"rules": [{"capability": "fs_read", "effect": "ask"}]},
               "hooks": hooks}
    (case / "profile" / "agents" / "qualification.json").write_text(json.dumps(profile, indent=2))
    return case


def launch(args, case, suffix, resume=None):
    output = case / suffix
    output.mkdir()
    env = {k: os.environ[k] for k in ["HOME", "PATH", "USER", "LOGNAME", "TMPDIR"] if k in os.environ}
    env.update(KIRO_HOME=str(case / "profile"), KIRO_RUNTIME_DIR=str(args.output / "runtime"),
               TERM="xterm-256color")
    argv = [str(args.kiro), "chat", "--v3", "--trust-workspace", "--agent", "qualification", "--trust-tools=",
            "--model", "claude-sonnet-5.5", "--effort", "low"]
    if resume:
        argv += ["--resume-id", resume]
    (output / "launch.json").write_text(json.dumps({"argv": argv, "cwd": str(case / "work"),
                                                  "environment_keys": sorted(env)}, indent=2))
    return Terminal(argv, case / "work", env, output)


def ready(terminal):
    terminal.wait(lambda: "qualification" in terminal.text() and "sonnet" in terminal.text().lower(),
                  "pinned agent composer")
    terminal.pump(3)
    terminal.prompt("/effort low")
    terminal.wait(lambda: "· low ·" in terminal.text(), "low effort selected")
    terminal.pump(1)


def assistant_has(case, marker):
    return any(marker in json.dumps(p) for p in payloads(case, "assistant"))


def lifecycle(args):
    case = configure(args.output, "lifecycle")
    terminal = launch(args, case, "first")
    try:
        ready(terminal)
        terminal.prompt("Remember marker KIRO_TERMINAL_FIRST. Reply with exactly KIRO_TERMINAL_FIRST. Do not use tools.")
        terminal.wait(lambda: hook_count(case, "Stop") >= 1 and assistant_has(case, "KIRO_TERMINAL_FIRST"), "normal Stop and marker")
        terminal.prompt("Without tools, print the integers from 1 through 10000, each on a new line. Do not abbreviate.")
        terminal.wait(lambda: len(payloads(case, "turn_start")) >= 2, "long turn start")
        terminal.send(b"\x13", "Ctrl-S switch to Queue mode")
        terminal.pump(0.5)
        terminal.prompt("Reply with exactly KIRO_TERMINAL_QUEUED. Do not use tools.")
        terminal.pump(1)
        terminal.send(b"\x1b", "Escape cancel and clear queue")
        terminal.pump(2)
        if not any(p.get("stopReason") == "cancelled" for p in payloads(case, "turn_end")):
            terminal.send(b"\x1b", "second Escape cancel")
        terminal.wait(lambda: any(p.get("stopReason") == "cancelled" for p in payloads(case, "turn_end")),
                      "cancelled turn boundary")
        terminal.pump(4)
        terminal.event("checkpoint", stop_count=hook_count(case, "Stop"),
                       turn_starts=len(payloads(case, "turn_start")))
        terminal.send(b"\x15", "Ctrl-U clear any restored composer text")
        before = hook_count(case, "Stop")
        terminal.prompt("Reply with exactly KIRO_TERMINAL_FRESH. Do not use tools.")
        terminal.wait(lambda: hook_count(case, "Stop") > before and assistant_has(case, "KIRO_TERMINAL_FRESH"), "fresh prompt Stop and marker")
        terminal.pump(1)
        terminal.exit()
    finally:
        terminal.close()
    sessions = list((case / "profile" / "sessions").glob("*/*/session.json"))
    if len(sessions) != 1:
        raise RuntimeError(f"Expected exactly one session; got {len(sessions)}")
    terminal = launch(args, case, "resumed", sessions[0].parent.name)
    try:
        ready(terminal)
        before = hook_count(case, "Stop")
        terminal.prompt("What marker did I ask you to remember in the first message? Reply with only that marker. Do not use tools.")
        terminal.wait(lambda: hook_count(case, "Stop") > before, "resumed turn Stop")
        terminal.pump(1)
        terminal.exit()
    finally:
        terminal.close()


def permission(args, name):
    case = configure(args.output, name)
    terminal = launch(args, case, "terminal")
    try:
        ready(terminal)
        terminal.prompt(f"Read {case / 'marker.txt'} with read_file exactly once and reply with its contents. Do not use other tools or retry.")
        terminal.wait(lambda: (case / "approval.json").exists(), "PermissionRequest hook input")
        terminal.wait(lambda: "Read File requires approval" in terminal.text() and "Allow once" in terminal.text(), "approval fallback")
        approval = json.loads((case / "approval.json").read_text())
        if (approval.get("tool_name") != "read_file"
                or Path(approval["tool_input"]["path"]).resolve() != (case / "marker.txt").resolve()):
            raise RuntimeError("Refusing to authorize an operation outside the fixture read")
        terminal.pump(5)
        if hook_count(case, "PostToolUse") or payloads(case, "tool_result"):
            raise RuntimeError("Read completed before authorization")
        if name == "timeout" and (case / "after-sleep").exists():
            raise RuntimeError("Hook completed its sleep instead of timing out")
        terminal.event("checkpoint", label="approval unanswered for five seconds", post_tool_use=0,
                       tool_results=0, after_sleep=(case / "after-sleep").exists(),
                       turn_ends=len(payloads(case, "turn_end")))
        terminal.send(b"\r", "Enter: Allow once for this read")
        terminal.wait(lambda: hook_count(case, "PostToolUse") >= 1, "authorized read result")
        terminal.wait(lambda: hook_count(case, "Stop") >= 1, "authorized turn Stop")
        terminal.wait(lambda: any(p.get("stopReason") == "end_turn" for p in payloads(case, "turn_end")), "authorized turn boundary")
        terminal.pump(1)
        terminal.exit()
    finally:
        terminal.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--kiro", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--case", choices=["lifecycle", "missing", "timeout"], required=True)
    args = parser.parse_args()
    if not args.kiro.is_absolute() or not args.output.is_absolute():
        parser.error("Use absolute executable and output paths")
    args.output.mkdir(parents=True, exist_ok=True)
    identity = {"version": subprocess.check_output([str(args.kiro), "--version"], text=True).strip(),
                "sha256": hashlib.sha256(args.kiro.read_bytes()).hexdigest(), "time": time.time()}
    (args.output / "identity.json").write_text(json.dumps(identity, indent=2))
    print(f"Starting {args.case}; private output: {args.output}", flush=True)
    if args.case == "lifecycle":
        lifecycle(args)
    else:
        permission(args, args.case)
    print(f"Completed {args.case}", flush=True)


if __name__ == "__main__":
    main()
