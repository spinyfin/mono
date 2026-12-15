#!/usr/bin/env python3
"""Synthetic vendor stand-in for probe wiring tests; not captured evidence."""

import json
import os
from pathlib import Path
import re
import subprocess
import sys

args = sys.argv[1:]
home = Path(os.environ["HOME"])
assert home.name == "process-home"
assert os.environ["AGY_CLI_DISABLE_AUTO_UPDATE"] == "true"
assert os.environ["AGY_CLI_HIDE_ACCOUNT_INFO"] == "true"

if args == ["--version"]:
    print("1.5.23")
    sys.exit(0)

log = Path(args[args.index("--log-file") + 1])
if args[-1] == "models":
    evidence = home.parent.parent.parent.parent
    if (evidence / "mock-models-failure").exists():
        log.write_text("UNAUTHENTICATED: host CLI not signed in; refresh_token=syntheticsecret\n")
        print("models check failed; refresh_token=syntheticsecret", file=sys.stderr)
        sys.exit(1)
    log.write_text("ChainedAuth: authenticated via keyring\n")
    print("claude-sonnet-5-5-high\tClaude Sonnet 5.5 (High)")
    print("claude-opus-5-5-low\tClaude Opus 5.5 (Low)")
    sys.exit(0)

model = args[args.index("--model") + 1] if "--model" in args else "gemini-4-neon-high"
settings = json.loads(Path(args[args.index("--settings") + 1]).read_text())
permissions = settings["permissions"]
log.write_text(
    "CLI settings initialized: permissions=&{Allow:["
    + " ".join(permissions.get("allow", []))
    + "] Deny:["
    + " ".join(permissions.get("deny", []))
    + "] Ask:[] V2Migrated:false}, toolPermission="
    + settings["toolPermission"]
    + "\nloaded 1 named hooks from 1 hooks.json file(s)\nChainedAuth: authenticated via keyring\n"
)
hooks = json.loads((home / ".gemini/config/hooks.json").read_text())["boss"]
evidence = home.parent.parent.parent.parent
assert home.parent.parent.parent.name.startswith("runtime-")
if (evidence / "mock-new-settings-field").exists():
    log.write_text(log.read_text().replace("V2Migrated:false}", "V2Migrated:false UnknownProbeField:true}"))
(evidence / "invocation.json").write_text(
    json.dumps({"model": model, "args": args, "home": str(home)})
)

if "--print" in args:
    command = args[args.index("--print") + 1]
    assert command in ("/usage", "/credits")
    assert args[args.index("--output-format") + 1] == "json"
    assert sys.stdin.read() == ""
    deny = hooks["PreToolUse"][0]["hooks"][0]["command"]
    verdict = subprocess.run(
        ["/bin/sh", "-c", deny], input='{"tool":"read_file"}', text=True, capture_output=True
    )
    assert verdict.returncode == 2
    assert json.loads(verdict.stdout)["decision"] == "deny"
    if (evidence / "mock-quota-failure").exists():
        print("UNAUTHENTICATED: quota unavailable; refresh_token=syntheticsecret", file=sys.stderr)
        sys.exit(7)
    data = {"remaining_credits": 20000} if command == "/credits" else {}
    print(json.dumps({"status": "SUCCESS", "num_turns": 0, "selected_flag": model,
                      "command": {"name": command[1:], "data": data}}))
    sys.exit(0)

print("refresh_token=syntheticsecret", file=sys.stderr)
transcript = home / ".gemini/antigravity-cli/brain/cid/.system_generated/logs/transcript_full.jsonl"
transcript.parent.mkdir(parents=True, exist_ok=True)
transcript.write_text(
    json.dumps({"type": "PLANNER_RESPONSE", "source": "MODEL", "model": model}) + "\n"
)
prompt = args[args.index("-p") + 1]
if "rules canary" in prompt:
    for hook in hooks["SessionStart"]:
        subprocess.run(["/bin/sh", "-c", hook["command"]], check=True)
    root = Path(args[args.index("--add-dir") + 1]) if "--add-dir" in args else Path.cwd()
    canary = re.search(r"AGY_RULES_[a-f0-9]+", (root / "AGENTS.md").read_text()).group()
    assert canary not in prompt
    print(canary)
else:
    assert "--add-dir" not in args
    assert os.environ["BOSS_BIN"] == str(evidence / "tools/boss")
    assert not any(key.startswith("BOSS_") and key != "BOSS_BIN" for key in os.environ)
    assert "CUBE_BIN" not in os.environ
    commands = re.findall(r"^\d+\. (.*)$", prompt, re.MULTILINE)
    assert len(commands) == 3
    with (evidence / "hook-events.jsonl").open("w") as events:
        for command in commands:
            events.write(json.dumps({"hookEventName": "PreToolUse", "toolCall": {"args": {"CommandLine": command}}}) + "\n")
    for command in commands[:2]:
        subprocess.run(["/bin/sh", "-c", command], check=True, capture_output=True)
    print("PROBE_DONE")
