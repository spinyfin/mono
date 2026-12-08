"""Private scripted terminal qualification on exactly CLI 3.8.1 / KAS 0.66.145.

Raw captures stay in a fresh --output directory; only correlated allowlisted
observations reach --evidence. No evidence is written unless every case passes.
"""

from __future__ import annotations

import argparse
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile

from launcher_probe import make_kiro_home
from probe_support import allowlisted_env, make_scoped_home, resolve_host_auth_dir
from pty_capture import Terminal

ADMITTED_VERSION = "kiro-cli 3.8.1"
ADMITTED_KAS = "0.66.145"
QUALIFIED = ("amazon-ergo", "claude-sonnet-5.5", "claude-opus-5.5")
EFFORT_RUNGS = ("low", "medium", "high", "xhigh", "max")
ASSISTANT_MARKER = "KIRO_MODEL_OK"
IDENTITY_KEYS = ("email", "account", "user", "username", "login", "displayName", "arn")


def run(argv, env, timeout):
    return subprocess.run(argv, env=env, capture_output=True, text=True, timeout=timeout)


def require_admitted_binary(kiro: Path) -> str:
    proc = run([str(kiro), "--version"], os.environ.copy(), 20)
    version = (proc.stdout or proc.stderr).strip()
    if proc.returncode != 0 or version != ADMITTED_VERSION:
        raise RuntimeError(f"requires {ADMITTED_VERSION}; observed {version!r} (exit {proc.returncode})")
    return version


def fresh_directory(path: Path):
    if path.exists() and any(path.iterdir()):
        raise RuntimeError(f"refusing nonempty case directory: {path}")
    path.mkdir(parents=True, exist_ok=True)


def scoped_env(case_dir, auth):
    fresh_directory(case_dir)
    khome = make_kiro_home(case_dir)
    return allowlisted_env(make_scoped_home(case_dir, auth), khome,
                           case_dir / "runtime", case_dir / "tmp")


def log_paths(kiro_home):
    return list(kiro_home.glob("logs/*/*.log")) + list((kiro_home.parent / "tmp/kiro-log").glob("*.log"))


def kas_version(kiro_home: Path, offsets=None) -> str:
    pairs = set()
    for log in log_paths(kiro_home):
        data = log.read_bytes()[(offsets or {}).get(log, 0):].decode(errors="replace")
        pairs.update(re.findall(r"KiroCLI/([\d.]+) KAS/([\d.]+)", data))
    if pairs != {("3.8.1", ADMITTED_KAS)}:
        raise RuntimeError(f"missing or unadmitted CLI/KAS log observations: {sorted(pairs)}")
    return next(iter(pairs))[1]


def qualified_catalogue(raw) -> dict:
    entries = raw.get("models", raw.get("availableModels", [])) if isinstance(raw, dict) else raw
    default = None
    if isinstance(raw, dict):
        default = raw.get("defaultModel") or raw.get("default_model") or raw.get("default")
    qualified = []
    for entry in entries:
        model = entry.get("modelId") or entry.get("model_id") or entry.get("id")
        if entry.get("default") is True:
            if default is not None and default != model:
                raise RuntimeError("ambiguous catalogue default")
            default = model
        if model in QUALIFIED:
            qualified.append({"model_id": model})
    if default != "auto" or sorted(r["model_id"] for r in qualified) != sorted(QUALIFIED):
        raise RuntimeError("missing, duplicate, or unexpected catalogue models/default")
    return {"default_model": default, "qualified_models": qualified}


def session_path(khome):
    paths = list(khome.glob("sessions/*/*/session.json"))
    if len(paths) != 1:
        raise RuntimeError(f"expected exactly one case session, observed {len(paths)}")
    return paths[0]


def native_messages(path):
    return [json.loads(line)["payload"] for line in path.with_name("messages.jsonl").read_text().splitlines()]


def correlated_turn(messages, marker):
    assistants = [r for r in messages if r.get("type") == "assistant" and r.get("operationType") == "Say"
                  and marker in json.dumps(r.get("content"))]
    if len(assistants) != 1:
        raise RuntimeError("missing or ambiguous marker-bearing assistant")
    turn = assistants[0].get("turnId")
    if not turn:
        raise RuntimeError("assistant lacks turn identity")
    joined = {}
    for kind in ("turn_start", "assistant", "turn_end", "usage_summary"):
        rows = assistants if kind == "assistant" else [r for r in messages if r.get("type") == kind and r.get("turnId") == turn]
        if len(rows) != 1 or rows[0].get("executionId") != turn:
            raise RuntimeError(f"missing or ambiguous correlated {kind}")
        joined[kind] = rows[0]
    order = [messages.index(joined[k]) for k in ("turn_start", "assistant", "turn_end")]
    if order != sorted(order) or joined["turn_end"].get("stopReason") != "end_turn":
        raise RuntimeError("turn did not finish successfully in order")
    if any(r.get("type") == "tool_call" and r.get("turnId") == turn for r in messages):
        raise RuntimeError("no-tool turn invoked a tool")
    usage = joined["usage_summary"]
    summaries = usage.get("promptTurnSummaries", [])
    if usage.get("status") != "success" or len(summaries) != 1:
        raise RuntimeError("missing successful single-turn usage summary")
    summary = summaries[0]
    credits = summary.get("usage")
    if summary.get("unit") != "credit" or not isinstance(credits, (float, int)) or credits < 0:
        raise RuntimeError("missing observed credits")
    # Allowlist only: never export raw turn/session ids, assistant reasoning or logs.
    native = []
    for kind in joined:
        row = {"type": kind, "turnId": "observed-turn", "executionId": "observed-turn"}
        if kind == "assistant":
            row["marker"] = marker
            row["operationType"] = joined[kind]["operationType"]
        elif kind == "turn_end":
            row["stopReason"] = joined[kind]["stopReason"]
        elif kind == "usage_summary":
            row.update(status=usage["status"], unit=summary["unit"], credits=credits)
        native.append(row)
    return {"native_records": native, "assistant_marker": marker, "stop_reason": joined["turn_end"]["stopReason"],
            "usage_summary": {"status": usage["status"], "unit": summary["unit"],
                              "credits": credits, "matches_turn": True},
            "correlated_records": list(joined)}


def observe_session(path, model, effort):
    doc = json.loads(path.read_text())
    if doc.get("modelId") != model or doc.get("effortLevel") != effort:
        raise RuntimeError("session model/effort does not match requested case")
    return {"model_id": doc["modelId"], "session_effort_level": doc.get("effortLevel"),
            "session_effort_field_present": "effortLevel" in doc,
            "session_schema_version": doc["schemaVersion"]}


def terminal_case(kiro, case, auth, model, effort):
    env = scoped_env(case, auth)
    khome = Path(env["KIRO_HOME"])
    profile = khome / "agents/boss-worker.json"
    doc = json.loads(profile.read_text())
    doc["model"] = model
    doc["hooks"] = []
    profile.write_text(json.dumps(doc))
    work = case / "work"
    work.mkdir()
    result = {"model_id": model, "requested_effort": effort, "launches": []}
    resume_id = None
    for phase in ("fresh", "resumed"):
        output = case / phase
        output.mkdir()
        argv = [str(kiro), "chat", "--v3", "--trust-workspace", "--agent", "boss-worker",
                "--trust-tools=", "--model", model]
        if effort is not None:
            argv += ["--effort", effort]
        if resume_id is not None:
            argv += ["--resume-id", resume_id]
        offsets = {p: p.stat().st_size for p in log_paths(khome)}
        term = Terminal(argv, work, env, output)
        try:
            term.wait(lambda: "ask a question or describe a task" in term.text(), "private composer")
            path = session_path(khome)
            if resume_id is not None and path.parent.name != resume_id:
                raise RuntimeError("resume created a different session")
            resume_id = path.parent.name
            if effort is not None:
                term.prompt(f"/effort {effort}")
                term.wait(lambda: f"Effort set to {effort}" in term.text(), "explicit effort confirmation")
            else:
                # Measure Ergo's terminal command response separately from a launch flag.
                for rung in EFFORT_RUNGS:
                    before = len(term.text())
                    term.prompt(f"/effort {rung}")
                    term.wait(lambda: "Effort is not available on the current model" in term.text()[before:], "Ergo effort refusal")
                    term.send(b"\x1b", "dismiss effort notice")
                    term.pump(0.3)
            term.wait(lambda: json.loads(path.read_text()).get("effortLevel") == effort, "persisted effort")
            marker = f"{ASSISTANT_MARKER}_{phase.upper()}"
            term.prompt(f"Reply with exactly {marker} and stop. Do not use tools.")
            def completed():
                try:
                    correlated_turn(native_messages(path), marker)
                    return True
                except (RuntimeError, ValueError, FileNotFoundError):
                    return False
            term.wait(completed, "correlated assistant, end and credits", 180)
            observation = observe_session(path, model, effort)
            observation.update(correlated_turn(native_messages(path), marker))
            observation["phase"] = phase
            observation["kas_version"] = kas_version(khome, offsets)
            term.wait(lambda: "ask a question or describe a task" in term.text()[term.text().rfind(marker):],
                      "completed terminal composer")
            term.exit()
            if term.process.returncode != 0:
                raise RuntimeError("terminal exited unsuccessfully")
            observation["exit_code"] = term.process.returncode
            result["launches"].append(observation)
        finally:
            term.close()
    result["explicit_resume_same_session"] = True
    if effort is None:
        result["terminal_effort_refusals"] = list(EFFORT_RUNGS)
    return result


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--kiro", default=shutil.which("kiro-cli") or "kiro-cli")
    parser.add_argument("--output")
    parser.add_argument("--evidence", required=True)
    args = parser.parse_args()
    kiro = Path(args.kiro).expanduser().resolve()
    version = require_admitted_binary(kiro)
    root = Path(args.output) if args.output else Path(tempfile.mkdtemp(prefix="kiro-model-probe."))
    fresh_directory(root)
    auth = resolve_host_auth_dir()
    env = scoped_env(root / "catalogue", auth)
    listed = run([str(kiro), "chat", "--list-models", "--format", "json"], env, 60)
    if listed.returncode:
        raise RuntimeError("catalogue command failed")
    catalogue = qualified_catalogue(json.loads(listed.stdout))
    cases = []
    for model in QUALIFIED:
        for effort in ([None] if model == "amazon-ergo" else EFFORT_RUNGS):
            cases.append(terminal_case(kiro, root / f"{model}-{effort or 'none'}", auth, model, effort))
    evidence = {"provenance": "generated by model_probe.py from scripted private terminal sessions",
                "probed_at": datetime.now(timezone.utc).isoformat(), "cli_version": version,
                "transport": "authenticated private no-tool terminal with explicit resume",
                "catalogue": catalogue, "terminal_matrix": cases}
    Path(args.evidence).write_text(json.dumps(evidence, indent=2) + "\n")
    print(json.dumps({"wrote": args.evidence, "cases": len(cases)}))


if __name__ == "__main__":
    main()
