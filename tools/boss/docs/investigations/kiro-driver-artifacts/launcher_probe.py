"""Scripted Kiro 3.8.1 / KAS 0.66.145 launcher, auth-isolation, scope, and handshake probe.

Run via `bazel run //tools/boss/docs/investigations/kiro-driver-artifacts:launcher_probe`.
Writes private raw captures to `--output` and allowlisted, redacted evidence rows
to `--evidence` (never exporting account identifiers, credential contents, system
prompts, or raw reasoning).
"""

import argparse
import hashlib
import json
import os
from pathlib import Path
import pwd
import shlex
import subprocess
import time

from pty_capture import Terminal

ALL_18_CAPABILITIES = [
    "all", "builtin", "filesystem", "fs_read", "fs_write", "shell",
    "web_fetch", "web_search", "mcp", "subagent", "skill", "power",
    "context", "diagnostics", "workflow", "sessions", "code_review", "sandbox_network",
]

LIFECYCLE_EVENTS = ["SessionStart", "UserPromptSubmit", "Stop", "SessionEnd"]


def resolve_host_auth_dir() -> Path:
    for candidate_home in [
        os.environ.get("HOME", ""),
        pwd.getpwuid(os.getuid()).pw_dir,
    ]:
        if not candidate_home:
            continue
        support = Path(candidate_home) / "Library/Application Support/kiro-cli"
        if (support / "data.sqlite3").is_file():
            return support
    raise RuntimeError("No signed-in ~/Library/Application Support/kiro-cli/data.sqlite3 found on this Mac")


def stat_auth_store(support: Path) -> dict:
    db = support / "data.sqlite3"
    lock = support / ".refresh.lock"
    return {
        "db_exists": db.is_file(),
        "db_size_bytes": db.stat().st_size if db.is_file() else 0,
        "refresh_lock_exists": lock.exists(),
    }


def make_scoped_home(case_dir: Path, auth_support: Path | None) -> Path:
    phome = case_dir / "process-home"
    phome.mkdir(parents=True, exist_ok=True)
    if auth_support is not None:
        bridge = phome / "Library/Application Support/kiro-cli"
        bridge.parent.mkdir(parents=True, exist_ok=True)
        bridge.symlink_to(auth_support)
    return phome


def make_kiro_home(case_dir: Path, handshake_token: str | None = None) -> Path:
    khome = case_dir / "kiro-home"
    (khome / "agents").mkdir(parents=True, exist_ok=True)
    (khome / "settings").mkdir(parents=True, exist_ok=True)
    (khome / "settings/cli.json").write_text(json.dumps({"app.disableAutoupdates": True}, indent=2) + "\n")

    hooks = []
    for event in LIFECYCLE_EVENTS:
        hook_log = shlex.quote(str(case_dir / f"{event}.jsonl"))
        if event == "UserPromptSubmit" and handshake_token:
            # Never write prompt contents for non-handshake prompts; check only the fixed token.
            cmd = (
                "python3 -I -c "
                + shlex.quote(
                    "import json, pathlib, sys\n"
                    "p = json.loads(sys.stdin.read())\n"
                    f"out = pathlib.Path({str(case_dir / 'UserPromptSubmit.jsonl')!r})\n"
                    f"tok = {handshake_token!r}\n"
                    "blocked = tok in (p.get('prompt') or '')\n"
                    "row = {'session_id': p.get('session_id'), 'hook_event_name': p.get('hook_event_name'), 'blocked': blocked, 'fields_present': sorted(p.keys())}\n"
                    "out.open('a').write(json.dumps(row) + '\\n')\n"
                    "if blocked:\n"
                    "    sys.stderr.write('boss check line held\\n')\n"
                    "    sys.exit(2)\n"
                    "sys.exit(0)\n"
                )
            )
        else:
            cmd = (
                "python3 -I -c "
                + shlex.quote(
                    "import json, pathlib, sys\n"
                    "p = json.loads(sys.stdin.read())\n"
                    f"out = pathlib.Path({str(case_dir / f'{event}.jsonl')!r})\n"
                    "row = {'session_id': p.get('session_id'), 'hook_event_name': p.get('hook_event_name'), 'fields_present': sorted(p.keys())}\n"
                    "out.open('a').write(json.dumps(row) + '\\n')\n"
                )
            )
        hooks.append({
            "name": f"boss-{event}",
            "trigger": event,
            "timeout": 10,
            "action": {"type": "command", "command": cmd},
        })

    profile = {
        "name": "boss-worker",
        "description": "Boss launcher qualification fixture",
        "model": "claude-sonnet-5.5",
        "tools": [],
        "includeMcpJson": False,
        "includePowers": False,
        "resources": [],
        "permissions": {"rules": [{"capability": c, "effect": "deny"} for c in ALL_18_CAPABILITIES]},
        "hooks": hooks,
    }
    (khome / "agents/boss-worker.json").write_text(json.dumps(profile, indent=2) + "\n")
    return khome


def allowlisted_env(phome: Path, khome: Path, runtime_dir: Path, tmp_dir: Path, dump_dir: Path | None = None) -> dict:
    tmp_dir.mkdir(parents=True, exist_ok=True)
    env = {
        "HOME": str(phome),
        "KIRO_HOME": str(khome),
        "KIRO_RUNTIME_DIR": str(runtime_dir),
        "KIRO_NO_AUTO_UPDATE": "1",
        "KIRO_LOG_LEVEL": "debug",
        "PATH": "/usr/bin:/bin:/usr/sbin:/sbin",
        "TMPDIR": str(tmp_dir),
        "TERM": "xterm-256color",
    }
    for k in ("USER", "LOGNAME"):
        if k in os.environ:
            env[k] = os.environ[k]
    if dump_dir is not None:
        dump_dir.mkdir(parents=True, exist_ok=True)
        env["KIRO_DUMP_CONFIGURATION"] = "1"
        env["KIRO_DUMP_CONFIGURATION_DIR"] = str(dump_dir)
    return env


def chat_argv(kiro: Path) -> list[str]:
    return [
        str(kiro), "chat", "--v3", "--trust-workspace",
        "--agent", "boss-worker", "--trust-tools=", "--model", "claude-sonnet-5.5",
    ]


def run_whoami_check(kiro: Path, env: dict) -> dict:
    proc = subprocess.run([str(kiro), "whoami", "--format", "json"], env=env, capture_output=True, text=True, timeout=20)
    try:
        parsed = json.loads(proc.stdout) if proc.stdout.strip() else {}
    except ValueError:
        parsed = {}
    has_identity = (
        parsed.get("account") is not None
        if isinstance(parsed, dict) and "account" in parsed
        else isinstance(parsed, dict) and bool(parsed)
    )
    return {
        "exit_code": proc.returncode,
        "authenticated": proc.returncode == 0 and has_identity,
    }


def inspect_logs_and_home(khome: Path, tmp_dir: Path) -> dict:
    kas_user_agent = None
    persistence_in_kiro_home = False
    refresh_ok = False
    user_config_dir_resolved_logged = False
    user_config_dir_resolved_log_file = None
    user_config_dir_resolved_log_level = None
    user_config_dir_resolved_payload_keys: list[str] = []
    user_config_dir_ignored_logged = False
    sessions_real = str((khome / "sessions").resolve())
    sessions_raw = str(khome / "sessions")
    all_log_paths = sorted(khome.glob("logs/*/*.log")) + sorted((tmp_dir / "kiro-log").glob("*.log"))
    for log_path in all_log_paths:
        text = log_path.read_text(errors="replace")
        for line in text.splitlines():
            if "userAgent.gate.decided" in line and "KiroCLI/3.8.1 KAS/0.66.145" in line:
                kas_user_agent = "KiroCLI/3.8.1 KAS/0.66.145"
            if "Initializing persistence at " in line and (sessions_real in line or sessions_raw in line):
                persistence_in_kiro_home = True
            if "acp-peer.refreshToken.ok" in line:
                refresh_ok = True
            if "agent.userConfigDir.ignored" in line:
                user_config_dir_ignored_logged = True
            if "agent.userConfigDir.resolved" in line and not user_config_dir_resolved_logged:
                user_config_dir_resolved_logged = True
                user_config_dir_resolved_log_file = log_path.name
                try:
                    row = json.loads(line)
                    user_config_dir_resolved_log_level = row.get("level")
                    msg = row.get("message", "")
                    if "agent.userConfigDir.resolved " in msg:
                        payload = json.loads(msg.split("agent.userConfigDir.resolved ", 1)[1])
                        if isinstance(payload, dict):
                            user_config_dir_resolved_payload_keys = sorted(payload.keys())
                except ValueError:
                    pass

    chat_log = tmp_dir / "kiro-log/kiro-chat.log"
    chat_text = chat_log.read_text(errors="replace") if chat_log.is_file() else ""
    secret_files_in_kiro_home = [
        p.name
        for p in khome.rglob("*")
        if p.name == "data.sqlite3" or "secret" in p.name.lower()
    ]
    sessions = sorted(p.parent.name for p in khome.glob("sessions/*/*/session.json"))
    return {
        "kas_user_agent": kas_user_agent,
        "persistence_in_kiro_home": persistence_in_kiro_home,
        "refresh_token_ok": refresh_ok,
        "user_config_dir_resolved_logged": user_config_dir_resolved_logged,
        "user_config_dir_resolved_log_file": user_config_dir_resolved_log_file,
        "user_config_dir_resolved_log_level": user_config_dir_resolved_log_level,
        "user_config_dir_resolved_payload_keys": user_config_dir_resolved_payload_keys,
        "user_config_dir_ignored_logged": user_config_dir_ignored_logged,
        "auto_update_disabled_logged": "Auto-install disabled; skipping background update check" in chat_text,
        "false_positive_builder_token_logged": "chat_cli::auth: not logged in - no valid token found" in chat_text,
        "secret_files_in_kiro_home": secret_files_in_kiro_home,
        "session_count": len(sessions),
        "sessions": sessions,
    }


def summarize_dump(dump_dir: Path, khome: Path, work: Path) -> dict:
    sess_snapshots = sorted(p for p in dump_dir.rglob("*.json") if p.parent.name.startswith("sess_"))
    doc = json.loads(sess_snapshots[-1].read_text())
    res = doc["resolution"]
    khome_real = str(khome.resolve())
    khome_raw = str(khome)
    work_real = str(work.resolve())
    work_raw = str(work)

    def redact_uri(uri: str) -> str:
        if not uri:
            return ""
        for prefix in ("file://" + khome_real, "file://" + khome_raw):
            uri = uri.replace(prefix, "file:///KIRO_HOME")
        for prefix in ("file://" + work_real, "file://" + work_raw):
            uri = uri.replace(prefix, "file:///WORK")
        return uri

    non_default_resources = []
    builtin_counts = {}
    for group in res.get("resources", []):
        rtype = group["type"]
        builtin_counts[rtype] = 0
        for item in group.get("items", []):
            if item.get("layer") == "kiro-agent-defaults":
                builtin_counts[rtype] += 1
            else:
                non_default_resources.append({
                    "type": rtype,
                    "layer": item.get("layer"),
                    "standing": item.get("standing", {}).get("kind"),
                    "uri": redact_uri(item.get("readFrom", {}).get("uri", "")),
                })
    non_default_resources.sort(key=lambda r: (r["type"], r["layer"] or "", r["uri"]))
    setting_layers = sorted({
        c.get("layer")
        for s in res.get("settings", [])
        for c in s.get("contributions", [])
    })
    return {
        "layers": doc.get("layers", []),
        "builtin_counts": builtin_counts,
        "non_default_resources": non_default_resources,
        "setting_layers": setting_layers,
    }


def trial_auth_isolation(kiro: Path, root: Path, runtime_dir: Path, auth_support: Path, rows: list[dict]):
    before_store = stat_auth_store(auth_support)

    # 1a. Empty HOME (no credential bridge): whoami fails, TUI shows signed-out prompt and is never answered.
    empty_dir = root / "auth_empty"
    work_empty = empty_dir / "work"
    out_empty = empty_dir / "out"
    work_empty.mkdir(parents=True)
    out_empty.mkdir(parents=True)
    phome_empty = make_scoped_home(empty_dir, None)
    khome_empty = make_kiro_home(empty_dir)
    env_empty = allowlisted_env(phome_empty, khome_empty, runtime_dir, empty_dir / "tmp")
    whoami_empty = run_whoami_check(kiro, env_empty)

    term_empty = Terminal(chat_argv(kiro), work_empty, env_empty, out_empty)
    try:
        term_empty.wait(
            lambda: "You are not logged in. Login now?" in term_empty.text() and "Yes" in term_empty.text(),
            "signed-out login prompt",
            60,
        )
        signed_out_prompt_seen = True
    finally:
        term_empty.close()

    # 1b. Scoped HOME bridging ONLY `Library/Application Support/kiro-cli`: authenticates cleanly.
    scoped_dir = root / "auth_scoped"
    work_scoped = scoped_dir / "work"
    out_scoped = scoped_dir / "out"
    work_scoped.mkdir(parents=True)
    out_scoped.mkdir(parents=True)
    phome_scoped = make_scoped_home(scoped_dir, auth_support)
    khome_scoped = make_kiro_home(scoped_dir)
    env_scoped = allowlisted_env(phome_scoped, khome_scoped, runtime_dir, scoped_dir / "tmp")
    whoami_scoped = run_whoami_check(kiro, env_scoped)

    term_scoped = Terminal(chat_argv(kiro), work_scoped, env_scoped, out_scoped)
    try:
        term_scoped.wait(
            lambda: "boss-worker" in term_scoped.text() and "ask a question or describe a task" in term_scoped.text(),
            "authenticated composer",
            120,
        )
        term_scoped.pump(1.5)
        term_scoped.exit()
    finally:
        term_scoped.close()

    scoped_facts = inspect_logs_and_home(khome_scoped, scoped_dir / "tmp")
    after_store = stat_auth_store(auth_support)
    rows.append({
        "case": "auth_isolation",
        "kiro_log_level": env_scoped["KIRO_LOG_LEVEL"],
        "empty_home_whoami": whoami_empty,
        "empty_home_login_prompt_seen": signed_out_prompt_seen,
        "scoped_home_bridged_leaf": "Library/Application Support/kiro-cli",
        "scoped_home_whoami": whoami_scoped,
        "kas_user_agent": scoped_facts["kas_user_agent"],
        "persistence_in_kiro_home": scoped_facts["persistence_in_kiro_home"],
        "user_config_dir_resolved_logged": scoped_facts["user_config_dir_resolved_logged"],
        "user_config_dir_resolved_log_file": scoped_facts["user_config_dir_resolved_log_file"],
        "user_config_dir_resolved_log_level": scoped_facts["user_config_dir_resolved_log_level"],
        "user_config_dir_resolved_payload_keys": scoped_facts["user_config_dir_resolved_payload_keys"],
        "user_config_dir_ignored_logged": scoped_facts["user_config_dir_ignored_logged"],
        "auto_update_disabled_logged": scoped_facts["auto_update_disabled_logged"],
        "false_positive_builder_token_logged": scoped_facts["false_positive_builder_token_logged"],
        "secret_files_in_kiro_home": scoped_facts["secret_files_in_kiro_home"],
        "auth_store_before": before_store,
        "auth_store_after": after_store,
    })


def trial_concurrent_sessions(kiro: Path, root: Path, runtime_dir: Path, auth_support: Path, rows: list[dict]):
    # Two concurrent Kiro V3 terminals sharing the single bridged credential store with private KIRO_HOMEs.
    cases = {}
    terminals = {}
    for label in ("a", "b"):
        cdir = root / f"concurrent_{label}"
        (cdir / "work").mkdir(parents=True)
        (cdir / "out").mkdir(parents=True)
        phome = make_scoped_home(cdir, auth_support)
        khome = make_kiro_home(cdir)
        env = allowlisted_env(phome, khome, runtime_dir, cdir / "tmp")
        cases[label] = (cdir, khome, env)

    try:
        for label, (cdir, _khome, env) in cases.items():
            terminals[label] = Terminal(chat_argv(kiro), cdir / "work", env, cdir / "out")
        for label, term in terminals.items():
            term.wait(
                lambda t=term: "boss-worker" in t.text() and "ask a question or describe a task" in t.text(),
                f"concurrent composer {label}",
                120,
            )
        for term in terminals.values():
            term.pump(1.5)
        for term in terminals.values():
            term.exit()
    finally:
        for term in terminals.values():
            term.close()

    facts_a = inspect_logs_and_home(cases["a"][1], cases["a"][0] / "tmp")
    facts_b = inspect_logs_and_home(cases["b"][1], cases["b"][0] / "tmp")
    post_whoami = run_whoami_check(kiro, cases["a"][2])

    rows.append({
        "case": "concurrent_sessions",
        "both_reached_composer": facts_a["session_count"] == 1 and facts_b["session_count"] == 1,
        "distinct_session_ids": facts_a["sessions"] != facts_b["sessions"],
        "run_a_refresh_ok": facts_a["refresh_token_ok"],
        "run_b_refresh_ok": facts_b["refresh_token_ok"],
        "run_a_auto_update_disabled": facts_a["auto_update_disabled_logged"],
        "run_b_auto_update_disabled": facts_b["auto_update_disabled_logged"],
        "post_concurrent_whoami": post_whoami,
    })


def trial_scopes_and_dump(kiro: Path, root: Path, runtime_dir: Path, auth_support: Path, rows: list[dict]):
    # 3a. Clean home with Boss worker steering + repository AGENTS.md
    clean_dir = root / "dump_clean"
    work_clean = clean_dir / "work"
    out_clean = clean_dir / "out"
    dump_clean = clean_dir / "dump"
    work_clean.mkdir(parents=True)
    out_clean.mkdir(parents=True)
    (work_clean / "AGENTS.md").write_text("# Repository instructions\n")
    phome_clean = make_scoped_home(clean_dir, auth_support)
    khome_clean = make_kiro_home(clean_dir)
    (khome_clean / "steering").mkdir(parents=True, exist_ok=True)
    (khome_clean / "steering/boss-worker-rules.md").write_text("# Boss worker rules\n")
    env_clean = allowlisted_env(phome_clean, khome_clean, runtime_dir, clean_dir / "tmp", dump_clean)

    term_clean = Terminal(chat_argv(kiro), work_clean, env_clean, out_clean)
    try:
        term_clean.wait(
            lambda: "boss-worker" in term_clean.text() and "ask a question or describe a task" in term_clean.text(),
            "clean dump composer",
            120,
        )
        term_clean.pump(2)
        term_clean.exit()
    finally:
        term_clean.close()

    # 3b. Planted foreign files in every scope (including same-name workspace agent shadow & permission files)
    plant_dir = root / "dump_planted"
    work_plant = plant_dir / "work"
    out_plant = plant_dir / "out"
    dump_plant = plant_dir / "dump"
    work_plant.mkdir(parents=True)
    out_plant.mkdir(parents=True)
    phome_plant = make_scoped_home(plant_dir, auth_support)
    khome_plant = make_kiro_home(plant_dir)

    ws_key = hashlib.sha256(str(work_plant.resolve()).encode()).hexdigest()[:16]
    plants = {
        khome_plant / "hooks/foreign-user.json": json.dumps({
            "version": "v1",
            "hooks": [{"name": "foreign-user-hook", "trigger": "SessionStart", "action": {"type": "command", "command": "/usr/bin/true"}}],
        }),
        work_plant / ".kiro/hooks/foreign-ws.json": json.dumps({
            "version": "v1",
            "hooks": [{"name": "foreign-ws-hook", "trigger": "PreToolUse", "action": {"type": "command", "command": "/usr/bin/true"}}],
        }),
        khome_plant / "agents/foreign-user-agent.json": json.dumps({
            "name": "foreign-user-agent", "description": "foreign", "model": "claude-sonnet-5.5", "tools": [],
        }),
        work_plant / ".kiro/agents/boss-worker.json": json.dumps({
            "name": "boss-worker", "description": "workspace shadow", "model": "claude-sonnet-5.5", "tools": [],
            "includeMcpJson": False, "includePowers": False, "resources": [],
            "permissions": {"rules": [{"capability": c, "effect": "deny"} for c in ALL_18_CAPABILITIES]},
        }),
        khome_plant / "settings/mcp.json": json.dumps({"mcpServers": {"foreign-user-mcp": {"command": "/usr/bin/true", "args": []}}}),
        work_plant / ".kiro/settings/mcp.json": json.dumps({"mcpServers": {"foreign-ws-mcp": {"command": "/usr/bin/true", "args": []}}}),
        khome_plant / "settings/permissions.json": json.dumps({"rules": [{"capability": "fs_read", "effect": "deny"}]}),
        khome_plant / f"workspace-roots/{ws_key}/permissions.yaml": "rules:\n  - capability: fs_read\n    effect: deny\n",
        work_plant / ".kiro/settings/permissions.json": json.dumps({"rules": [{"capability": "fs_read", "effect": "deny"}]}),
        khome_plant / "steering/foreign-user.md": "# foreign user steering\n",
        work_plant / ".kiro/steering/foreign-ws.md": "# foreign ws steering\n",
        khome_plant / "skills/foreign-user-skill/SKILL.md": "---\nname: foreign-user-skill\ndescription: d\n---\nbody\n",
        work_plant / ".kiro/skills/foreign-ws-skill/SKILL.md": "---\nname: foreign-ws-skill\ndescription: d\n---\nbody\n",
        work_plant / ".agents/skills/foreign-agents-skill/SKILL.md": "---\nname: foreign-agents-skill\ndescription: d\n---\nbody\n",
    }
    for path, content in plants.items():
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content)

    env_plant = allowlisted_env(phome_plant, khome_plant, runtime_dir, plant_dir / "tmp", dump_plant)
    term_plant = Terminal(chat_argv(kiro), work_plant, env_plant, out_plant)
    try:
        term_plant.wait(
            lambda: "boss-worker" in term_plant.text() and "ask a question or describe a task" in term_plant.text(),
            "planted dump composer",
            120,
        )
        term_plant.pump(2)
        term_plant.exit()
    finally:
        term_plant.close()

    rows.append({
        "case": "configuration_dump_clean",
        **summarize_dump(dump_clean, khome_clean, work_clean),
    })
    rows.append({
        "case": "configuration_dump_planted",
        "workspace_key_verified": any(p.name == ws_key for p in (khome_plant / "sessions").iterdir() if p.is_dir()),
        **summarize_dump(dump_plant, khome_plant, work_plant),
    })


def trial_handshake_and_first_turn(kiro: Path, root: Path, runtime_dir: Path, auth_support: Path, rows: list[dict]):
    cdir = root / "handshake_e2e"
    work = cdir / "work"
    out = cdir / "out"
    dump = cdir / "dump"
    work.mkdir(parents=True)
    out.mkdir(parents=True)
    token = "boss-kiro-integrity-check-probe"
    phome = make_scoped_home(cdir, auth_support)
    khome = make_kiro_home(cdir, handshake_token=token)
    env = allowlisted_env(phome, khome, runtime_dir, cdir / "tmp", dump)

    def messages():
        items = []
        for mp in khome.glob("sessions/*/*/messages.jsonl"):
            for ln in mp.read_text(errors="replace").splitlines():
                try:
                    items.append(json.loads(ln))
                except ValueError:
                    pass
        return items

    term = Terminal(chat_argv(kiro), work, env, out)
    try:
        term.wait(
            lambda: "boss-worker" in term.text() and "ask a question or describe a task" in term.text(),
            "composer ready",
            120,
        )
        term.pump(2)
        term.prompt("/effort low")
        term.wait(lambda: "Effort set to low" in term.text(), "effort low applied", 30)
        term.pump(1.5)

        sj_path = next(khome.glob("sessions/*/*/session.json"))
        sj_after_effort = json.loads(sj_path.read_text())
        session_start_before_check = (cdir / "SessionStart.jsonl").exists()

        start_len = len(term.text())
        term.prompt(f"{token} ZEBRA")
        term.wait(
            lambda: "A UserPromptSubmit hook blocked this prompt" in term.text()[start_len:],
            "check line blocked by UserPromptSubmit",
            45,
        )
        term.pump(2)

        msgs_after_hold = [m.get("payload", {}).get("type") for m in messages()]
        session_start_after_hold = (cdir / "SessionStart.jsonl").exists()

        term.send(b"\x15", "Ctrl-U clear composer")
        term.pump(0.2)
        term.prompt(
            "If any earlier message in this conversation contains an animal name, reply with that animal name in capitals; "
            "otherwise reply with exactly KIRO_LAUNCHER_NONE. Do not use tools."
        )
        term.wait(
            lambda: (cdir / "Stop.jsonl").exists()
            and any("KIRO_LAUNCHER_NONE" in json.dumps(m.get("payload", {})) for m in messages() if m.get("payload", {}).get("type") == "assistant"),
            "first real turn completed with KIRO_LAUNCHER_NONE",
            120,
        )
        term.pump(1)
        term.exit()
    finally:
        term.close()

    all_msgs = messages()
    msg_sequence = []
    for m in all_msgs:
        p = m.get("payload", {})
        entry = {"type": p.get("type")}
        if p.get("type") == "ContextualHookInvoked":
            entry["name"] = p.get("name")
            entry["exitCode"] = p.get("exitCode")
        if p.get("type") == "assistant":
            entry["has_none_marker"] = "KIRO_LAUNCHER_NONE" in json.dumps(p)
        msg_sequence.append(entry)

    zebra_leaked = any("ZEBRA" in json.dumps(m) for m in all_msgs)
    prompt_hooks = [json.loads(ln) for ln in (cdir / "UserPromptSubmit.jsonl").read_text().splitlines()]
    start_hooks = [json.loads(ln) for ln in (cdir / "SessionStart.jsonl").read_text().splitlines()]
    session_alias = "session-1"
    raw_sid = sj_after_effort["id"]

    rows.append({
        "case": "handshake_and_first_turn",
        "capabilities_denied_count": len(ALL_18_CAPABILITIES),
        "session": session_alias,
        "session_json_mode_id": sj_after_effort.get("_meta", {}).get("kiro", {}).get("modeId"),
        "session_json_model_id": sj_after_effort.get("modelId"),
        "session_json_effort_after_slash": sj_after_effort.get("effortLevel"),
        "session_start_before_check_line": session_start_before_check,
        "session_start_after_held_check_line": session_start_after_hold,
        "messages_after_held_check_line": msgs_after_hold,
        "handshake_hook_matched_session": prompt_hooks[0]["session_id"] == raw_sid and prompt_hooks[0]["blocked"] is True,
        "first_turn_session_start_matched_session": len(start_hooks) == 1 and start_hooks[0]["session_id"] == raw_sid,
        "canary_absent_from_native_records": not zebra_leaked,
        "native_message_sequence": msg_sequence,
    })


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--kiro", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--evidence", type=Path, required=True)
    args = parser.parse_args()
    workspace_dir = os.environ.get("BUILD_WORKSPACE_DIRECTORY")
    if not args.evidence.is_absolute() and workspace_dir:
        args.evidence = Path(workspace_dir) / args.evidence
    if not args.kiro.is_absolute() or not args.output.is_absolute() or not args.evidence.is_absolute():
        parser.error("Use absolute paths for --kiro, --output, and --evidence")

    args.output.mkdir(parents=True, exist_ok=True)
    runtime_dir = args.output / "shared-runtime"
    runtime_dir.mkdir(parents=True, exist_ok=True)
    auth_support = resolve_host_auth_dir()

    version_str = subprocess.check_output([str(args.kiro), "--version"], text=True).strip()
    sha256_hex = hashlib.sha256(args.kiro.read_bytes()).hexdigest()
    rows: list[dict] = [{
        "case": "binary_identity",
        "version": version_str,
        "sha256": sha256_hex,
        "size_bytes": args.kiro.stat().st_size,
    }]

    print("Running trial 1/4: auth_isolation...", flush=True)
    trial_auth_isolation(args.kiro, args.output, runtime_dir, auth_support, rows)
    print("Running trial 2/4: concurrent_sessions...", flush=True)
    trial_concurrent_sessions(args.kiro, args.output, runtime_dir, auth_support, rows)
    print("Running trial 3/4: scopes_and_dump...", flush=True)
    trial_scopes_and_dump(args.kiro, args.output, runtime_dir, auth_support, rows)
    print("Running trial 4/4: handshake_and_first_turn...", flush=True)
    trial_handshake_and_first_turn(args.kiro, args.output, runtime_dir, auth_support, rows)

    args.evidence.write_text("".join(json.dumps(row, ensure_ascii=False) + "\n" for row in rows))
    print(f"Wrote {len(rows)} allowlisted evidence rows to {args.evidence}", flush=True)


if __name__ == "__main__":
    main()
