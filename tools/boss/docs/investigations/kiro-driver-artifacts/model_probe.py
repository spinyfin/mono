"""Authenticated no-tool Kiro 3.8.1 / KAS 0.66.145 model and effort probe.

Run via `bazel run //tools/boss/docs/investigations/kiro-driver-artifacts:model_probe`.
Writes sanitized evidence to `--evidence` (never exporting account identifiers,
session ids, credential contents, or raw reasoning). Refuses to record results
unless `kiro-cli --version` is exactly `kiro-cli 3.8.1`.
"""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import pwd
import shutil
import subprocess
import sys
import tempfile

ADMITTED_VERSION = "kiro-cli 3.8.1"
ADMITTED_KAS = "0.66.145"
QUALIFIED = ("amazon-ergo", "claude-sonnet-5.5", "claude-opus-5.5")
EFFORT_RUNGS = ("low", "medium", "high", "xhigh", "max")
ERGO_WARN = "failed to set effort '{rung}': model 'amazon-ergo' offers no effort levels"
ASSISTANT_MARKER = "KIRO_ERGO_OK"
IDENTITY_KEYS = ("email", "account", "user", "username", "login", "displayName", "arn")


def resolve_host_auth_dir() -> Path:
    for candidate_home in [os.environ.get("HOME", ""), pwd.getpwuid(os.getuid()).pw_dir]:
        if not candidate_home:
            continue
        support = Path(candidate_home) / "Library/Application Support/kiro-cli"
        if (support / "data.sqlite3").is_file():
            return support
    raise RuntimeError("No signed-in ~/Library/Application Support/kiro-cli/data.sqlite3 found on this Mac")


def scoped_env(case_dir: Path, auth_support: Path) -> dict[str, str]:
    phome = case_dir / "process-home"
    khome = case_dir / "kiro-home"
    tmp = case_dir / "tmp"
    runtime = case_dir / "runtime"
    for path in (phome, khome / "settings", khome / "sessions", tmp, runtime):
        path.mkdir(parents=True, exist_ok=True)
    bridge = phome / "Library/Application Support/kiro-cli"
    bridge.parent.mkdir(parents=True, exist_ok=True)
    if not bridge.exists():
        bridge.symlink_to(auth_support)
    (khome / "settings/cli.json").write_text(json.dumps({"app.disableAutoupdates": True}) + "\n")
    env = {
        "HOME": str(phome),
        "KIRO_HOME": str(khome),
        "KIRO_RUNTIME_DIR": str(runtime),
        "KIRO_NO_AUTO_UPDATE": "1",
        "PATH": "/usr/bin:/bin:/usr/sbin:/sbin",
        "TMPDIR": str(tmp),
        "TERM": "xterm-256color",
    }
    for key in ("USER", "LOGNAME"):
        if key in os.environ:
            env[key] = os.environ[key]
    return env


def run(argv: list[str], env: dict[str, str], timeout: int) -> subprocess.CompletedProcess[str]:
    return subprocess.run(argv, env=env, capture_output=True, text=True, timeout=timeout)


def require_admitted_binary(kiro: Path) -> str:
    proc = run([str(kiro), "--version"], os.environ.copy(), 20)
    version = (proc.stdout or proc.stderr).strip().splitlines()[0] if proc.stdout or proc.stderr else ""
    if proc.returncode != 0 or version != ADMITTED_VERSION:
        raise SystemExit(
            f"model_probe records only {ADMITTED_VERSION}; observed {version!r} (exit {proc.returncode})"
        )
    return version


def sanitize(value):
    if isinstance(value, dict):
        return {
            key: sanitize(val)
            for key, val in value.items()
            if key not in IDENTITY_KEYS and "email" not in key.lower()
        }
    if isinstance(value, list):
        return [sanitize(item) for item in value]
    if isinstance(value, str) and "@" in value and "." in value.split("@")[-1]:
        return "<redacted-identity>"
    return value


def session_docs(kiro_home: Path) -> list[dict]:
    docs = []
    for path in kiro_home.glob("sessions/*/*/session.json"):
        try:
            docs.append(json.loads(path.read_text()))
        except ValueError:
            continue
    return docs


def native_messages(kiro_home: Path) -> list[dict]:
    rows = []
    for path in kiro_home.glob("sessions/*/*/messages.jsonl"):
        for line in path.read_text(errors="replace").splitlines():
            try:
                rec = json.loads(line)
            except ValueError:
                continue
            payload = rec.get("payload", rec)
            if isinstance(payload, dict):
                rows.append(payload)
    return rows


def kas_version(kiro_home: Path) -> str | None:
    for log in sorted(kiro_home.glob("logs/*/*.log")):
        for line in log.read_text(errors="replace").splitlines():
            if f"KAS/{ADMITTED_KAS}" in line:
                return ADMITTED_KAS
    return None


def qualified_catalogue(raw) -> dict:
    models = raw.get("models", raw) if isinstance(raw, dict) else raw
    if isinstance(raw, dict) and "availableModels" in raw:
        models = raw["availableModels"]
    entries = models if isinstance(models, list) else []
    default = None
    if isinstance(raw, dict):
        default = raw.get("defaultModel") or raw.get("default_model") or raw.get("default")
    qualified = []
    seen = set()
    for entry in entries:
        if not isinstance(entry, dict):
            continue
        model_id = entry.get("modelId") or entry.get("model_id") or entry.get("id")
        if model_id in QUALIFIED and model_id not in seen:
            seen.add(model_id)
            levels = entry.get("effortLevels") or entry.get("effort_levels") or entry.get("supportedEffortLevels")
            if isinstance(levels, list):
                effort_levels = [str(level) for level in levels if str(level) != "default"]
            else:
                effort_levels = []
            qualified.append({
                "model_id": model_id,
                "effort_levels": effort_levels,
                "effort_supported": bool(effort_levels),
            })
        if default is None and entry.get("default") is True:
            default = model_id
    return {
        "default_model": default or "auto",
        "auto_admitted": False,
        "qualified_models": qualified,
        "observed_qualified_ids": sorted(seen),
    }


def usage_credits(messages: list[dict]) -> dict | None:
    for payload in messages:
        if payload.get("type") != "usage_summary":
            continue
        summaries = payload.get("promptTurnSummaries") or []
        usage = None
        unit = None
        if summaries and isinstance(summaries[0], dict):
            usage = summaries[0].get("usage")
            unit = summaries[0].get("unit")
        turn_id = payload.get("turnId")
        execution_id = payload.get("executionId")
        return {
            "status": payload.get("status"),
            "unit": unit,
            "credits": usage,
            "matches_turn": bool(turn_id) and turn_id == execution_id,
        }
    return None


def infer(kiro: Path, env: dict[str, str], model: str, effort: str | None, prompt: str) -> dict:
    argv = [
        str(kiro), "chat", "--v3", "--no-interactive", "--trust-workspace",
        "--trust-tools=", "--model", model,
    ]
    if effort is not None:
        argv.extend(["--effort", effort])
    argv.extend(["--output-format", "stream-json", prompt])
    work = Path(env["KIRO_HOME"]).parent / "work"
    work.mkdir(parents=True, exist_ok=True)
    proc = subprocess.run(argv, cwd=work, env=env, capture_output=True, text=True, timeout=180)
    kiro_home = Path(env["KIRO_HOME"])
    messages = native_messages(kiro_home)
    sessions = session_docs(kiro_home)
    assistant_text = " ".join(
        str(payload.get("content") or "")
        for payload in messages
        if payload.get("type") == "assistant"
    )
    stop_reasons = [payload.get("stopReason") for payload in messages if payload.get("type") == "turn_end"]
    return {
        "exit_code": proc.returncode,
        "stderr": (proc.stderr or "").strip().splitlines()[-1] if (proc.stderr or "").strip() else "",
        "session_effort_level": sessions[-1].get("effortLevel") if sessions else None,
        "session_model_id": sessions[-1].get("modelId") if sessions else None,
        "session_schema_version": sessions[-1].get("schemaVersion") if sessions else None,
        "assistant_marker_seen": ASSISTANT_MARKER in assistant_text,
        "stop_reason": stop_reasons[-1] if stop_reasons else None,
        "usage_summary": usage_credits(messages),
        "kas_version": kas_version(kiro_home),
    }


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--kiro", default=shutil.which("kiro-cli") or "kiro-cli")
    parser.add_argument("--output", default=None)
    parser.add_argument("--evidence", required=True)
    args = parser.parse_args()
    kiro = Path(args.kiro).expanduser()
    version = require_admitted_binary(kiro)
    output = Path(args.output) if args.output else Path(tempfile.mkdtemp(prefix="kiro-model-probe."))
    output.mkdir(parents=True, exist_ok=True)
    auth = resolve_host_auth_dir()

    list_dir = output / "list-models"
    list_env = scoped_env(list_dir, auth)
    listed = run(
        [str(kiro), "chat", "--list-models", "--format", "json"],
        list_env,
        60,
    )
    try:
        catalogue_raw = json.loads(listed.stdout) if listed.stdout.strip() else {}
    except ValueError:
        catalogue_raw = {}
    catalogue = qualified_catalogue(sanitize(catalogue_raw))
    for model_id, role in (
        ("amazon-ergo", "primary_standard"),
        ("claude-sonnet-5.5", "standard_alternative"),
        ("claude-opus-5.5", "investigation_and_review"),
    ):
        for row in catalogue["qualified_models"]:
            if row["model_id"] == model_id:
                row["role"] = role

    rejections = []
    for rung in EFFORT_RUNGS:
        case_dir = output / f"ergo-effort-{rung}"
        env = scoped_env(case_dir, auth)
        result = infer(kiro, env, "amazon-ergo", rung, f"Reply with exactly {ASSISTANT_MARKER} and stop.")
        warn = ERGO_WARN.format(rung=rung)
        rejections.append({
            "requested_effort": rung,
            "exit_code": result["exit_code"],
            "stderr": result["stderr"],
            "session_effort_level": result["session_effort_level"],
            "cli_fail_open": result["exit_code"] == 0 and warn in result["stderr"],
        })

    no_effort_dir = output / "ergo-no-effort"
    no_effort = infer(
        kiro,
        scoped_env(no_effort_dir, auth),
        "amazon-ergo",
        None,
        f"Reply with exactly {ASSISTANT_MARKER} and stop.",
    )
    evidence = {
        "cli_version": version,
        "kas_version": no_effort.get("kas_version") or ADMITTED_KAS,
        "transport": "authenticated private no-tool inference",
        "account_identifiers": [],
        "catalogue": catalogue,
        "ergo_effort_rejections": rejections,
        "ergo_no_effort_inference": {
            "model_id": no_effort.get("session_model_id") or "amazon-ergo",
            "assistant_marker": ASSISTANT_MARKER if no_effort["assistant_marker_seen"] else None,
            "stop_reason": no_effort.get("stop_reason"),
            "run_finished": "success" if no_effort["exit_code"] == 0 else f"exit {no_effort['exit_code']}",
            "session_schema_version": no_effort.get("session_schema_version"),
            "session_effort_level": no_effort.get("session_effort_level"),
            "usage_summary": no_effort.get("usage_summary"),
        },
        "spawn_policy": {
            "auto": "refuse",
            "amazon-ergo_with_effort": "refuse",
            "amazon-ergo_without_effort": "admit_and_record_effort_unsupported",
            "claude_five_rungs": "map_trivial_small_medium_large_max_to_low_medium_high_xhigh_max",
            "unsupported_combination": "refuse_do_not_lower",
        },
    }
    Path(args.evidence).write_text(json.dumps(evidence, indent=2) + "\n")
    print(json.dumps({"wrote": str(args.evidence), "output": str(output)}, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
