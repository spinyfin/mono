"""Dry walkthrough and fixture validation for the Azure Spot Linux runbook path.

Extracts executable Python snippets directly from ``ci-worker-runbook.md`` (no
duplicated logic) and exercises every normal branch and fail-closed refusal
against synthetic fixtures inside ``TEST_TMPDIR``, with no network or host
access.
"""

from __future__ import annotations

import hashlib
import http.client
import http.server
import importlib.util
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import types
import unittest
from unittest import mock

from fake_commands import write_fake_command
from runbook_snippets import Step, extract_python_heredocs, load_runbook, step_code_texts
import serve

GIB = 1024 ** 3
RUNBOOK_DIR = Path(__file__).resolve().parent
NATIVELINK_DIR = RUNBOOK_DIR.parent / "nativelink"


def _extract_installed_script(step: Step, path: str) -> str:
    """Return the body the step writes to ``path``.

    The scripts are extracted, not installed by bash: macOS bash writes heredocs to
    /tmp, which the test sandbox denies.
    """
    match = re.search(re.escape(path) + r"\"? <<'SH'\n(.*?)\nSH\n", "\n".join(step_code_texts(step)), re.DOTALL)
    assert match is not None, f"step {step.id} does not install {path}"
    return match.group(1) + "\n"


def _load_release_config() -> types.ModuleType:
    release_dir = str(NATIVELINK_DIR / "release")
    sys.path.insert(0, release_dir)
    try:
        import config
    finally:
        sys.path.remove(release_dir)
    return config


def _platform_properties(worker_json5: str, parse_json5) -> dict[str, str]:
    properties = parse_json5(worker_json5)["workers"][0]["local"]["platform_properties"]
    return {key: entry["values"][0] for key, entry in properties.items()}


def _load_module_from_source(name: str, source: str, temp_dir: Path) -> types.ModuleType:
    script_path = temp_dir / f"{name}.py"
    script_path.write_text(source, encoding="utf-8")
    spec = importlib.util.spec_from_file_location(name, script_path)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class RunbookAuditAndInteractiveWalkthroughTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.runbook_path = RUNBOOK_DIR / "ci-worker-runbook.md"
        cls.rb = load_runbook(cls.runbook_path)

    def test_spot_prerequisites_precede_consumers(self) -> None:
        for host in self.rb.hosts.values():
            if host.cls != "azure-spot":
                continue
            ids = [step.id for step in self.rb.steps_for(host)]
            for prerequisite, consumer in (
                ("a16", "a17"), ("a17", "a18"), ("a18", "a19"), ("a19", "a20"), ("a20", "a15"), ("a15", "b7"),
                ("b7", "e8"), ("e9", "e10"), ("e10", "j20"),
                ("f11", "j23"), ("j23", "j24"), ("e8", "e9"), ("e9", "j24"),
                ("j24", "j26"), ("j26", "j25"), ("j25", "j27"), ("j27", "l7"), ("l7", "l9"),
            ):
                self.assertLess(ids.index(prerequisite), ids.index(consumer))

    def test_azure_spot_targets_two_hosts_with_single_vm_gate_and_no_agent_or_prod_mutations(self) -> None:
        spot_hosts = [h for h in self.rb.hosts.values() if h.cls == "azure-spot"]
        self.assertEqual(len(spot_hosts), 2)
        first, second = spot_hosts

        exporter_path = NATIVELINK_DIR / "worker-slots-exporter.py"
        exporter_spec = importlib.util.spec_from_file_location("worker_slots_exporter", exporter_path)
        assert exporter_spec is not None and exporter_spec.loader is not None
        exporter_mod = importlib.util.module_from_spec(exporter_spec)
        exporter_spec.loader.exec_module(exporter_mod)
        metrics = exporter_mod.render_workers([
            {"id": f"{first.name}-1111", "max_inflight_tasks": 8, "running_actions": 1,
             "is_paused": False, "is_draining": False, "platform_properties": {"OSFamily": "linux"}},
            {"id": f"{second.name}-2222", "max_inflight_tasks": 8, "running_actions": 0,
             "is_paused": False, "is_draining": False, "platform_properties": {"OSFamily": "linux"}},
        ])
        self.assertIn(f'nativelink_pool_worker_slots{{host="{first.name}",os="linux"}} 8', metrics)
        self.assertIn(f'nativelink_pool_worker_slots{{host="{second.name}",os="linux"}} 8', metrics)
        self.assertNotIn('host="unknown"', metrics)

        first_ids = [s.id for s in self.rb.steps_for(first)]
        second_ids = [s.id for s in self.rb.steps_for(second)]
        only_first = [sid for sid in first_ids if sid not in second_ids]
        self.assertEqual(len(only_first), 1, "expected exactly one single-VM soak gate on first Spot host")
        self.assertEqual([sid for sid in first_ids if sid != only_first[0]], second_ids)

        forbidden_snippets = (
            "apt-get install -y buildkite-agent",
            "/etc/buildkite-agent/buildkite-agent.cfg",
            "gh ssh-key add",
            "NATIVELINK_DEPLOY_KNOWN_HOSTS",
            "NL_HEALTH_EXPECTED_WORKERS=",
            "doc['hosts'].append(host)",
        )
        for host_obj in spot_hosts:
            for step in self.rb.steps_for(host_obj):
                for code in step_code_texts(step):
                    for bad in forbidden_snippets:
                        self.assertNotIn(
                            bad,
                            code,
                            f"Spot host {host_obj.name} step {step.id} contains forbidden mutation {bad!r}",
                        )

    def test_interactive_http_walkthrough_for_spot_and_local_hosts(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            app = serve.App(self.runbook_path, serve.StateStore(Path(tmp) / "state"))
            server = serve.make_server(app, 0)
            port = server.server_address[1]
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            self.addCleanup(thread.join, 5)
            self.addCleanup(server.server_close)
            self.addCleanup(server.shutdown)

            def req(method: str, path: str, body: dict | None = None) -> tuple[int, str]:
                conn = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
                try:
                    payload = json.dumps(body) if body is not None else None
                    headers = {"Content-Type": "application/json"} if payload else {}
                    conn.request(method, path, body=payload, headers=headers)
                    resp = conn.getresponse()
                    return resp.status, resp.read().decode("utf-8")
                finally:
                    conn.close()

            spot_hosts = [h for h in self.rb.hosts.values() if h.cls == "azure-spot"]
            local_linux = next(h for h in self.rb.hosts.values() if h.cls == "beelink-ser")
            first, second = spot_hosts

            status, raw = req("GET", "/api/hosts")
            self.assertEqual(status, 200)
            listed = {entry["name"]: entry for entry in json.loads(raw)["hosts"]}
            self.assertEqual(listed[first.name]["class"], "azure-spot")
            self.assertEqual(listed[second.name]["class"], "azure-spot")

            # Spot HTML page hides macOS and Buildkite agent sections while keeping Section N9 reference.
            status, page = req("GET", f"/?host={first.name}")
            self.assertEqual(status, 200)
            self.assertNotIn('<h3 id="macos">macOS</h3>', page)
            self.assertNotIn('id="h-github-access"', page)
            self.assertNotIn('id="i-buildkite-agents"', page)
            self.assertIn("N9.", page)
            self.assertNotIn("&lt;host&gt;", page)

            # Local Linux HTML page never shows any Azure Spot step.
            status, local_page = req("GET", f"/?host={local_linux.name}")
            self.assertEqual(status, 200)
            spot_only = [
                s.id for s in self.rb.steps_for(first)
                if local_linux.name not in s.hosts
            ]
            self.assertTrue(spot_only)
            for sid in spot_only:
                self.assertNotIn(f'data-id="{sid}"', local_page)

            # Local-only Buildkite agent steps return 404 on Azure Spot hosts.
            local_only = next(
                s.id for s in self.rb.steps_for(local_linux)
                if first.name not in s.hosts
            )
            status, err_raw = req("POST", f"/api/tick/{first.name}/{local_only}", {"by": "agent"})
            self.assertEqual(status, 404)
            self.assertIn("does not apply", json.loads(err_raw)["error"])

            # Single-VM soak gate ticks on first Spot host and 404s on second Spot host.
            first_ids = {s.id for s in self.rb.steps_for(first)}
            second_ids = {s.id for s in self.rb.steps_for(second)}
            gate_id = next(iter(first_ids - second_ids))
            status, ok_raw = req("POST", f"/api/tick/{first.name}/{gate_id}", {"by": "human"})
            self.assertEqual(status, 200)
            self.assertTrue(json.loads(ok_raw)["done"])
            status, err2_raw = req("POST", f"/api/tick/{second.name}/{gate_id}", {"by": "human"})
            self.assertEqual(status, 404)
            self.assertIn("does not apply", json.loads(err2_raw)["error"])


class AzureSpotScriptFixturesTest(unittest.TestCase):
    """Execute the actual Python snippets from ci-worker-runbook.md against fixtures."""

    @classmethod
    def setUpClass(cls) -> None:
        cls.rb = load_runbook(RUNBOOK_DIR / "ci-worker-runbook.md")

    def setUp(self) -> None:
        self.tmp_obj = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp_obj.cleanup)
        self.tmp = Path(self.tmp_obj.name)

    def _step_by_marker(self, marker: str) -> Step:
        matches = [
            step for step in self.rb.steps
            if any(marker in code for code in step_code_texts(step))
        ]
        self.assertEqual(len(matches), 1, f"expected 1 step containing {marker!r}, got {len(matches)}")
        return matches[0]

    def _step_tail(self, step_id: str, start: str) -> str:
        """Return the step's own commands from the line beginning ``start`` to the end of that block."""
        step = next(step for step in self.rb.steps if step.id == step_id)
        matches = [code[code.index(start):] for code in step_code_texts(step) if start in code]
        self.assertEqual(len(matches), 1, f"expected one {step_id} block containing {start!r}")
        return matches[0]

    def _run_with_fake_clock(self, code: str, **env: str) -> tuple[subprocess.CompletedProcess[str], int]:
        """Run ``code`` with ``sleep`` advancing bash's ``SECONDS`` instead of waiting.

        Returns the result and the number of seconds the commands slept.
        """
        log = self.tmp / "slept.log"
        log.write_text("")
        for counter in self.tmp.glob("*.calls"):
            counter.unlink()
        clock = 'sleep() { SECONDS=$((SECONDS + $1)); echo "$1" >> "$SLEEP_LOG"; }\n'
        result = self._run_bash(clock + code, SLEEP_LOG=str(log), **env)
        return result, sum(int(line) for line in log.read_text().split())

    def test_reporter_check_waits_for_a_late_reporter_within_a_bound(self) -> None:
        code = 'ts_ip=100.90.0.11\n' + self._step_tail("j22", "systemctl --user enable --now")
        self._fake_command("systemctl", "")
        self._fake_command("curl", """
with open(os.environ["HOME"] + "/curl.calls", "a+") as f:
    f.write("x")
    f.seek(0)
    calls = len(f.read())
if calls <= int(os.environ["FAILURES"]):
    sys.exit(7)
print("REPORTER_ANSWER")
""")

        for failures in ("0", "5"):
            result, _ = self._run_with_fake_clock(code, FAILURES=failures)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("REPORTER_ANSWER", result.stdout)

        never, slept = self._run_with_fake_clock(code, FAILURES="1000")
        self.assertNotEqual(never.returncode, 0)
        self.assertIn("did not answer", never.stderr)
        self.assertLessEqual(slept, 16)

    def test_worker_must_be_installed_disabled_and_inactive_before_admission(self) -> None:
        code = self._step_tail("j23", 'test "$(systemctl')
        # Like systemd, ``is-enabled``/``is-active`` exit non-zero for a disabled, stopped unit,
        # and ``show`` succeeds even for a unit that does not exist.
        self._fake_command("systemctl", """
state = {"UnitFileState": os.environ["UNIT_FILE_STATE"], "ActiveState": os.environ["ACTIVE_STATE"]}
if "show" in sys.argv:
    for name in sys.argv[sys.argv.index("-p") + 1].split(","):
        print(state[name] if "--value" in sys.argv else f"{name}={state[name]}")
    sys.exit(0)
value = state["UnitFileState" if "is-enabled" in sys.argv else "ActiveState"]
print(value)
sys.exit(0 if value in ("enabled", "active") else 1)
""")

        for unit_file, active, passes in (
            ("disabled", "inactive", True),
            ("enabled", "inactive", False),
            ("disabled", "active", False),
            ("enabled", "active", False),
            ("disabled", "failed", False),
            ("", "inactive", False),  # missing unit
        ):
            with self.subTest(unit_file=unit_file, active=active):
                result = self._run_bash(code, UNIT_FILE_STATE=unit_file, ACTIVE_STATE=active)
                self.assertEqual(result.returncode == 0, passes, result.stderr)

    def test_j23_treats_sigterm_exit_143_as_clean_stop_but_rejects_real_failures(self) -> None:
        base_unit = (NATIVELINK_DIR / "headcrash-worker/nativelink-worker.service").read_text()
        j23_step = next(step for step in self.rb.steps if step.id == "j23")
        j23_script = "\n".join(step_code_texts(j23_step))
        dropin_match = re.search(
            r"70-spot-ephemeral\.conf\"\s*<<'EOF'\n(.*?)\nEOF",
            j23_script,
            re.DOTALL,
        )
        self.assertIsNotNone(dropin_match, "J23 must write 70-spot-ephemeral.conf")

        def parse_service_section(text: str) -> dict[str, str]:
            section: str | None = None
            values: dict[str, str] = {}
            for raw in text.splitlines():
                line = raw.strip()
                if not line or line.startswith("#"):
                    continue
                if line.startswith("[") and line.endswith("]"):
                    section = line[1:-1]
                elif section == "Service" and "=" in line:
                    key, value = line.split("=", 1)
                    values[key.strip()] = value.strip()
            return values

        effective = {
            **parse_service_section(base_unit),
            **parse_service_section(dropin_match.group(1)),
        }
        success_statuses = set(effective.get("SuccessExitStatus", "").split())
        prevent_restart = set(effective.get("RestartPreventExitStatus", "").split())
        self.assertIn("143", success_statuses)
        self.assertNotIn("78", success_statuses)
        self.assertEqual(effective.get("Restart"), "always")
        self.assertIn("78", prevent_restart)

        j23_tail = self._step_tail("j23", "systemctl --user disable --now")
        self.assertNotIn("reset-failed", j23_tail)
        # Stub check-ephemeral-ready.py so the tail reaches the state assertions.
        check_script = self.tmp / "nativelink/check-ephemeral-ready.py"
        check_script.parent.mkdir(parents=True, exist_ok=True)
        check_script.write_text("#!/bin/sh\nexit 0\n")
        check_script.chmod(0o755)
        self._fake_command("systemctl", """
success_statuses = set(os.environ["SUCCESS_EXIT_STATUS"].split())
exit_status = os.environ["EXIT_STATUS"]
state = {"UnitFileState": "disabled", "ActiveState": "inactive" if exit_status in ("0", *success_statuses) else "failed"}
if "disable" in sys.argv:
    sys.exit(0)
if "show" in sys.argv:
    for name in sys.argv[sys.argv.index("-p") + 1].split(","):
        print(state[name] if "--value" in sys.argv else f"{name}={state[name]}")
    sys.exit(0)
sys.exit(1)
""")

        for exit_status, passes in (
            ("0", True),
            ("143", True),   # clean SIGTERM stop
            ("78", False),   # fail-closed configuration/admission refusal
            ("1", False),    # unexpected error exit
            ("139", False),  # SIGSEGV crash (128+11)
        ):
            with self.subTest(exit_status=exit_status):
                result = self._run_bash(
                    j23_tail,
                    EXIT_STATUS=exit_status,
                    SUCCESS_EXIT_STATUS=" ".join(sorted(success_statuses)),
                )
                self.assertEqual(result.returncode == 0, passes, result.stderr)
                if not passes:
                    self.assertIn("ActiveState=failed", result.stderr)

    def test_worker_start_waits_for_a_registration_from_this_start(self) -> None:
        self._fake_command("systemctl", """
if "show" in sys.argv:
    print("current-start")
""")
        # The journal always holds a registration from an earlier start.
        self._fake_command("journalctl", """
with open(os.environ["HOME"] + "/journalctl.calls", "a+") as f:
    f.write("x")
    f.seek(0)
    calls = len(f.read())
matches = [arg for arg in sys.argv if arg.startswith("_SYSTEMD_INVOCATION_ID=")]
if matches != ["_SYSTEMD_INVOCATION_ID=current-start"]:
    print("Worker registered with scheduler OLD_START")
elif calls > int(os.environ["EMPTY_READS"]):
    print("Worker registered with scheduler THIS_START")
""")

        for step_id in ("j15", "j24"):
            with self.subTest(step=step_id):
                code = self._step_tail(step_id, "systemctl --user enable --now nativelink-worker.service")
                for empty_reads in ("0", "8"):
                    result, _ = self._run_with_fake_clock(code, EMPTY_READS=empty_reads)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertIn("THIS_START", result.stdout)
                    self.assertNotIn("OLD_START", result.stdout)

                never, slept = self._run_with_fake_clock(code, EMPTY_READS="1000")
                self.assertNotEqual(never.returncode, 0)
                self.assertIn("did not register", never.stderr)
                self.assertNotIn("OLD_START", never.stdout)
                self.assertLessEqual(slept, 62)

    def test_failed_drain_never_stops_or_restarts_worker(self) -> None:
        step = self._step_by_marker("DRAINED_OK")
        code = step_code_texts(step)[0].replace("<host>", "horza")
        log = self.tmp / "ssh.log"
        ssh = self.tmp / "ssh"
        ssh.write_text('#!/bin/sh\nprintf "%s\\n" "$*" >> "$SSH_LOG"\nexit 22\n')
        ssh.chmod(0o755)
        result = subprocess.run(["bash", "-c", code], env={**os.environ, "PATH": str(self.tmp) + os.pathsep + os.environ["PATH"], "SSH_LOG": str(log)}, capture_output=True, text=True)
        self.assertEqual(result.returncode, 22, result.stderr)
        self.assertNotIn("systemctl", log.read_text())
        self.assertIn("SCHEDULER=", log.read_text())

    def test_routing_attestation_targets_selected_host_after_refreshing_producer(self) -> None:
        step = self._step_by_marker('scp "$tmp/test-only-routing.json"')
        code = step_code_texts(step)[0].replace("<host>", "balveda")
        log = self.tmp / "calls.log"
        # macOS mktemp ignores TMPDIR, which the test sandbox does not allow.
        self._fake_command("mktemp", 'os.mkdir(os.environ["HOME"] + "/work"); print(os.environ["HOME"] + "/work")')
        for name in ("ssh", "scp"):
            self._fake_command(name, f"""
with open(os.environ["CALL_LOG"], "a") as f:
    f.write(json.dumps([{name!r}, *sys.argv[1:]]) + "\\n")
if "pull" in " ".join(sys.argv[1:]):
    sys.exit(int(os.environ.get("PULL_EXIT", "0")))
""")

        def run(**env: str) -> tuple[subprocess.CompletedProcess[str], list[str]]:
            log.write_text("")
            shutil.rmtree(self.tmp / "work", ignore_errors=True)
            result = self._run_bash(code, CALL_LOG=str(log), **env)
            return result, [" ".join(json.loads(line)) for line in log.read_text().splitlines()]

        ok, calls = run()
        self.assertEqual(ok.returncode, 0, ok.stderr)
        self.assertNotIn("horza", "\n".join(calls))
        self.assertTrue(calls[-1].endswith("balveda:nativelink/test-only-routing.json"), calls)
        pull = next(i for i, call in enumerate(calls) if "git -C ~/mono-re pull --ff-only" in call)
        producer = next(i for i, call in enumerate(calls) if "spot_routing_attestation.py" in call)
        self.assertLess(pull, producer)

        failed, calls = run(PULL_EXIT="1")
        self.assertNotEqual(failed.returncode, 0)
        self.assertNotIn("spot_routing_attestation.py", "\n".join(calls))
        self.assertNotIn("balveda:nativelink/test-only-routing.json", "\n".join(calls))

    def test_j24_hub_env_gate_runs_on_laptop_and_stops_on_missing_or_ssh_error(self) -> None:
        step = self._step_by_marker("HUB_EPHEMERAL_IDENTITY_OK")
        blocks = step_code_texts(step)
        laptop_code = next(b for b in blocks if "HUB_EPHEMERAL_IDENTITY_OK" in b).replace("<host>", "horza")
        vm_code = next(b for b in blocks if "systemctl --user enable --now nativelink-worker.service" in b)
        self.assertNotIn("ssh headcrash", vm_code)
        self.assertNotIn("HUB_EPHEMERAL_IDENTITY_OK", vm_code)

        log = self.tmp / "j24.log"
        self._fake_command("mktemp", 'os.mkdir(os.environ["HOME"] + "/work"); print(os.environ["HOME"] + "/work")')
        self._fake_command("scp", """
with open(os.environ["CALL_LOG"], "a") as f:
    f.write(json.dumps(["scp", *sys.argv[1:]]) + "\\n")
""")
        self._fake_command("ssh", """
import re, subprocess
with open(os.environ["CALL_LOG"], "a") as f:
    f.write(json.dumps(["ssh", *sys.argv[1:]]) + "\\n")
target, cmd = sys.argv[1], " ".join(sys.argv[2:])
if target == "headcrash" and "NL_HEALTH_EPHEMERAL_WORKERS=" in cmd:
    forced = os.environ.get("FAKE_SSH_EXIT")
    if forced:
        sys.exit(int(forced))
    m = re.search(r"grep -Eq '([^']+)'", cmd)
    assert m, cmd
    pattern = m.group(1)
    env_file = os.environ["FAKE_HUB_ENV"]
    rc = subprocess.run(["grep", "-Eq", pattern, env_file], check=False).returncode
    sys.exit(rc)
""")

        hub_env = self.tmp / "hub.env"

        def run(content: str, ssh_exit: str = "") -> tuple[subprocess.CompletedProcess[str], list[list[str]]]:
            log.write_text("")
            shutil.rmtree(self.tmp / "work", ignore_errors=True)
            hub_env.write_text(content, encoding="utf-8")
            env = {"CALL_LOG": str(log), "FAKE_HUB_ENV": str(hub_env)}
            if ssh_exit:
                env["FAKE_SSH_EXIT"] = ssh_exit
            result = self._run_bash(laptop_code, **env)
            calls = [json.loads(line) for line in log.read_text().splitlines()]
            return result, calls

        # Listed alone and listed among several both succeed and proceed to attestation.
        for label, content in (
            ("listed alone", "NL_HEALTH_EPHEMERAL_WORKERS=horza\n"),
            ("listed first", "NL_HEALTH_EPHEMERAL_WORKERS=horza,balveda\n"),
            ("listed middle", "NL_HEALTH_EPHEMERAL_WORKERS=alpha,horza,balveda\n"),
            ("listed last", "NL_HEALTH_EPHEMERAL_WORKERS=balveda,horza\n"),
        ):
            with self.subTest(case=label):
                res, calls = run(content)
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertIn("HUB_EPHEMERAL_IDENTITY_OK horza", res.stdout)
                self.assertTrue(any("spot_routing_attestation.py" in " ".join(c) for c in calls))

        # Absent and prefix-only fail with exit 1, report missing entry, clear stale attestation,
        # and never produce or install a new attestation.
        for label, content in (
            ("absent line", "NL_HEALTH_EXPECTED_WORKERS=13\n"),
            ("different host", "NL_HEALTH_EPHEMERAL_WORKERS=balveda\n"),
            ("suffix-extended", "NL_HEALTH_EPHEMERAL_WORKERS=horza2,balveda\n"),
            ("prefix-extended", "NL_HEALTH_EPHEMERAL_WORKERS=myhorza,balveda\n"),
            ("empty list", "NL_HEALTH_EPHEMERAL_WORKERS=\n"),
        ):
            with self.subTest(case=label):
                res, calls = run(content)
                self.assertEqual(res.returncode, 1, res.stderr)
                self.assertIn("missing from NL_HEALTH_EPHEMERAL_WORKERS", res.stderr)
                self.assertIn(["ssh", "horza", "rm -f ~/nativelink/test-only-routing.json"], calls)
                self.assertFalse(any("spot_routing_attestation.py" in " ".join(c) for c in calls))
                self.assertFalse(any("test-only-routing.json" in " ".join(c) and c[0] == "scp" for c in calls))

        # SSH or grep read failure is reported separately from a missing entry and clears stale attestation.
        for rc_str in ("2", "255"):
            with self.subTest(ssh_exit=rc_str):
                res, calls = run("NL_HEALTH_EPHEMERAL_WORKERS=horza\n", ssh_exit=rc_str)
                self.assertEqual(res.returncode, int(rc_str), res.stderr)
                self.assertIn(f"failed to read hub.env on headcrash (ssh/grep exit {rc_str})", res.stderr)
                self.assertNotIn("missing from NL_HEALTH_EPHEMERAL_WORKERS", res.stderr)
                self.assertIn(["ssh", "horza", "rm -f ~/nativelink/test-only-routing.json"], calls)
                self.assertFalse(any("spot_routing_attestation.py" in " ".join(c) for c in calls))

    def test_gate_shutdown_failure_prevents_unmount(self) -> None:
        code = step_code_texts(self._step_by_marker("sudo umount /mnt/ephemeral"))[0]
        checkout = self.tmp / "mono-re"
        checkout.mkdir()
        log = self.tmp / "unmount.log"
        for name, body in (("systemctl", "exit 0"), ("bazel", 'pwd >> "$CALL_LOG"; printf "%s\\n" "$*" >> "$CALL_LOG"; exit 23'), ("sudo", 'echo unmount >> "$CALL_LOG"')):
            script = self.tmp / name
            script.write_text("#!/bin/sh\n" + body + "\n")
            script.chmod(0o755)
        result = subprocess.run(["bash", "-c", code], env={**os.environ, "HOME": str(self.tmp), "PATH": str(self.tmp) + os.pathsep + os.environ["PATH"], "CALL_LOG": str(log)}, capture_output=True, text=True)
        self.assertEqual(result.returncode, 1, result.stderr)
        recorded = log.read_text()
        self.assertIn(str(checkout), recorded)
        self.assertIn("--output_user_root=/mnt/ephemeral/bazel-gate/output --bazelrc=.ci.bazelrc shutdown", recorded)
        self.assertNotIn("unmount", recorded)

    def _fake_command(self, name: str, body: str) -> None:
        write_fake_command(self.tmp, name, body)

    def _run_bash(self, code: str, *args: str, **env: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            ["bash", "-c", code, "bash", *args],
            env={**os.environ, "HOME": str(self.tmp), "TMPDIR": str(self.tmp), "PATH": str(self.tmp) + os.pathsep + os.environ["PATH"], **env},
            capture_output=True, text=True, check=False,
        )

    def test_probe_runs_only_pinned_tests_remotely_and_requires_compile_refusal(self) -> None:
        (self.tmp / "nativelink").mkdir()
        (self.tmp / "mono-re").mkdir()
        (self.tmp / "nativelink/hub-endpoint.env").write_text("NL_SPOT_HUB_HOST=fixture.invalid\n")
        probe = self.tmp / "nativelink/spot-probe.sh"
        probe.write_text(_extract_installed_script(self._step_by_marker("SPOT_COMPILE_REFUSED_OK $host"), "nativelink/spot-probe.sh")
                         .replace("<host>", "horza"))
        probe.chmod(0o755)
        self._fake_command("bazel", """
with open(os.environ["BAZEL_LOG"], "a") as f:
    f.write(json.dumps(sys.argv[1:]))
for arg in sys.argv:
    if arg.startswith("--build_event_json_file="):
        with open(arg.split("=", 1)[1], "w") as f:
            f.write(os.environ.get("BEP", ""))
print(os.environ.get("BAZEL_OUT", ""))
sys.exit(int(os.environ.get("BAZEL_EXIT", "0")))
""")
        log = self.tmp / "bazel.jsonl"

        def run(mode: str, **env: str) -> tuple[subprocess.CompletedProcess[str], list[str]]:
            log.write_text("")
            result = self._run_bash('"$HOME/nativelink/spot-probe.sh" "$1"', mode, BAZEL_LOG=str(log), **env)
            self.assertTrue(log.read_text(), result.stderr)
            return result, json.loads(log.read_text())

        def bep(**result: object) -> str:
            return json.dumps({
                "id": {"testResult": {"label": "//:t"}},
                "testResult": {"status": "PASSED", "executionInfo": {"strategy": "remote"}, **result},
            })

        ok, probe_argv = run("probe", BEP=bep())
        self.assertEqual(ok.returncode, 0, ok.stderr)
        self.assertIn("SPOT_PROBE_OK 1", ok.stdout)
        self.assertGreater(probe_argv.index("--strategy=TestRunner=remote"), probe_argv.index("--config=ci-remote-linux"))
        self.assertIn("--spawn_strategy=local", probe_argv)

        # A cached or locally executed result says nothing about the Spot worker.
        for bad in ("", bep(cachedLocally=True), bep(status="FAILED"),
                    bep(executionInfo={"strategy": "remote cache hit", "cachedRemotely": True}),
                    bep(executionInfo={"strategy": "linux-sandbox"})):
            self.assertNotEqual(run("probe", BEP=bad)[0].returncode, 0, bad)
        self.assertNotEqual(run("probe", BEP=bep(), BAZEL_EXIT="3")[0].returncode, 0)

        refusal = "Action cannot be scheduled, no worker. No capable worker has been connected for 300s."
        refused, compile_argv = run("refuse-compile", BAZEL_EXIT="1", BAZEL_OUT=refusal)
        self.assertEqual(refused.returncode, 0, refused.stdout + refused.stderr)
        self.assertIn("SPOT_COMPILE_REFUSED_OK", refused.stdout)
        self.assertIn("--spawn_strategy=remote", compile_argv)
        unexpected_success, _ = run("refuse-compile", BAZEL_EXIT="0", BAZEL_OUT="compile completed")
        self.assertNotEqual(unexpected_success.returncode, 0)
        self.assertIn("compile completed", unexpected_success.stderr)
        self.assertNotEqual(run("refuse-compile", BAZEL_EXIT="1", BAZEL_OUT="connection refused")[0].returncode, 0)
        # Out-of-bounds or invalid refusal timeout fails closed without invoking bazel.
        for bad_timeout in ("0", "901", "abc"):
            log.write_text("")
            bad = self._run_bash(
                '"$HOME/nativelink/spot-probe.sh" refuse-compile',
                BAZEL_LOG=str(log),
                NL_SPOT_REFUSAL_TIMEOUT_S=bad_timeout,
            )
            self.assertNotEqual(bad.returncode, 0, bad_timeout)
            self.assertEqual(log.read_text(), "", bad_timeout)
            self.assertIn("NL_SPOT_REFUSAL_TIMEOUT_S", bad.stderr)
        # Hanging bazel is stopped when the bounded wait expires.
        self._fake_command("bazel", "import time; print(\"waiting for scheduler\", flush=True); time.sleep(5)\n")
        timed_out = self._run_bash('"$HOME/nativelink/spot-probe.sh" refuse-compile', NL_SPOT_REFUSAL_TIMEOUT_S="1")
        self.assertNotEqual(timed_out.returncode, 0)
        self.assertIn("timed out waiting for the hub to refuse the compile", timed_out.stderr)
        self.assertIn("waiting for scheduler", timed_out.stderr)

        for argv in (probe_argv, compile_argv):
            self.assertIn("--remote_default_exec_properties=worker-host=horza", argv)
            self.assertIn("--output_user_root=/mnt/ephemeral/bazel-gate/output", argv)
            for flag, directory in (("repository_cache", "repo_cache"), ("disk_cache", "disk_cache")):
                option = f"--{flag}=/mnt/ephemeral/bazel-gate/{directory}"
                self.assertGreater(argv.index(option), argv.index("--config=ci-linux"))

    def test_expected_worker_version_follows_release_pin(self) -> None:
        code = step_code_texts(self._step_by_marker("EXPECTED_VERSION=$("))[0]
        derive = code[code.index("RAW="):code.index("esac") + len("esac")]
        self._fake_command("gh", """
url = next(a for a in sys.argv if a.startswith("repos/"))
if "/compare/" in url:
    print(os.environ["COMPARE"])
else:
    assert url.endswith("?ref=" + "a" * 40), url
    print(open(os.environ["PIN_FILE"]).read())
""")
        pin = self.tmp / "pin.sh"
        pin.write_text(
            'set -e\nNATIVELINK_VERSION="9.9.9"\nNATIVELINK_COMMIT="' + "b" * 40 + '"\n'
            'reported_version="${NATIVELINK_VERSION}+fork.${NATIVELINK_COMMIT:0:12}"\nexit 1\n'
        )

        def run(pin_file: Path, compare: str) -> subprocess.CompletedProcess[str]:
            return self._run_bash(derive, APPROVED_VER="123-" + "a" * 40, PIN_FILE=str(pin_file), COMPARE=compare)

        self.assertIn("Expecting: nativelink 9.9.9+fork.bbbbbbbbbbbb\n", run(pin, "ahead").stdout)
        # The repository's real pin has to stay readable by the same commands.
        real = run(NATIVELINK_DIR / "build-worker.sh", "identical")
        self.assertRegex(real.stdout, r"(?m)^Expecting: nativelink \S+$", real.stderr)
        self.assertEqual(run(pin, "behind").returncode, 1)
        pin.write_text("# no pin here\n")
        self.assertNotEqual(run(pin, "ahead").returncode, 0)

    def test_sustained_upload_gate_branches(self) -> None:
        script = self.tmp / "upload.py"
        script.write_text(extract_python_heredocs(self._step_by_marker("SUSTAINED_UPLOAD_OK"))[0])
        vm_ip = "100.90.0.11"

        def run(mbps: float = 180, seconds: float = 1200, reverse: int = 0, remote: str = vm_ip,
                before: str = "20.1.2.3:41641", after: str = "20.1.2.3:41641") -> subprocess.CompletedProcess[str]:
            (self.tmp / "iperf.json").write_text(json.dumps({
                "start": {"test_start": {"reverse": reverse}, "connected": [{"remote_host": remote}]},
                "intervals": [{"sum": {"bits_per_second": mbps * 1e6}}],
                "end": {"sum_received": {"bits_per_second": mbps * 1e6, "seconds": seconds}},
            }))
            for name, addr in (("before", before), ("after", after)):
                (self.tmp / f"{name}.json").write_text(json.dumps(
                    {"Peer": {"k": {"TailscaleIPs": [vm_ip], "CurAddr": addr}}}))
            (self.tmp / "upload-gate.json").unlink(missing_ok=True)
            return subprocess.run([sys.executable, str(script)], env={**os.environ, "OUT": str(self.tmp), "VM_IP": vm_ip},
                                  capture_output=True, text=True, check=False)

        ok = run()
        self.assertEqual(ok.returncode, 0, ok.stderr)
        self.assertEqual(json.loads((self.tmp / "upload-gate.json").read_text())["received_mbps"], 180)
        for bad in ({"mbps": 155.0}, {"seconds": 600}, {"reverse": 1}, {"remote": "10.0.0.4"}, {"before": ""}, {"after": ""}):
            self.assertNotEqual(run(**bad).returncode, 0, bad)
            self.assertFalse((self.tmp / "upload-gate.json").exists(), bad)

    def test_quarantine_release_requires_the_probed_connection(self) -> None:
        step = self._step_by_marker("SPOT_QUARANTINE_RELEASED")
        admin = self.tmp / "admin.py"
        admin.write_text(extract_python_heredocs(step)[0])
        host = "horza"
        worker = {"id": f"{host}-1", "is_quarantined": True,
                  "platform_properties": {"worker-host": host, "worker_tier": "spot", "OSFamily": "linux"}}
        posts: list[str] = []

        class Hub(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_args: object) -> None:
                pass

            def _reply(self, body: bytes) -> None:
                self.send_response(200)
                self.end_headers()
                self.wfile.write(body)

            def do_GET(self) -> None:
                self._reply(json.dumps([worker]).encode())

            def do_POST(self) -> None:
                posts.append(self.path.split("MAIN_SCHEDULER", 1)[1])
                if posts[-1].endswith(f"set_spot_quarantine/{host}/0"):
                    worker.pop("is_quarantined", None)  # the hub omits false
                self._reply(b"ok")

        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Hub)
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        (self.tmp / "nativelink-macos-hub").mkdir()
        (self.tmp / "nativelink-macos-hub/hub.env").write_text(f"NL_HUB_ADMIN_LISTEN=127.0.0.1:{server.server_port}\n")

        def run(*args: str) -> subprocess.CompletedProcess[str]:
            return subprocess.run([sys.executable, str(admin), *args], env={**os.environ, "HOME": str(self.tmp)},
                                  capture_output=True, text=True, check=False)

        self.assertEqual(run("enable", host).returncode, 0)
        self.assertEqual(run("quarantined", host).stdout.strip(), worker["id"])
        # A reconnect since the probe is a new, unproven connection.
        self.assertNotEqual(run("release", host, f"{host}-0").returncode, 0)
        self.assertEqual(posts, ["/set_spot_spillover/1"])
        worker["platform_properties"]["local_only"] = "1"
        self.assertNotEqual(run("release", host, worker["id"]).returncode, 0)
        del worker["platform_properties"]["local_only"]
        released = run("release", host, worker["id"])
        self.assertEqual(released.returncode, 0, released.stderr)
        self.assertEqual(posts[-1], f"/set_spot_quarantine/{host}/0")
        # Spillover is never enabled for a worker that skipped quarantine.
        self.assertNotEqual(run("enable", host).returncode, 0)

    def test_failed_probe_leaves_host_quarantined(self) -> None:
        requalify = self.tmp / "spot-requalify.sh"
        requalify.write_text(_extract_installed_script(self._step_by_marker("SPOT_QUARANTINE_RELEASED"), "spot-requalify.sh"))
        requalify.chmod(0o755)
        (self.tmp / "spot-admin.py").write_text("")
        self._fake_command("ssh", """
with open(os.environ["SSH_LOG"], "a") as f:
    f.write(" ".join(sys.argv[1:]) + "|")
if "spot-probe.sh" in sys.argv[-1]:
    print(os.environ["PROBE_OUTPUT"])
    sys.exit(int(os.environ["PROBE_EXIT"]))
print("horza-1")
""")
        log = self.tmp / "ssh.log"
        for probe_exit, output, released in (
            ("0", "SPOT_PROBE_OK 3 tests executed remotely", True),
            ("1", "SPOT_PROBE_OK 3 tests executed remotely", False),
            ("0", "", False),
        ):
            log.write_text("")
            result = self._run_bash('"$HOME/spot-requalify.sh" horza',
                                    SSH_LOG=str(log), PROBE_EXIT=probe_exit, PROBE_OUTPUT=output)
            self.assertEqual(result.returncode == 0, released, result.stderr)
            self.assertEqual("release horza horza-1" in log.read_text(), released,
                             log.read_text() + result.stdout + result.stderr)

    def test_vm_imds_preflight_branches(self) -> None:
        step = self._step_by_marker("AZURE_SPOT_VM_OK")
        snippet = extract_python_heredocs(step)[0]
        # Adapt host probes (/etc/os-release, /proc/meminfo, platform.machine, os.cpu_count) via a tiny prelude
        # while running the runbook's unmodified IMDS assertions.
        os_rel = self.tmp / "os-release"
        os_rel.write_text('ID=ubuntu\nVERSION_ID="26.04"\n', encoding="utf-8")
        meminfo = self.tmp / "meminfo"
        meminfo.write_text(f"MemTotal:       {126 * 1024 * 1024} kB\n", encoding="utf-8")
        adapted = (
            "import platform as _p, os as _o\n"
            "_p.machine = lambda: 'x86_64'\n"
            "_o.cpu_count = lambda: 32\n"
            + snippet.replace("'/etc/os-release'", repr(str(os_rel))).replace("'/proc/meminfo'", repr(str(meminfo)))
        )
        script = self.tmp / "vm_preflight.py"
        script.write_text(adapted, encoding="utf-8")

        def run_imds(payload: dict) -> subprocess.CompletedProcess[str]:
            fx = self.tmp / "imds.json"
            fx.write_text(json.dumps(payload), encoding="utf-8")
            return subprocess.run(
                [sys.executable, str(script)],
                env={**os.environ, "IMDS_FIXTURE_JSON": str(fx)},
                capture_output=True,
                text=True,
                check=False,
            )

        ok = run_imds({"vmSize": "Standard_F32ads_v7", "priority": "Spot", "evictionPolicy": "Deallocate"})
        self.assertEqual(ok.returncode, 0, ok.stderr)
        self.assertIn("AZURE_SPOT_VM_OK", ok.stdout)

        # Eviction policy Delete would wipe persistent OS disk config; must fail closed.
        bad_evict = run_imds({"vmSize": "Standard_F32ads_v7", "priority": "Spot", "evictionPolicy": "Delete"})
        self.assertNotEqual(bad_evict.returncode, 0)
        self.assertIn("evictionPolicy=Deallocate", bad_evict.stderr)

        # The previous size, and one without local disposable SSD, must fail closed.
        for wrong_size in ("Standard_D16ads_v5", "Standard_F32as_v7"):
            with self.subTest(size=wrong_size):
                bad_sku = run_imds({"vmSize": wrong_size, "priority": "Spot", "evictionPolicy": "Deallocate"})
                self.assertNotEqual(bad_sku.returncode, 0)
                self.assertIn("Standard_F32ads_v7", bad_sku.stderr)

        # Non-Spot VM fails closed on the Spot path.
        bad_pri = run_imds({"vmSize": "Standard_F32ads_v7", "priority": "Regular", "evictionPolicy": "Deallocate"})
        self.assertNotEqual(bad_pri.returncode, 0)
        self.assertIn("priority=Spot", bad_pri.stderr)

    def test_private_connectivity_prerequisite_branches(self) -> None:
        step = self._step_by_marker("PRIVATE_HUB_OK")
        script = self.tmp / "connectivity.py"
        script.write_text(extract_python_heredocs(step)[0], encoding="utf-8")
        cfg_dir = self.tmp / "nl_cfg"

        def run_conn(hub: str, iface: str, fixture: dict) -> subprocess.CompletedProcess[str]:
            fx = self.tmp / "conn.json"
            fx.write_text(json.dumps(fixture), encoding="utf-8")
            return subprocess.run(
                [sys.executable, str(script)],
                env={
                    **os.environ,
                    "HUB_HOST": hub,
                    "PRIVATE_IFACE": iface,
                    "CONNECTIVITY_FIXTURE_JSON": str(fx),
                    "NL_CONFIG_DIR": str(cfg_dir),
                },
                capture_output=True,
                text=True,
                check=False,
            )

        good_fx = {
            "addrs": ["100.125.86.125"],
            "route": "100.125.86.125 dev tailscale0 src 100.90.1.2 uid 1000",
            "status_code": 200,
            "worker_port_ok": True,
        }
        ok = run_conn("rbe.dubh.org", "tailscale0", good_fx)
        self.assertEqual(ok.returncode, 0, ok.stderr)
        self.assertIn("PRIVATE_HUB_OK", ok.stdout)
        self.assertIn("NL_SPOT_HUB_HOST=rbe.dubh.org", (cfg_dir / "hub-endpoint.env").read_text())

        # LAN .local mDNS does not cross Azure VNet and must fail closed immediately.
        self.assertNotEqual(run_conn("rbe.local", "tailscale0", good_fx).returncode, 0)
        # Public IPv4 exposure of unauthenticated hub ports must fail closed.
        pub_fx = {**good_fx, "addrs": ["20.55.10.9"], "route": "20.55.10.9 via 10.0.0.1 dev eth0 src 10.0.0.4"}
        bad_pub = run_conn("rbe.example.com", "tailscale0", pub_fx)
        self.assertNotEqual(bad_pub.returncode, 0)
        self.assertIn("non-private IPv4", bad_pub.stderr)
        # Private IP routed over unexpected eth0 instead of tailscale0 fails closed.
        wrong_dev = {**good_fx, "route": "100.125.86.125 via 10.0.0.1 dev eth0 src 10.0.0.4"}
        self.assertNotEqual(run_conn("rbe.dubh.org", "tailscale0", wrong_dev).returncode, 0)
        # Unhealthy hub /status (503), unreachable worker port (50061), or exposed loopback admin port (50071) fails closed.
        self.assertNotEqual(run_conn("rbe.dubh.org", "tailscale0", {**good_fx, "status_code": 503}).returncode, 0)
        self.assertNotEqual(run_conn("rbe.dubh.org", "tailscale0", {**good_fx, "worker_port_ok": False}).returncode, 0)
        exposed_admin = run_conn("rbe.dubh.org", "tailscale0", {**good_fx, "admin_port_reachable": True})
        self.assertNotEqual(exposed_admin.returncode, 0)
        self.assertIn("50071", exposed_admin.stderr)

    def test_ephemeral_ssd_identification_and_reallocation_branches(self) -> None:
        step = self._step_by_marker("def plan_ephemeral(")
        mod = _load_module_from_source("ephemeral_init", extract_python_heredocs(step)[0], self.tmp)
        cfg = {
            "mountpoint": "/mnt/ephemeral",
            "min_bytes": 550 * GIB,
            "min_fs_bytes": 530 * GIB,
            "owner": "bduff",
            "fs_label": "nl_ephemeral",
            "worker_rel": "nativelink-linux-worker/v1.8",
            "ready_rel": "nativelink-linux-worker/.ready",
        }

        os_nvme0 = [
            {"name": "nvme0n1", "path": "/dev/nvme0n1", "pkname": None, "size": 128 * GIB,
             "type": "disk", "fstype": None, "label": None, "mountpoints": [], "model": "Microsoft NVMe Managed Disk"},
            {"name": "nvme0n1p1", "path": "/dev/nvme0n1p1", "pkname": "nvme0n1", "size": 127 * GIB,
             "type": "part", "fstype": "ext4", "label": "cloudimg-rootfs", "mountpoints": ["/"], "model": None},
            {"name": "nvme0n1p15", "path": "/dev/nvme0n1p15", "pkname": "nvme0n1", "size": 1 * GIB,
             "type": "part", "fstype": "vfat", "label": "UEFI", "mountpoints": ["/boot/efi"], "model": None},
        ]

        # 1. Fresh post-provisioning disk with stock Azure "Temporary Storage" partition -> format_and_mount.
        fresh_inv = {
            "blockdevices": os_nvme0 + [
                {"name": "nvme1n1", "path": "/dev/nvme1n1", "pkname": None, "size": 880 * GIB,
                 "type": "disk", "fstype": None, "label": None, "mountpoints": [], "model": "Microsoft NVMe Direct Disk"},
                {"name": "nvme1n1p1", "path": "/dev/nvme1n1p1", "pkname": "nvme1n1", "size": 880 * GIB,
                 "type": "part", "fstype": "ntfs", "label": "Temporary Storage", "mountpoints": [], "model": None},
            ],
            "swaps": [],
            "resource_targets": [],
        }
        plan = mod.plan_ephemeral(fresh_inv, cfg)
        self.assertEqual(plan["action"], "format_and_mount")
        self.assertEqual(plan["device"], "/dev/nvme1n1")

        # Execute initialization with mocked device commands, retaining real
        # directory creation to verify cold-allocation gate paths and ownership.
        mount = self.tmp / "mounted"
        mount.mkdir()
        apply_cfg = {**cfg, "mountpoint": str(mount)}
        real_stat = os.stat
        def mounted_stat(path, *args, **kwargs):
            value = real_stat(path, *args, **kwargs)
            if Path(path) == mount:
                return os.stat_result((value.st_mode, value.st_ino, -1, value.st_nlink, value.st_uid, value.st_gid, value.st_size, value.st_atime, value.st_mtime, value.st_ctime))
            return value
        def output(argv, **kwargs):
            return "/dev/nvme1n1\n" if argv[0] == "findmnt" else "Filesystem features: large_dir\n"
        with mock.patch.object(mod.subprocess, "run") as commands, mock.patch.object(mod.subprocess, "check_output", side_effect=output), mock.patch.object(mod.os, "stat", side_effect=mounted_stat), mock.patch.object(mod.os, "statvfs", return_value=types.SimpleNamespace(f_blocks=880 * GIB, f_frsize=1)), mock.patch.object(mod.pwd, "getpwnam", return_value=types.SimpleNamespace(pw_uid=123, pw_gid=456)), mock.patch.object(mod.os, "chown") as ownership:
            mod.apply_plan(plan, apply_cfg)
        called = [call.args[0] for call in commands.call_args_list]
        self.assertLess(called.index(["wipefs", "-a", "/dev/nvme1n1p1"]), called.index(["wipefs", "-a", "/dev/nvme1n1"]))
        self.assertLess(called.index(["partprobe", "/dev/nvme1n1"]), called.index(["udevadm", "settle"]))
        self.assertEqual(called[4][0], "mkfs.ext4")
        for name in ("output", "repo_cache", "disk_cache"):
            directory = mount / "bazel-gate" / name
            self.assertTrue(directory.is_dir())
            self.assertIn(mock.call(directory, 123, 456), ownership.call_args_list)

        # 2. Post-eviction reallocated completely blank 880 GiB NVMe + swapped nvme0/nvme1 order!
        swapped_inv = {
            "blockdevices": [
                {"name": "nvme0n1", "path": "/dev/nvme0n1", "pkname": None, "size": 880 * GIB,
                 "type": "disk", "fstype": None, "label": None, "mountpoints": [], "model": "Microsoft NVMe Direct Disk v2"},
                {"name": "nvme1n1", "path": "/dev/nvme1n1", "pkname": None, "size": 128 * GIB,
                 "type": "disk", "fstype": None, "label": None, "mountpoints": [], "model": "Microsoft NVMe Managed Disk"},
                {"name": "nvme1n1p1", "path": "/dev/nvme1n1p1", "pkname": "nvme1n1", "size": 128 * GIB,
                 "type": "part", "fstype": "ext4", "label": "cloudimg-rootfs", "mountpoints": ["/"], "model": None},
            ],
            "swaps": [],
            "resource_targets": [],
        }
        swapped_plan = mod.plan_ephemeral(swapped_inv, cfg)
        self.assertEqual((swapped_plan["action"], swapped_plan["device"]), ("format_and_mount", "/dev/nvme0n1"))

        # 3. Warm in-place reboot: existing ext4 nl_ephemeral unmounted -> fsck_and_mount (warm CAS kept).
        warm_inv = {
            "blockdevices": os_nvme0 + [
                {"name": "nvme1n1", "path": "/dev/nvme1n1", "pkname": None, "size": 880 * GIB,
                 "type": "disk", "fstype": "ext4", "label": "nl_ephemeral", "mountpoints": [],
                 "model": "Microsoft NVMe Direct Disk"},
            ],
            "swaps": [],
            "resource_targets": [],
        }
        self.assertEqual(mod.plan_ephemeral(warm_inv, cfg)["action"], "fsck_and_mount")

        # 4. Already mounted at /mnt/ephemeral -> verify_mounted (idempotent).
        mounted_inv = json.loads(json.dumps(warm_inv))
        mounted_inv["blockdevices"][-1]["mountpoints"] = ["/mnt/ephemeral"]
        self.assertEqual(mod.plan_ephemeral(mounted_inv, cfg)["action"], "verify_mounted")

        # 5. Azure resource symlink target fallback (/dev/sdb) works when SCSI resource disk is presented.
        scsi_inv = {
            "blockdevices": os_nvme0 + [
                {"name": "sdb", "path": "/dev/sdb", "pkname": None, "size": 880 * GIB,
                 "type": "disk", "fstype": None, "label": None, "mountpoints": [], "model": "Virtual Disk"},
            ],
            "swaps": [],
            "resource_targets": ["/dev/sdb"],
        }
        self.assertEqual(mod.plan_ephemeral(scsi_inv, cfg)["device"], "/dev/sdb")

        # 6. Failure cases: missing disk, undersized disk, /mnt conflict, unknown label/fstype, swap holder.
        with self.assertRaisesRegex(RuntimeError, "No Azure ephemeral local SSD candidate"):
            mod.plan_ephemeral({"blockdevices": os_nvme0, "swaps": [], "resource_targets": []}, cfg)

        small_inv = json.loads(json.dumps(swapped_inv))
        small_inv["blockdevices"][0]["size"] = 150 * GIB
        with self.assertRaisesRegex(RuntimeError, "below required"):
            mod.plan_ephemeral(small_inv, cfg)

        mnt_conflict = json.loads(json.dumps(fresh_inv))
        mnt_conflict["blockdevices"][-1]["mountpoints"] = ["/mnt"]
        with self.assertRaisesRegex(RuntimeError, "mounted at '/mnt'"):
            mod.plan_ephemeral(mnt_conflict, cfg)

        unknown_label = json.loads(json.dumps(swapped_inv))
        unknown_label["blockdevices"][0]["fstype"] = "xfs"
        unknown_label["blockdevices"][0]["label"] = "persistent_data"
        with self.assertRaisesRegex(RuntimeError, "Refusing to overwrite unexpected filesystem"):
            mod.plan_ephemeral(unknown_label, cfg)

        swap_protected = json.loads(json.dumps(swapped_inv))
        swap_protected["swaps"] = ["/dev/nvme0n1"]
        with self.assertRaisesRegex(RuntimeError, "No Azure ephemeral local SSD candidate"):
            mod.plan_ephemeral(swap_protected, cfg)

    def test_one_of_four_local_disks_is_selected_beside_an_nvme_os_disk(self) -> None:
        step = self._step_by_marker("def plan_ephemeral(")
        mod = _load_module_from_source("ephemeral_init_multi", extract_python_heredocs(step)[0], self.tmp)
        cfg = {"mountpoint": "/mnt/ephemeral", "min_bytes": 550 * GIB, "fs_label": "nl_ephemeral"}
        local_model = "Microsoft NVMe Direct Disk v2"

        def disk(name, model=local_model, **fields):
            return {"name": name, "path": f"/dev/{name}", "pkname": None, "size": 880 * GIB, "type": "disk",
                    "fstype": None, "label": None, "mountpoints": [], "model": model, **fields}

        def os_disk(name, model="Microsoft NVMe Managed Disk"):
            root = disk(f"{name}p1", None, pkname=name, type="part", fstype="ext4", mountpoints=["/"])
            return [disk(name, model), root]

        def plan(*nodes):
            return mod.plan_ephemeral({"blockdevices": list(nodes), "swaps": [], "resource_targets": []}, cfg)

        # The OS disk may take any name and be listed in any order. Even one that
        # reports the local disk model is protected by its mounted file system.
        names = [f"nvme{i}n1" for i in range(5)]
        for os_name in names:
            locals_ = [name for name in names if name != os_name]
            for os_model in ("Microsoft NVMe Managed Disk", local_model):
                nodes = os_disk(os_name, os_model) + [disk(name) for name in locals_]
                for ordered in (nodes, nodes[::-1]):
                    chosen = plan(*ordered)
                    self.assertEqual(chosen["action"], "format_and_mount")
                    self.assertIn(chosen["device"], [f"/dev/{name}" for name in locals_])

        root = os_disk("nvme0n1", local_model)
        with self.assertRaisesRegex(RuntimeError, "No Azure ephemeral local SSD candidate"):
            plan(*root)

        # A disk holding a mounted file system, or someone else's data, is never taken.
        busy = disk("nvme1n1", fstype="ext4", mountpoints=["/data"])
        foreign = disk("nvme1n1", fstype="xfs", label="persistent_data")
        for unusable, reason in ((busy, "mounted at '/data'"), (foreign, "unexpected filesystem")):
            self.assertEqual(plan(*root, unusable, disk("nvme2n1"))["device"], "/dev/nvme2n1")
            with self.assertRaisesRegex(RuntimeError, reason):
                plan(*root, unusable)
        stray = disk("nvme1n1", fstype="ext4", mountpoints=["/mnt/ephemeral"])
        with self.assertRaisesRegex(RuntimeError, "holds a mounted file system"):
            plan(*root, stray)
        with self.assertRaisesRegex(RuntimeError, "already mounted from another device"):
            plan(*root, stray, disk("nvme2n1"))

        # A warm reboot keeps our disk wherever it moved; after a deallocation every
        # local disk is blank again and one of them is set up afresh.
        blanks = [disk(f"nvme{i}n1") for i in range(1, 4)]
        ours = disk("nvme4n1", fstype="ext4", label="nl_ephemeral")
        warm = plan(*root, *blanks, ours)
        self.assertEqual((warm["action"], warm["device"]), ("fsck_and_mount", "/dev/nvme4n1"))
        cold = plan(*root, *blanks, disk("nvme4n1"))
        self.assertEqual((cold["action"], cold["device"]), ("format_and_mount", "/dev/nvme1n1"))

    def test_worker_identity_render_ephemeral_guard_and_test_only_routing_gate(self) -> None:
        render_step = self._step_by_marker("SPOT_WORKER_CONFIG_OK")
        render_script = self.tmp / "render_spot.py"
        render_script.write_text(extract_python_heredocs(render_step)[0], encoding="utf-8")

        guard_step = self._step_by_marker("check-ephemeral-ready: REFUSED")
        guard_source = extract_python_heredocs(guard_step)[0]
        guard_mod = _load_module_from_source("check_ephemeral_ready", guard_source, self.tmp)

        admit_step = self._step_by_marker("SPOT_TEST_ONLY_ADMISSION_OK")
        admit_source = extract_python_heredocs(admit_step)[0]

        spot_hosts = [h.name for h in self.rb.hosts.values() if h.cls == "azure-spot"]
        vm1, vm2 = spot_hosts[0], spot_hosts[1]
        source = self.tmp / "nativelink"
        shutil.copytree(NATIVELINK_DIR, source)
        inventory_path = source / "release/hosts.json"
        inventory_path.chmod(0o644)
        inventory = json.loads(inventory_path.read_text())

        home1 = self.tmp / "home1"
        (home1 / "nativelink").mkdir(parents=True)
        (home1 / "nativelink/hub-endpoint.env").write_text("NL_SPOT_HUB_HOST=rbe.dubh.org\n")
        mid1 = self.tmp / "mid1"
        mid1.write_text("11111111111111111111111111111111\n")
        ssh1 = self.tmp / "ssh1.pub"
        ssh1.write_text("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFirstVmKey vm1\n")

        def run_render(
            host_name: str,
            home_dir: Path,
            mid: Path,
            ssh_pub: Path,
            ts_ip: str,
            peer_json: str = "",
            cap: str = "257698037760",
            allow_provisional: str = "0",
        ) -> subprocess.CompletedProcess[str]:
            return subprocess.run(
                [sys.executable, str(render_script)],
                env={
                    **os.environ,
                    "HOST": host_name,
                    "CAP": cap,
                    "ALLOW_PROVISIONAL_CAS_CAP": allow_provisional,
                    "DATA": "/mnt/ephemeral/nativelink-linux-worker/v1.8",
                    "PEER_IDENTITY_JSON": peer_json,
                    "NL_TEST_HOME": str(home_dir),
                    "NL_REPO_NATIVELINK": str(source),
                    "NL_TEST_HOSTNAME": host_name,
                    "NL_TEST_MACHINE_ID": str(mid),
                    "NL_TEST_SSH_PUB": str(ssh_pub),
                    "NL_TEST_TAILSCALE_IP": ts_ip,
                },
                capture_output=True,
                text=True,
                check=False,
            )

        vm1_slots = next(h for h in inventory["ephemeral_hosts"] if h["name"] == vm1)["slots"]
        self.assertEqual(vm1_slots, 32)  # One test slot per physical core of the F32ads_v7.
        r1 = run_render(vm1, home1, mid1, ssh1, "100.90.0.11")
        self.assertEqual(r1.returncode, 0, r1.stderr)
        self.assertIn(f"SPOT_WORKER_CONFIG_OK {vm1} rbe.dubh.org {vm1_slots} 257698037760", r1.stdout)
        worker_json5 = (home1 / "nativelink/worker.json5").read_text(encoding="utf-8")
        self.assertIn(f"max_inflight_tasks: {vm1_slots},", worker_json5)
        self.assertIn(f'cpu_count: {{ values: ["{vm1_slots}"] }}', worker_json5)
        self.assertIn("max_bytes: 257698037760", worker_json5)
        self.assertIn("grpc://rbe.dubh.org:50051", worker_json5)
        self.assertIn("grpc://rbe.dubh.org:50061", worker_json5)
        self.assertIn("experimental_remote_cache_compression: true", worker_json5)
        self.assertIn("/mnt/ephemeral/nativelink-linux-worker/v1.8/content", worker_json5)
        self.assertIn(f'name: "{vm1}-"', worker_json5)
        self.assertIn(f'"worker-host": {{ values: ["{vm1}"] }}', worker_json5)

        # A later inventory change drives both capacity fields without another runbook edit.
        spec = next(h for h in inventory["ephemeral_hosts"] if h["name"] == vm1)
        spec["slots"] = 6
        inventory_path.write_text(json.dumps(inventory))
        changed = run_render(vm1, home1, mid1, ssh1, "100.90.0.11")
        self.assertEqual(changed.returncode, 0, changed.stderr)
        changed_config = (home1 / "nativelink/worker.json5").read_text()
        self.assertIn("max_inflight_tasks: 6,", changed_config)
        self.assertIn('cpu_count: { values: ["6"] }', changed_config)
        del spec["slots"]
        inventory_path.write_text(json.dumps(inventory))
        missing = run_render(vm1, home1, mid1, ssh1, "100.90.0.11")
        self.assertNotEqual(missing.returncode, 0)
        self.assertIn("needs a positive slot count", missing.stderr)
        self.assertEqual((home1 / "nativelink/worker.json5").read_text(), changed_config)
        spec["slots"] = vm1_slots
        inventory_path.write_text(json.dumps(inventory))

        # Provisional 450 GiB cap on non-reflink ext4 is refused by default due to uncounted <content_path>.exec copies,
        # and accepted only when ALLOW_PROVISIONAL_CAS_CAP=1 is explicitly set (while >450 GiB still fails closed).
        unacked_provisional = run_render(vm1, home1, mid1, ssh1, "100.90.0.11", cap="483183820800")
        self.assertNotEqual(unacked_provisional.returncode, 0)
        self.assertIn("<content_path>.exec", unacked_provisional.stderr)
        acked_provisional = run_render(
            vm1, home1, mid1, ssh1, "100.90.0.11", cap="483183820800", allow_provisional="1"
        )
        self.assertEqual(acked_provisional.returncode, 0, acked_provisional.stderr)
        self.assertIn(
            "max_bytes: 483183820800",
            (home1 / "nativelink/worker.json5").read_text(encoding="utf-8"),
        )
        over_ceiling = run_render(
            vm1, home1, mid1, ssh1, "100.90.0.11", cap="500000000000", allow_provisional="1"
        )
        self.assertNotEqual(over_ceiling.returncode, 0)
        # Restore conservative 240 GiB default config for subsequent admission checks.
        self.assertEqual(run_render(vm1, home1, mid1, ssh1, "100.90.0.11").returncode, 0)
        worker_json5 = (home1 / "nativelink/worker.json5").read_text(encoding="utf-8")

        # Reject hyphenated/digit hostnames and collisions with release/hosts.json.
        self.assertNotEqual(run_render("az-spot-1", home1, mid1, ssh1, "100.90.0.11").returncode, 0)
        self.assertNotEqual(run_render("empiricist", home1, mid1, ssh1, "100.90.0.11").returncode, 0)

        # Second VM: cloned machine-id fails closed; distinct identity succeeds.
        home2 = self.tmp / "home2"
        (home2 / "nativelink").mkdir(parents=True)
        (home2 / "nativelink/hub-endpoint.env").write_text("NL_SPOT_HUB_HOST=rbe.dubh.org\n")
        mid2 = self.tmp / "mid2"
        mid2.write_text("22222222222222222222222222222222\n")
        ssh2 = self.tmp / "ssh2.pub"
        ssh2.write_text("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAISecondVmKey vm2\n")
        peer_file = str(home1 / "nativelink/spot-identity.json")
        unlisted = run_render(vm2, home2, mid2, ssh2, "100.90.0.12", peer_json=peer_file)
        self.assertNotEqual(unlisted.returncode, 0)
        self.assertIn("needs an approved Linux Spot entry", unlisted.stderr)
        self.assertFalse((home2 / "nativelink/worker.json5").exists())
        # Model the separately approved second VM; do not activate it in production.
        inventory["ephemeral_hosts"].append(
            {"name": vm2, "platform": "linux-x86_64", "tier": "spot", "slots": 8})
        inventory_path.write_text(json.dumps(inventory))
        cloned = run_render(vm2, home2, mid1, ssh2, "100.90.0.12", peer_json=peer_file)
        self.assertNotEqual(cloned.returncode, 0)
        self.assertIn("Cloned VM collision with peer on machine_id", cloned.stderr)
        r2 = run_render(vm2, home2, mid2, ssh2, "100.90.0.12", peer_json=peer_file)
        self.assertEqual(r2.returncode, 0, r2.stderr)

        # The attestation, the J24 admission check and the hub's registration
        # rules all accept what J21 rendered, and all refuse the static-tier
        # rendering of the same host.
        config = _load_release_config()
        attestation = _load_module_from_source(
            "spot_attestation",
            (NATIVELINK_DIR / "spot_routing_attestation.py").read_text(encoding="utf-8"),
            self.tmp,
        )
        admission = _load_module_from_source("admission_rules", admit_source, self.tmp)
        hub_rules = config.spot_spillover((NATIVELINK_DIR / "hub.json5").read_text(encoding="utf-8"))
        spot_properties = _platform_properties(worker_json5, attestation.parse_json5)
        self.assertEqual(spot_properties["worker_tier"], "spot")
        self.assertEqual(spot_properties["OSFamily"], "linux")
        self.assertEqual(spot_properties["worker-host"], vm1)
        self.assertNotIn("local_only", spot_properties)
        attestation.validate_worker_config(worker_json5.encode(), vm1)
        admission.check_worker(admission._parse_json5(worker_json5), vm1)
        self.assertIsNone(config.spot_spillover_refusal(hub_rules, spot_properties))

        host = json.loads((home1 / "nativelink/bootstrap-host.json").read_text(encoding="utf-8"))
        self.assertEqual(host.pop("tier"), "spot")
        host.update(ram_gib=126, agents=0)
        static_json5 = config.render(host, NATIVELINK_DIR)["worker.json5"].decode()
        with self.assertRaisesRegex(attestation.AttestationError, "worker_tier"):
            attestation.validate_worker_config(static_json5.encode(), vm1)
        with self.assertRaisesRegex(RuntimeError, "worker_tier"):
            admission.check_worker(admission._parse_json5(static_json5), vm1)
        self.assertIsNotNone(config.spot_spillover_refusal(
            hub_rules, _platform_properties(static_json5, attestation.parse_json5)))

        # The installed admission script MUST refuse (exit 78) that rendering.
        (home1 / "nativelink/worker.json5").write_text(static_json5, encoding="utf-8")
        admit_script = home1 / "nativelink/check-spot-admission.py"
        admit_script.write_text(admit_source, encoding="utf-8")
        admit_script.chmod(0o755)
        blocked = subprocess.run(
            [sys.executable, str(admit_script)],
            env={**os.environ, "NL_CHECK_HOME": str(home1), "NL_CHECK_HOST": vm1},
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(blocked.returncode, 78)
        self.assertIn("worker_tier property ['local'] must equal ['spot']", blocked.stderr)

        # Ephemeral prestart guard MUST refuse (exit 78) when /mnt/ephemeral shares st_dev with /.
        fake_root = self.tmp / "root_fs"
        fake_mp = self.tmp / "unmounted_ephemeral"
        fake_root.mkdir()
        fake_mp.mkdir()
        guard_script = home1 / "nativelink/check-ephemeral-ready.py"
        guard_script.write_text(guard_source, encoding="utf-8")
        guard_script.chmod(0o755)
        unmounted = subprocess.run(
            [sys.executable, str(guard_script)],
            env={
                **os.environ,
                "NL_CHECK_ROOT": str(fake_root),
                "NL_CHECK_MOUNTPOINT": str(fake_mp),
                "NL_CHECK_HOME": str(home1),
            },
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(unmounted.returncode, 78)
        self.assertIn("not a separate mounted filesystem", unmounted.stderr)

        # Simulate distinct st_dev for mounted /mnt/ephemeral and verify missing .ready / missing sandbox / valid pass.
        store_v18 = fake_mp / "nativelink-linux-worker/v1.8"
        for sub in ("content", "tmp", "work"):
            (store_v18 / sub).mkdir(parents=True)
        real_stat = os.stat

        def fake_stat(path_arg, *args, **kwargs):
            st = real_stat(path_arg, *args, **kwargs)
            p = Path(path_arg)
            dev = 9999 if (p == fake_mp or fake_mp in p.parents) else 1111
            return os.stat_result((
                st.st_mode, st.st_ino, dev, st.st_nlink, st.st_uid,
                st.st_gid, st.st_size, st.st_atime, st.st_mtime, st.st_ctime,
            ))

        orig_stat = guard_mod.os.stat
        guard_mod.os.stat = fake_stat
        try:
            with self.assertRaisesRegex(RuntimeError, "missing or unverified ephemeral readiness marker"):
                guard_mod.check(root=fake_root, mountpoint=fake_mp, home=home1)
            (fake_mp / "nativelink-linux-worker/.ready").write_text("{}\n")
            with self.assertRaisesRegex(RuntimeError, "missing or non-executable action sandbox"):
                guard_mod.check(root=fake_root, mountpoint=fake_mp, home=home1)
            sandbox = home1 / "nativelink/action-sandbox.sh"
            sandbox.write_text("#!/bin/bash\nexit 0\n")
            sandbox.chmod(0o755)
            guard_mod.check(root=fake_root, mountpoint=fake_mp, home=home1)
        finally:
            guard_mod.os.stat = orig_stat

        # A Spot config still needs the reviewed producer and its attestation.
        admit_mod = _load_module_from_source("admission", admit_source, self.tmp)
        worker_path = home1 / "nativelink/worker.json5"
        att_path = home1 / "nativelink/test-only-routing.json"
        spot_cfg = worker_json5
        worker_path.write_text(spot_cfg)
        (home1 / "nativelink/release-state.json").write_text(json.dumps({"nativelink_version": "nativelink fixture"}))
        with self.assertRaises(FileNotFoundError):
            admit_mod.verify(home1, vm1)
        upload_path = home1 / "nativelink/upload-gate.json"
        upload_path.write_text(json.dumps({"received_mbps": 150, "required_mbps": 155.19}))
        with self.assertRaisesRegex(RuntimeError, "sustained upload gate"):
            admit_mod.verify(home1, vm1)
        upload_path.write_text(json.dumps({"received_mbps": 180, "required_mbps": 155.19}))
        att_path.write_text("{}")
        with self.assertRaisesRegex(RuntimeError, "producer is missing from ~/mono-re"):
            admit_mod.verify(home1, vm1)
        producer = home1 / admit_mod.PRODUCER
        producer.parent.mkdir(parents=True)
        producer.write_text("# fixture producer\n")
        att_path.unlink()
        with self.assertRaisesRegex(RuntimeError, "missing routing attestation"):
            admit_mod.verify(home1, vm1)

        def attest(**changes: object) -> None:
            att_path.write_text(json.dumps({
                "schema": "nativelink-spot-routing/v1", "mono_commit": "a" * 40, "host": vm1,
                "producer_sha256": hashlib.sha256(producer.read_bytes()).hexdigest(),
                "scheduler": "MAIN_SCHEDULER", "worker_api_uri": "grpc://rbe.dubh.org:50061",
                "worker_config_sha256": hashlib.sha256(worker_path.read_bytes()).hexdigest(),
                "hub_config_sha256": "b" * 64, "hub_version": "nativelink fixture",
                "property_types": {key: "exact" for key in admit_mod.EXACT_KEYS},
                "spot_spillover": {"enabled": False, "spot_hosts": [vm1, vm2], "quarantined_hosts": [], "quarantine_on_connect": True},
                "static_workers": [{"worker-host": "static", "worker_tier": "local", "local_only": "1"}],
                **changes,
            }))

        attest()
        admit_mod.verify(home1, vm1)
        # End-to-end check: output of the real spot_routing_attestation.py satisfies check-spot-admission.py.
        real_producer = NATIVELINK_DIR / "spot_routing_attestation.py"
        producer.write_bytes(real_producer.read_bytes())
        prod_spec = importlib.util.spec_from_file_location("spot_routing_attestation", real_producer)
        assert prod_spec is not None and prod_spec.loader is not None
        prod_mod = importlib.util.module_from_spec(prod_spec)
        prod_spec.loader.exec_module(prod_mod)
        hub_cfg_path = self.tmp / "hub.json5"
        hub_cfg_path.write_bytes((NATIVELINK_DIR / "hub.json5").read_bytes())
        hub_env_path = self.tmp / "hub.env"
        hub_env_dict = {
            "NL_HUB_DATA": "/mnt/cache/nativelink",
            "NL_HUB_CAS_LARGE_MAX_BYTES": "3400000000000",
            "NL_HUB_CLIENT_LISTEN": "0.0.0.0:50051",
            "NL_HUB_WORKER_LISTEN": "0.0.0.0:50061",
            "NL_HUB_ADMIN_LISTEN": "127.0.0.1:50071",
            "NL_HEALTH_EXPECTED_WORKERS": "1",
        }
        hub_env_path.write_text("\n".join(f"{k}={v}" for k, v in hub_env_dict.items()) + "\n")
        hub_bin = self.tmp / "fake-hub"
        hub_version = "nativelink 1.8.6+spinyfin.c19612069f4c"
        hub_bin.write_text(f"#!/bin/sh\necho '{hub_version}'\n")
        hub_bin.chmod(0o755)
        (home1 / "nativelink/release-state.json").write_text(json.dumps({"nativelink_version": hub_version}))
        worker_path.write_text(spot_cfg)
        proc_root = self.tmp / "proc"
        pid_dir = proc_root / "101"
        pid_dir.mkdir(parents=True)
        (pid_dir / "exe").write_bytes(hub_bin.read_bytes())
        (pid_dir / "cmdline").write_bytes(f"{hub_bin}\0{hub_cfg_path.resolve()}\0".encode())
        (pid_dir / "environ").write_bytes(
            b"\0".join(f"{k}={v}".encode() for k, v in hub_env_dict.items()) + b"\0"
        )
        stat_fields = ["S"] + ["0"] * 18 + ["0"] + ["0"] * 5
        (pid_dir / "stat").write_text(f"101 (nativelink) {' '.join(stat_fields)}\n")
        (proc_root / "stat").write_text(f"btime {int(hub_cfg_path.stat().st_mtime) + 10}\n")
        real_att = prod_mod.attest(
            host=vm1,
            worker_config=worker_path,
            hub_config=hub_cfg_path,
            hub_env_path=hub_env_path,
            hub_binary=hub_bin,
            producer_path=producer,
            mono_commit_fn=lambda: "a" * 40,
            proc_root=proc_root,
            systemctl_show_fn=lambda _svc: {"ActiveState": "active", "MainPID": "101"},
            fetch_workers_fn=lambda _addr: [
                {
                    "id": "static-1",
                    "platform_properties": {"worker-host": "static", "worker_tier": "local", "local_only": "1"},
                }
            ],
        )
        att_path.write_text(json.dumps(real_att))
        admit_mod.verify(home1, vm1)
        (home1 / "nativelink/release-state.json").write_text(json.dumps({"nativelink_version": "nativelink fixture"}))
        producer.write_text("# fixture producer\n")
        attest()
        admit_mod.verify(home1, vm1)
        spot = json.loads(att_path.read_text())["spot_spillover"]
        for changes in (
            {"hub_version": "nativelink older"},
            {"scheduler": "OTHER"},
            {"producer_sha256": "c" * 64},
            {"property_types": {**{key: "exact" for key in admit_mod.EXACT_KEYS}, "worker-host": "priority"}},
            {"spot_spillover": None},
            {"spot_spillover": {**spot, "spot_hosts": [vm1 + "x", vm2]}},
            {"spot_spillover": {**spot, "quarantined_hosts": ["stranger"]}},
            {"spot_spillover": {**spot, "quarantine_on_connect": False}},
            {"static_workers": []},
            {"static_workers": [{"worker-host": "static", "worker_tier": "local"}]},
        ):
            attest(**changes)
            with self.assertRaises(RuntimeError, msg=str(changes)):
                admit_mod.verify(home1, vm1)
        attest()
        worker_path.write_text(spot_cfg + "\n")
        with self.assertRaisesRegex(RuntimeError, "worker_config_sha256"):
            admit_mod.verify(home1, vm1)
        for bad_cfg, message in (
            (spot_cfg.replace('["spot"]', '["spot", "local"]'), "worker_tier"),
            (spot_cfg.replace("cpu_count:", 'local_only: { values: ["1"] }, cpu_count:'), "local_only"),
            (spot_cfg.replace(f'values: ["{vm1}"]', f'values: ["{vm1}x"]'), "worker-host"),
        ):
            worker_path.write_text(bad_cfg)
            attest()
            with self.assertRaisesRegex(RuntimeError, message):
                admit_mod.verify(home1, vm1)

        # Exercise main's --exec branch after mount checks, using actual admission
        # subprocesses and intercepting execv so forwarded argv remains observable.
        env = {"NL_CHECK_ROOT": str(fake_root), "NL_CHECK_MOUNTPOINT": str(fake_mp), "NL_CHECK_HOME": str(home1)}
        with mock.patch.dict(os.environ, env), mock.patch.object(guard_mod, "check"), mock.patch.object(guard_mod.os, "execv") as execute:
            admit_script.unlink()
            with self.assertRaisesRegex(RuntimeError, "missing executable"):
                guard_mod.main(["--exec", "/worker", "config with spaces", "--flag"])
            execute.assert_not_called()
            admit_script.write_text("raise SystemExit(78)\n")
            admit_script.chmod(0o755)
            with self.assertRaisesRegex(RuntimeError, "admission check failed"):
                guard_mod.main(["--exec", "/worker"])
            execute.assert_not_called()
            admit_script.write_text("raise SystemExit(0)\n")
            guard_mod.main(["--exec", "/worker", "config with spaces", "--flag"])
            execute.assert_called_once_with("/worker", ["/worker", "config with spaces", "--flag"])
        # The script entrypoint maps dispatch failures to the service's exit 78.
        dispatch_script = self.tmp / "dispatch.py"
        dispatch_script.write_text(guard_source.replace('    check(\n', '    (lambda **kwargs: None)(\n'))
        admit_script.unlink()
        result = subprocess.run([sys.executable, str(dispatch_script), "--exec", "/worker"], env={**os.environ, **env}, capture_output=True, text=True)
        self.assertEqual(result.returncode, 78, result.stderr)
        admit_script.write_text("raise SystemExit(1)\n")
        admit_script.chmod(0o755)
        result = subprocess.run([sys.executable, str(dispatch_script), "--exec", "/worker"], env={**os.environ, **env}, capture_output=True, text=True)
        self.assertEqual(result.returncode, 78, result.stderr)

    def test_spot_memory_budget_is_independent_of_slots_and_checks_ram(self) -> None:
        step = self._step_by_marker("check-ephemeral-ready: REFUSED")
        source = extract_python_heredocs(step)[1]
        home = self.tmp / "memory-home"
        dest = home / ".config/systemd/user/nativelink-worker.service.d/memory.conf"
        dest.parent.mkdir(parents=True)
        for slots in (8, 32):
            with self.subTest(slots=slots), mock.patch.dict(os.environ, {"SLOTS": str(slots)}):
                with mock.patch.object(Path, "home", return_value=home), mock.patch.object(
                    Path, "read_text", return_value=f"MemTotal: {126 * 1024 * 1024} kB\n"
                ):
                    exec(compile(source, "J23-memory", "exec"), {})
                self.assertEqual(dest.read_text(), "[Service]\nMemoryHigh=112G\nMemoryMax=120G\nOOMScoreAdjust=300\n")
        dest.unlink()
        with mock.patch.object(Path, "home", return_value=home), mock.patch.object(
            Path, "read_text", return_value=f"MemTotal: {64 * 1024 * 1024} kB\n"
        ), self.assertRaisesRegex(AssertionError, "MemoryMax=120G exceeds RAM budget"):
            exec(compile(source, "J23-memory", "exec"), {})
        self.assertFalse(dest.exists())

    def test_session_slot_override_changes_only_the_cpu_count(self) -> None:
        step = self._step_by_marker("check-ephemeral-ready: REFUSED")
        source = extract_python_heredocs(step)[2]
        home = self.tmp / "override-home"
        worker = home / "nativelink/worker.json5"
        worker.parent.mkdir(parents=True)
        rendered = 'max_inflight_tasks: 32,\ncpu_count: { values: ["32"] },\n'
        worker.write_text(rendered, encoding="utf-8")

        def lower(slots: str) -> None:
            with mock.patch.object(Path, "home", return_value=home), mock.patch.object(sys, "argv", ["-", slots]):
                exec(compile(source, "J23-slots", "exec"), {})

        lower("24")
        self.assertEqual(worker.read_text(encoding="utf-8"), rendered.replace('["32"]', '["24"]'))
        for bad in ("0", "33"):
            with self.subTest(slots=bad), self.assertRaisesRegex(AssertionError, "slots must be 1-32"):
                lower(bad)
        worker.write_text("max_inflight_tasks: 32,\n", encoding="utf-8")
        with self.assertRaisesRegex(AssertionError, "expected one cpu_count value"):
            lower("24")

    def test_spot_render_refuses_wrong_tier_labels_without_writing_a_config(self) -> None:
        render_script = self.tmp / "render_spot.py"
        render_script.write_text(
            extract_python_heredocs(self._step_by_marker("SPOT_WORKER_CONFIG_OK"))[0], encoding="utf-8")
        host = next(h.name for h in self.rb.hosts.values() if h.cls == "azure-spot")
        machine_id = self.tmp / "machine-id"
        machine_id.write_text("1" * 32 + "\n")
        ssh_pub = self.tmp / "ssh.pub"
        ssh_pub.write_text("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFirstVmKey vm\n")
        # Each defect wraps the real renderer in a copy of the checkout J21 reads.
        defects = (
            # A checkout whose renderer ignores the tier renders a static worker.
            ("worker_tier", """
_render = render
def render(host, source):
    return _render({key: value for key, value in host.items() if key != "tier"}, source)
"""),
            ("local_only", """
_render = render
def render(host, source):
    files = _render(host, source)
    files["worker.json5"] = files["worker.json5"].replace(
        b"cpu_count:", b'local_only: { values: ["1"] }, cpu_count:')
    return files
"""),
        )
        for label, defect in defects:
            with self.subTest(label=label):
                source = self.tmp / label / "nativelink"
                shutil.copytree(NATIVELINK_DIR / "release", source / "release")
                for name in ("spot_routing_attestation.py", "headcrash-worker/worker.json5"):
                    (source / name).parent.mkdir(exist_ok=True)
                    (source / name).write_bytes((NATIVELINK_DIR / name).read_bytes())
                renderer = source / "release/config.py"
                renderer.chmod(0o644)
                renderer.write_bytes(renderer.read_bytes() + defect.encode())
                home = self.tmp / label / "home"
                (home / "nativelink").mkdir(parents=True)
                (home / "nativelink/hub-endpoint.env").write_text("NL_SPOT_HUB_HOST=rbe.dubh.org\n")
                result = subprocess.run(
                    [sys.executable, "-B", str(render_script)],
                    env={
                        **os.environ,
                        "HOST": host,
                        "CAP": "257698037760",
                        "DATA": "/mnt/ephemeral/nativelink-linux-worker/v1.8",
                        "PEER_IDENTITY_JSON": "",
                        "NL_TEST_HOME": str(home),
                        "NL_REPO_NATIVELINK": str(source),
                        "NL_TEST_HOSTNAME": host,
                        "NL_TEST_MACHINE_ID": str(machine_id),
                        "NL_TEST_SSH_PUB": str(ssh_pub),
                        "NL_TEST_TAILSCALE_IP": "100.90.0.11",
                    },
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertIn(label, result.stderr)
                self.assertNotIn("SPOT_WORKER_CONFIG_OK", result.stdout)
                self.assertFalse((home / "nativelink/worker.json5").exists())

    def test_interruptible_host_in_hosts_json_blocks_rollout_and_trips_failure_limit(self) -> None:
        release_dir = NATIVELINK_DIR / "release"
        sys.path.insert(0, str(release_dir))
        try:
            import controller
            import health
            import worker_policy
        finally:
            sys.path.remove(str(release_dir))

        fleet = json.loads((release_dir / "hosts.json").read_text(encoding="utf-8"))
        spot_host = {
            "name": "horza",
            "platform": "linux-x86_64",
            "user": "bduff",
            "home": "/home/bduff",
            "hub_host": "rbe.dubh.org",
            "remote_cache_compression": True,
            "slots": 8,
            "store_cap": 257698037760,
            "data": "/mnt/ephemeral/nativelink-linux-worker/v1.8",
        }
        online_workers = [
            {
                "id": f"{h['name']}-online",
                "is_paused": False,
                "is_draining": False,
                "max_inflight_tasks": h["slots"],
                "platform_properties": {
                    "worker-host": h["name"],
                    "cpu_count": str(h["slots"]),
                },
            }
            for h in fleet["hosts"]
        ]

        class _FakeScheduler(health.Scheduler):
            def __init__(self, connected: list[dict]) -> None:
                super().__init__("http://127.0.0.1:50071")
                self._connected = connected

            def workers(self) -> list[dict]:
                return list(self._connected)

        # Healthy baseline fleet without the offline Spot host passes fleet_ready.
        controller.fleet_ready(_FakeScheduler(online_workers), fleet["hosts"])

        # Enrolling an offline/deallocated Spot host in hosts.json immediately blocks fleet_ready.
        with self.assertRaisesRegex(RuntimeError, "Fleet inventory mismatch"):
            controller.fleet_ready(_FakeScheduler(online_workers), [*fleet["hosts"], spot_host])

        # Two consecutive automatic rollout failures against an offline host trip FAILURE_LIMIT=2 and stop rollouts.
        state_dir = self.tmp / "release_state"

        def _failing_runner(_cmd, **_kwargs):
            return types.SimpleNamespace(returncode=1)

        self.assertEqual(worker_policy.run(state_dir, True, ["deploy"], runner=_failing_runner), 1)
        self.assertEqual(worker_policy.run(state_dir, True, ["deploy"], runner=_failing_runner), 1)
        with self.assertRaisesRegex(RuntimeError, "Automatic worker rollouts stopped after 2 failed"):
            worker_policy.run(state_dir, True, ["deploy"], runner=_failing_runner)


if __name__ == "__main__":
    unittest.main()
