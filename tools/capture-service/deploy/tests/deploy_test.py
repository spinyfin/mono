"""Capture fleet pack, install, rollout, TLS rotation, and pipeline wiring."""

from __future__ import annotations

import copy
import io
import json
import os
from pathlib import Path
import plistlib
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest
from unittest import mock

REPO = Path(os.environ["TEST_SRCDIR"]) / os.environ["TEST_WORKSPACE"]
DEPLOY = REPO / "tools/capture-service/deploy"
NL_RELEASE = REPO / "tools/remote-execution/nativelink/release"
os.environ["NATIVELINK_RELEASE_DIR"] = str(NL_RELEASE)
os.environ["CAPTURE_DEPLOY_DIR"] = str(DEPLOY)
sys.path.insert(0, str(NL_RELEASE))
sys.path.insert(0, str(DEPLOY))

import controller  # noqa: E402
import install  # noqa: E402
import service_install  # noqa: E402


def _write(path, data=b"binary\n", mode=0o644):
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data if isinstance(data, bytes) else data.encode())
    path.chmod(mode)
    return path


def _binaries(root):
    for name in install.BINARIES:
        _write(root / name, f"{name}\n".encode(), 0o755)
    return root


def _capture_config(**overrides):
    config = json.loads((DEPLOY / "config.json").read_text(encoding="utf-8"))
    config.update(overrides)
    return config


def _host(home, name="anaplian"):
    return {"name": name, "platform": "darwin-arm64", "user": "brianduff", "home": str(home)}


def _indented_ioreg_plist(locked: bool) -> str:
    value = "<true/>" if locked else "<false/>"
    return (
        '<?xml version="1.0" encoding="UTF-8"?>\n'
        '<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" '
        '"http://www.apple.com/DTDs/PropertyList-1.0.dtd">\n'
        '<plist version="1.0">\n'
        "<dict>\n"
        "\t<key>IOConsoleUsers</key>\n"
        "\t<array>\n"
        "\t\t<dict>\n"
        "\t\t\t<key>kCGSSessionOnConsoleKey</key>\n"
        "\t\t\t<true/>\n"
        "\t\t\t<key>CGSSessionScreenIsLocked</key>\n"
        f"\t\t\t{value}\n"
        "\t\t</dict>\n"
        "\t</array>\n"
        "</dict>\n"
        "</plist>\n"
    )


def _fake_displays_json(has_display: bool) -> str:
    return json.dumps({
        "SPDisplaysDataType": [
            {"spdisplays_ndrvs": [{"_name": "Built-in Display"}] if has_display else []}
        ]
    })


def _make_journal(root: Path, job_id: str, phase: str) -> Path:
    journal = root / "jobs" / job_id / "ownership.json"
    journal.parent.mkdir(parents=True, exist_ok=True)
    journal.write_text(json.dumps({"phase": phase}) + "\n", encoding="utf-8")
    return journal


class PackTests(unittest.TestCase):
    def test_controller_imports_and_runs_in_fresh_process_without_pythonpath(self):
        env = {k: v for k, v in os.environ.items() if k != "PYTHONPATH"}
        env.pop("CAPTURE_DEPLOY_DIR", None)
        env.pop("NATIVELINK_RELEASE_DIR", None)
        result = subprocess.run(
            [sys.executable, "-B", str(DEPLOY / "controller.py"), "--help"],
            env=env, capture_output=True, text=True, check=False,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("pack", result.stdout)
        self.assertIn("deploy", result.stdout)
        self.assertIn("install-engine", result.stdout)

    def test_pack_bundle_is_darwin_only_and_pins_prerequisites(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            binaries = _binaries(tmp / "bin")
            repo = tmp / "repo"
            installer = repo / "tools/boss/installer"
            installer.mkdir(parents=True)
            for name in ("sign-boss-app.sh", "sign-standalone-tool.sh", "signing-keychain.sh"):
                (installer / name).write_text("#!/bin/sh\n", encoding="utf-8")
            output = tmp / "out"
            archive = controller.pack_bundle(
                repo, binaries, output, "0.1.1",
                prerequisites={"bazel": "9.3.3", "jj": "0.26.0", "cube": "0.1.0"},
            )
            self.assertEqual(archive.name, "capture-service-0.1.1-darwin-arm64.tar.gz")
            dest = tmp / "unpacked"
            install.unpack(archive, service_install.digest(archive), dest)
            manifest = json.loads((dest / "manifest.json").read_text())
            self.assertEqual(manifest["product"], "capture-service")
            self.assertEqual(manifest["platform"], "darwin-arm64")
            self.assertEqual(manifest["prerequisites"]["bazel"], "9.3.3")
            self.assertEqual(manifest["prerequisites"]["helper"], "com.brianduff.capture-helper")
            hosts = json.loads((NL_RELEASE / "hosts.json").read_text())
            darwin = [h["name"] for h in hosts["hosts"] if h["platform"] == "darwin-arm64"]
            linux = [h["name"] for h in hosts["hosts"] if h["platform"].startswith("linux")]
            for name in darwin:
                record = json.loads((dest / "hosts" / name / "host.json").read_text())
                self.assertEqual(record["name"], name)
                self.assertEqual(record["platform"], "darwin-arm64")
            for name in linux:
                self.assertFalse((dest / "hosts" / name).exists(), name)
            runtime_names = {p.name for p in (dest / "runtime").iterdir()}
            self.assertEqual(runtime_names, {"install.py", "service_install.py"})
            self.assertNotIn("nativelink", (dest / "capture-config.json").read_text())

    def test_malformed_archives_rejected_by_shared_unpack(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            cases = [
                ("escape", "../evil"),
                ("absolute", "/etc/passwd"),
                ("symlink", "link"),
            ]
            for label, member_name in cases:
                archive = tmp / f"{label}.tar.gz"
                with tarfile.open(archive, "w:gz") as tar:
                    if label == "symlink":
                        info = tarfile.TarInfo(name=member_name)
                        info.type = tarfile.SYMTYPE
                        info.linkname = "/tmp/target"
                        tar.addfile(info)
                    else:
                        data = b"bad"
                        info = tarfile.TarInfo(name=member_name)
                        info.size = len(data)
                        tar.addfile(info, io.BytesIO(data))
                with self.assertRaisesRegex(ValueError, "Unsafe archive member"):
                    install.unpack(archive, service_install.digest(archive), tmp / f"out-{label}")

    def test_darwin_hosts_puts_canary_first(self):
        fleet = json.loads((NL_RELEASE / "hosts.json").read_text())
        ordered = controller.darwin_hosts(fleet, _capture_config())
        self.assertEqual(ordered[0]["name"], "anaplian")
        self.assertTrue(all(h["platform"] == "darwin-arm64" for h in ordered))
        self.assertGreater(len(ordered), 1)

    def test_unknown_canary_is_rejected(self):
        fleet = json.loads((NL_RELEASE / "hosts.json").read_text())
        with self.assertRaisesRegex(ValueError, "canary"):
            controller.darwin_hosts(fleet, _capture_config(canary="not-a-host"))

    def test_default_nativelink_release_is_under_tools(self):
        with mock.patch.dict(os.environ):
            os.environ.pop("NATIVELINK_RELEASE_DIR", None)
            os.environ.pop("CAPTURE_DEPLOY_DIR", None)
            with mock.patch.object(controller, "_deploy_dir", return_value=DEPLOY):
                path = controller._nativelink_release()
        self.assertEqual(
            path, DEPLOY.parents[1] / "remote-execution" / "nativelink" / "release",
        )
        self.assertTrue((path / "hosts.json").is_file())
        self.assertTrue((path / "service_install.py").is_file())

    def test_controller_binds_capture_install_not_nativelink(self):
        self.assertIs(controller.capture_install, install)
        self.assertEqual(controller.BINARIES, install.BINARIES)
        self.assertEqual(controller.capture_install.SERVICE_LABEL, "com.brianduff.capture-service")
        self.assertFalse(hasattr(controller.capture_install, "MACOS_LABEL"))


class InstallTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.home = Path(self.tmp.name) / "Users" / "brianduff"
        self.home.mkdir(parents=True)
        self.release = Path(self.tmp.name) / "release"
        _binaries(self.release)
        for name in (
            "com.brianduff.capture-service.plist",
            "com.brianduff.capture-watchdog.plist",
        ):
            shutil.copy2(DEPLOY / name, self.release / name)
        shutil.copy2(DEPLOY / "config.json", self.release / "capture-config.json")
        host = _host(self.home)
        (self.release / "hosts" / host["name"]).mkdir(parents=True)
        (self.release / "hosts" / host["name"] / "host.json").write_text(
            json.dumps(host) + "\n"
        )
        files = {str(p.relative_to(self.release)): service_install.digest(p)
                 for p in self.release.rglob("*") if p.is_file()}
        (self.release / "manifest.json").write_text(json.dumps({
            "product": "capture-service",
            "version": "0.1.1",
            "platform": "darwin-arm64",
            "prerequisites": {"bazel": "9.3.3", "jj": "0.26.0", "helper": "com.brianduff.capture-helper"},
            "files": files,
        }) + "\n")
        self.config = json.loads((DEPLOY / "config.json").read_text())
        self.inst = install.Installation(self.release, host, "ABCDEF1234", self.config)

    def test_install_module_does_not_import_nativelink_drain_or_health(self):
        source = (DEPLOY / "install.py").read_text(encoding="utf-8")
        for name in ("from health", "import health", "from config", "import config",
                     "Scheduler", "nativelink"):
            self.assertNotIn(name, source)

    def test_validate_capture_config_rejects_unknown_and_unsupported_values(self):
        install.validate_capture_config(self.config)
        bad_unknown = copy.deepcopy(self.config)
        bad_unknown["bogus"] = True
        with self.assertRaisesRegex(ValueError, "Unknown keys"):
            install.validate_capture_config(bad_unknown)
        bad_slots = copy.deepcopy(self.config)
        bad_slots["capacity"]["slots_per_host"] = 2
        with self.assertRaisesRegex(ValueError, "slots_per_host"):
            install.validate_capture_config(bad_slots)
        bad_retention = copy.deepcopy(self.config)
        bad_retention["capacity"]["retention_seconds"] = 0
        with self.assertRaisesRegex(ValueError, "retention_seconds"):
            install.validate_capture_config(bad_retention)
        bad_repos = copy.deepcopy(self.config)
        bad_repos["allowed_repositories"] = []
        with self.assertRaisesRegex(ValueError, "allowed_repositories"):
            install.validate_capture_config(bad_repos)

    def test_installed_binaries_are_distinct_from_cube_pool_directory(self):
        with mock.patch.object(self.inst, "signature"):
            self.inst.write_installation()
        self.assertTrue(self.inst.pool_dir.is_dir())
        self.assertTrue(self.inst.home_dir.is_dir())
        for name in install.BINARIES:
            exe = self.inst.bin_dir / name
            self.assertTrue(exe.is_file())
            self.assertNotEqual(exe.resolve(), self.inst.pool_dir.resolve())
        service_cfg = json.loads((self.inst.root / "config.json").read_text())
        self.assertEqual(service_cfg["runner"]["cube"], str(self.inst.bin_dir / "cube"))
        self.assertEqual(service_cfg["runner"]["service_root"], str(self.inst.root))
        self.assertEqual(service_cfg["runner"]["allowed_repositories"], ["spinyfin/mono"])
        self.assertEqual(service_cfg["runner"]["slots_per_host"], 1)
        self.assertEqual(service_cfg["runner"]["retention_seconds"], 86400)
        self.assertEqual(service_cfg["runner"]["capture_helper"], str(self.inst.bin_dir / "capture-helper"))
        self.assertEqual(service_cfg["runner"]["capture_team_id"], "ABCDEF1234")

    def test_pool_preflight_runs_cube_against_generated_service_root(self):
        with mock.patch.object(self.inst, "signature"):
            self.inst.write_installation()
        seen = []

        def fake_cube(cmd, **kwargs):
            seen.append((cmd, kwargs.get("env", {}).get("CUBE_DATA_DIR")))
            return mock.Mock(returncode=0, stdout='{"workspaces":[]}\n', stderr="")

        missing = self.inst.pool_preflight(self.inst.bin_dir / "cube", run_cmd=fake_cube)
        self.assertEqual(missing, [])
        self.assertEqual(len(seen), 1)
        self.assertEqual(seen[0][1], str(self.inst.pool_dir))
        self.assertIn("spinyfin/mono", seen[0][0])

    def test_verify_release_rejects_symlink(self):
        target = self.release / "capture-service"
        evil = self.release / "link-out"
        evil.symlink_to(target)
        files = json.loads((self.release / "manifest.json").read_text())
        files["files"]["link-out"] = service_install.digest(target)
        (self.release / "manifest.json").write_text(json.dumps(files) + "\n")
        with self.assertRaisesRegex(ValueError, "Unsafe"):
            install.verify_release(self.release)

    def test_parse_ioreg_screen_locked_handles_indented_plist(self):
        self.assertTrue(install.parse_ioreg_screen_locked(_indented_ioreg_plist(True)))
        self.assertFalse(install.parse_ioreg_screen_locked(_indented_ioreg_plist(False)))

    def test_gui_preflight_honours_require_aqua_and_require_display(self):
        cfg = copy.deepcopy(self.config)
        cfg["render"]["require_aqua_session"] = False
        cfg["render"]["require_display"] = True
        inst = install.Installation(self.release, _host(self.home), "ABCDEF1234", cfg)

        def fake_run(cmd, **kwargs):
            cmd = [str(c) for c in cmd]
            if cmd[:3] == ["stat", "-f", "%Su"]:
                return mock.Mock(returncode=0, stdout="brianduff\n", stderr="")
            if cmd[:1] == ["launchctl"]:
                raise AssertionError("launchctl should not run when require_aqua_session is false")
            if cmd[:1] == ["ioreg"]:
                return mock.Mock(returncode=0, stdout=_indented_ioreg_plist(False), stderr="")
            if cmd[:1] == ["system_profiler"]:
                return mock.Mock(returncode=0, stdout=_fake_displays_json(False), stderr="")
            return mock.Mock(returncode=0, stdout="", stderr="")

        with mock.patch.object(install.os, "getuid", return_value=501), \
                mock.patch.object(install.pwd, "getpwuid", return_value=mock.Mock(pw_name="brianduff")):
            report = inst.gui_preflight(run_cmd=fake_run)
        self.assertTrue(any("display" in m for m in report["missing"]))

    def test_helper_preflight_runs_in_gui_domain(self):
        commands = []

        def fake_run(cmd, **kwargs):
            commands.append([str(c) for c in cmd])
            return mock.Mock(
                returncode=0,
                stdout=json.dumps({"status": "ok"}),
                stderr="",
            )

        with mock.patch.object(install.os, "getuid", return_value=501):
            report = self.inst.helper_preflight(self.release / "capture-helper", run_cmd=fake_run)
        self.assertEqual(report["missing"], [])
        self.assertEqual(commands[0][:3], ["launchctl", "asuser", "501"])

    def test_preflight_names_missing_screen_recording(self):
        def fake_run(cmd, **kwargs):
            cmd = [str(c) for c in cmd]
            result = mock.Mock(returncode=0, stdout="", stderr="")
            if cmd[:3] == ["stat", "-f", "%Su"]:
                result.stdout = "brianduff\n"
            elif cmd[:2] == ["launchctl", "print"]:
                result.stdout = "session = Aqua\n"
            elif "capture-helper" in " ".join(cmd) and cmd[-1] == "preflight":
                result.stdout = json.dumps({
                    "status": "error",
                    "code": "screen_recording_denied",
                    "message": "Screen Recording is not granted",
                })
                result.returncode = 1
            elif cmd[:1] == ["ioreg"]:
                result.stdout = _indented_ioreg_plist(False)
            elif cmd[:1] == ["system_profiler"]:
                result.stdout = _fake_displays_json(True)
            elif "--version" in cmd:
                result.stdout = "bazel 9.3.3\n" if "bazel" in cmd[0] else "jj 0.26.0\n"
            return result

        with mock.patch.object(self.inst, "signature"), \
                mock.patch.object(install.os, "getuid", return_value=501), \
                mock.patch.object(install.pwd, "getpwuid", return_value=mock.Mock(pw_name="brianduff")):
            with self.assertRaises(install.PreflightFailed) as raised:
                self.inst.preflight(run_cmd=fake_run)
        self.assertIn("Screen Recording", str(raised.exception))
        self.assertIn("anaplian", str(raised.exception))

    def test_drain_waits_on_real_job_journals_and_fences_admission(self):
        journal = _make_journal(self.inst.root, "job-1", "cleaning")
        sleeps = []

        def fake_sleep(_seconds):
            sleeps.append(True)
            self.assertTrue(self.inst.drain_fence.is_file())
            journal.write_text(json.dumps({"phase": "complete"}) + "\n", encoding="utf-8")

        self.inst.drain(timeout_seconds=5, sleep=fake_sleep)
        self.assertTrue(sleeps)
        self.assertTrue(self.inst.drain_fence.is_file())
        self.assertFalse((self.home / "nativelink").exists())

    def test_drain_fails_on_quarantined_job_keeping_fence(self):
        _make_journal(self.inst.root, "job-q", "quarantined")
        with self.assertRaisesRegex(RuntimeError, "quarantined"):
            self.inst.drain(timeout_seconds=1, sleep=lambda _s: None)
        self.assertTrue(self.inst.drain_fence.is_file())

    def test_deploy_restores_previous_snapshot_and_verifies_on_failure(self):
        with mock.patch.object(self.inst, "signature"):
            self.inst.write_installation()
        start_calls = []

        def start_side_effect():
            start_calls.append(len(start_calls))
            if len(start_calls) == 1:
                raise RuntimeError("new version failed to start")

        with mock.patch.object(self.inst, "preflight", return_value=(
                json.loads((self.release / "manifest.json").read_text()), {})), \
                mock.patch.object(self.inst, "drain"), \
                mock.patch.object(self.inst, "stop"), \
                mock.patch.object(self.inst, "write_installation"), \
                mock.patch.object(self.inst, "start", side_effect=start_side_effect), \
                mock.patch.object(self.inst, "verify_running"), \
                mock.patch.object(self.inst, "restore_snapshot") as restore:
            with self.assertRaises(install.RestoredAfterFailure):
                self.inst.deploy()
        restore.assert_called_once()
        self.assertFalse(self.inst.drain_fence.exists())

    def test_deploy_raises_restore_failed_and_keeps_fence_when_restore_start_fails(self):
        with mock.patch.object(self.inst, "signature"):
            self.inst.write_installation()
        self.inst.write_drain_fence()

        with mock.patch.object(self.inst, "preflight", return_value=(
                json.loads((self.release / "manifest.json").read_text()), {})), \
                mock.patch.object(self.inst, "drain"), \
                mock.patch.object(self.inst, "stop"), \
                mock.patch.object(self.inst, "write_installation"), \
                mock.patch.object(self.inst, "start", side_effect=RuntimeError("always fails")), \
                mock.patch.object(self.inst, "restore_snapshot"):
            with self.assertRaises(install.RestoreFailed):
                self.inst.deploy()
        self.assertTrue(self.inst.drain_fence.is_file())
        saved = json.loads(self.inst.state_path.read_text())
        self.assertIsNotNone(saved.get("pending"))

    def test_first_install_failure_removes_partial_install_without_claiming_restore(self):
        with mock.patch.object(self.inst, "preflight", return_value=(
                json.loads((self.release / "manifest.json").read_text()), {})), \
                mock.patch.object(self.inst, "drain"), \
                mock.patch.object(self.inst, "stop"), \
                mock.patch.object(self.inst, "start", side_effect=RuntimeError("boot failed")):
            with self.assertRaises(install.FirstInstallFailed):
                self.inst.deploy()
        self.assertFalse((self.inst.bin_dir / "capture-service").exists())
        self.assertFalse((self.inst.root / "config.json").exists())

    def test_recover_pending_restores_previous_when_hub_fence_names_current_release(self):
        with mock.patch.object(self.inst, "signature"):
            self.inst.write_installation()
        previous = self.inst.snapshot()
        self.inst.state = {
            "version": "0.1.1",
            "release": str(self.release),
            "previous": previous,
            "previous_release": "/old",
        }
        install.save(self.inst.state_path, self.inst.state)
        self.inst.pending_release = self.release
        with mock.patch.object(self.inst, "stop"), \
                mock.patch.object(self.inst, "start"), \
                mock.patch.object(self.inst, "verify_running"), \
                mock.patch.object(self.inst, "restore_snapshot") as restore:
            self.inst.recover_pending()
        restore.assert_called_once_with(previous)

    def test_smoke_capture_verifies_png_and_complete_journal(self):
        cfg = copy.deepcopy(self.config)
        cfg["canary_capture"] = {
            "repo": "spinyfin/mono",
            "revision": "a" * 40,
            "plan_path": str(self.release / "plan.json"),
        }
        (self.release / "plan.json").write_text("{}\n")
        inst = install.Installation(self.release, _host(self.home), "ABCDEF1234", cfg)

        def fake_run(cmd, **kwargs):
            cmd = [str(c) for c in cmd]
            if "capture-helper" in " ".join(cmd) and cmd[-1] == "preflight":
                return mock.Mock(returncode=0, stdout='{"status":"ok"}', stderr="")
            if "run-once" in cmd:
                job_id = cmd[cmd.index("--job") + 1]
                _make_journal(inst.root, job_id, "complete")
                out = inst.root / "jobs" / job_id / "output"
                out.mkdir(parents=True)
                (out / "canary.png").write_bytes(install.PNG_SIGNATURE + b"fake")
                return mock.Mock(returncode=0, stdout="{}", stderr="")
            return mock.Mock(returncode=0, stdout="", stderr="")

        with mock.patch.object(inst, "verify_running"), \
                mock.patch.object(install.os, "getuid", return_value=501):
            report = inst.smoke_capture(run_cmd=fake_run)
        self.assertEqual(report["phase"], "complete")
        self.assertEqual(len(report["artifacts"]), 1)

    def test_tls_ca_bundle_overlap_and_same_version_rotation(self):
        ca1 = b"-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n"
        ca2 = b"-----BEGIN CERTIFICATE-----\nBBBB\n-----END CERTIFICATE-----\n"
        merged = install.merge_ca_bundles(ca1, ca2, ca1)
        self.assertEqual(merged.count(b"BEGIN CERTIFICATE"), 2)
        self.assertIn(b"AAAA", merged)
        self.assertIn(b"BBBB", merged)

        tls = self.home / "capture-service" / "tls"
        tls.mkdir(parents=True)
        _write(tls / "server.pem", b"old-cert\n")
        _write(tls / "server-key.pem", b"old-key\n", 0o600)
        _write(tls / "client-ca.pem", ca1)
        self.inst.install_tls({
            "cert": b"new-cert\n",
            "key": b"new-key\n",
            "ca": ca2,
        }, previous_ca=ca1)
        self.assertFalse((tls / "previous-server.pem").exists())
        self.assertEqual((tls / "server.pem").read_bytes(), b"new-cert\n")
        self.assertEqual(oct(os.stat(tls / "server-key.pem").st_mode & 0o777), "0o600")
        self.assertEqual((tls / "client-ca.pem").read_bytes().count(b"BEGIN CERTIFICATE"), 2)

        # Same-version deploy still rotates TLS when material differs.
        self.inst.bin_dir.mkdir(parents=True, exist_ok=True)
        shutil.copy2(self.release / "capture-service", self.inst.bin_dir / "capture-service")
        self.inst.state = {"version": "0.1.1", "release": str(self.release)}
        new_tls = {"cert": b"rotated-cert\n", "key": b"rotated-key\n", "ca": ca2}
        with mock.patch.object(self.inst, "preflight", return_value=(
                json.loads((self.release / "manifest.json").read_text()), {})), \
                mock.patch.object(self.inst, "rotate_tls") as rotate, \
                mock.patch.object(self.inst, "_service_active", return_value=True):
            self.inst.deploy(tls_material=new_tls)
        rotate.assert_called_once_with(new_tls)

    def test_issue_server_cert_creates_san_leaf_and_ca(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            ca_key = tmp / "ca-key.pem"
            ca_cert = tmp / "ca.pem"
            _write(ca_key, b"key\n", 0o600)
            _write(ca_cert, b"-----BEGIN CERTIFICATE-----\nCA\n-----END CERTIFICATE-----\n", 0o644)
            calls = []

            def fake_run(cmd, **kwargs):
                calls.append([str(c) for c in cmd])
                if "-out" in cmd:
                    out = Path(cmd[cmd.index("-out") + 1])
                    out.write_bytes(b"pem\n")
                if "-keyout" in cmd:
                    out = Path(cmd[cmd.index("-keyout") + 1])
                    out.write_bytes(b"key\n")
                return mock.Mock(returncode=0, stdout="", stderr="")

            with mock.patch.object(controller.subprocess, "run", side_effect=fake_run):
                leaf_dir = controller.issue_server_cert(
                    ca_cert, ca_key, "anaplian.local", 30, tmp / "leaf"
                )
            self.assertTrue((leaf_dir / "server.pem").is_file())
            self.assertTrue((leaf_dir / "server-key.pem").is_file())
            self.assertTrue((leaf_dir / "client-ca.pem").is_file())
            self.assertFalse((leaf_dir / "server.csr").exists())
            self.assertFalse((leaf_dir / "san.cnf").exists())
            self.assertEqual(oct(os.stat(leaf_dir / "server-key.pem").st_mode & 0o777), "0o600")
            self.assertTrue(any("subjectAltName=DNS:anaplian.local" in " ".join(c) for c in calls))
            self.assertTrue(any("-days" in c and "30" in c for c in calls))

    def test_render_plist_substitutes_bin_home_port_and_hostname(self):
        rendered = install.render_plist(
            DEPLOY / "com.brianduff.capture-service.plist",
            "/Users/brianduff", 7443, "anaplian.local",
        )
        plist = plistlib.loads(rendered)
        self.assertEqual(plist["Label"], "com.brianduff.capture-service")
        self.assertEqual(
            plist["ProgramArguments"][0],
            "/Users/brianduff/capture-service/bin/capture-service",
        )
        self.assertIn("0.0.0.0:7443", plist["ProgramArguments"])
        self.assertEqual(plist["LimitLoadToSessionType"], "Aqua")
        self.assertEqual(plist["ProcessType"], "Interactive")
        self.assertTrue(plist["KeepAlive"])
        self.assertEqual(plist["EnvironmentVariables"]["CAPTURE_HOSTNAME"], "anaplian.local")
        watchdog = plistlib.loads(install.render_plist(
            DEPLOY / "com.brianduff.capture-watchdog.plist",
            "/Users/brianduff", 7443, "anaplian.local",
        ))
        self.assertEqual(
            watchdog["ProgramArguments"][0],
            "/Users/brianduff/capture-service/bin/capture-runner",
        )
        self.assertEqual(watchdog["Label"], "com.brianduff.capture-watchdog")
        self.assertIn("watch-host", watchdog["ProgramArguments"])


class RolloutTests(unittest.TestCase):
    def test_rollout_is_canary_then_serial_and_stops_on_restore(self):
        fleet = json.loads((NL_RELEASE / "hosts.json").read_text())
        hosts = controller.darwin_hosts(fleet, _capture_config())[:3]
        transport = mock.Mock()
        transport.stage.side_effect = lambda host, archive, version: Path(
            f"/Users/brianduff/capture-service/releases/{version}"
        )
        calls = []

        def install_side_effect(host, command, *args, **kwargs):
            calls.append((host["name"], command))
            if command == "deploy" and host["name"] != hosts[0]["name"]:
                raise controller.DeployRestoredError("restored")
            return mock.Mock()

        transport.install.side_effect = install_side_effect
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            archive = tmp / "capture-service-0.1.1-darwin-arm64.tar.gz"
            archive.write_bytes(b"archive")
            tls = tmp / "tls"
            tls.mkdir()
            for name in ("ca.pem", "ca-key.pem", "engine-client.pem", "engine-client-key.pem"):
                _write(tls / name, b"x\n", 0o600 if name.endswith("key.pem") else 0o644)
            state_dir = tmp / "state"
            state_dir.mkdir()
            state_path = state_dir / "pending.json"
            with mock.patch.object(controller, "issue_server_cert", return_value=tls), \
                    mock.patch.object(controller, "diagnose"):
                with self.assertRaises(controller.DeployRestoredError):
                    controller.rollout_from_manifest(
                        hosts, archive, transport, "ABCDEF1234", state_path, tls,
                        tmp / "diagnose", _capture_config(), state_dir,
                    )
        staged_hosts = [c.args[0]["name"] for c in transport.stage.call_args_list]
        self.assertEqual(staged_hosts, [h["name"] for h in hosts])
        deployed = [name for name, command in calls if command == "deploy"]
        self.assertEqual(deployed[0], "anaplian")
        self.assertEqual(len(deployed), 2)
        self.assertFalse(state_path.exists())

    def test_rollout_rolls_back_on_smoke_or_diagnose_failure(self):
        host = _host("/Users/brianduff")
        for failing in ("smoke", "diagnose"):
            calls = []
            transport = mock.Mock()
            transport.stage.return_value = Path("/Users/brianduff/capture-service/releases/0.1.1")

            def install_side_effect(_host, command, *args, **kwargs):
                calls.append(command)
                if failing == "smoke" and command == "smoke":
                    raise RuntimeError("smoke failed")
                return mock.Mock()

            transport.install.side_effect = install_side_effect
            with tempfile.TemporaryDirectory() as tmp:
                tmp = Path(tmp)
                archive = tmp / "capture-service-0.1.1-darwin-arm64.tar.gz"
                archive.write_bytes(b"archive")
                tls = tmp / "tls"
                tls.mkdir()
                for name in ("ca.pem", "ca-key.pem", "engine-client.pem", "engine-client-key.pem"):
                    _write(tls / name, b"x\n", 0o600 if name.endswith("key.pem") else 0o644)
                state_dir = tmp / "state"
                state_dir.mkdir()
                state_path = state_dir / "pending.json"
                diagnose_side_effect = RuntimeError("diagnose failed") if failing == "diagnose" else None
                with mock.patch.object(controller, "issue_server_cert", return_value=tls), \
                        mock.patch.object(controller, "diagnose", side_effect=diagnose_side_effect):
                    with self.assertRaisesRegex(RuntimeError, "restored"):
                        controller.rollout_from_manifest(
                            [host], archive, transport, "ABCDEF1234", state_path, tls,
                            tmp / "diagnose", _capture_config(), state_dir,
                        )
            self.assertIn("recover_pending", calls)
            self.assertFalse(state_path.exists())

    def test_preflight_failure_names_hosts_and_skips_deploy(self):
        host = _host("/Users/brianduff")
        transport = mock.Mock()
        transport.stage.return_value = Path("/Users/brianduff/capture-service/releases/0.1.1")
        transport.install.side_effect = controller.PreflightFailed("anaplian is missing a GUI session")
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            archive = tmp / "capture-service-0.1.1-darwin-arm64.tar.gz"
            archive.write_bytes(b"archive")
            tls = tmp / "tls"
            tls.mkdir()
            _write(tls / "ca.pem", b"ca\n")
            state_dir = tmp / "state"
            state_dir.mkdir()
            with self.assertRaisesRegex(RuntimeError, "anaplian"):
                controller.rollout_from_manifest(
                    [host], archive, transport, "ABCDEF1234", state_dir / "pending.json",
                    tls, tmp / "diagnose", _capture_config(), state_dir,
                )
        commands = [c.args[1] for c in transport.install.call_args_list]
        self.assertEqual(commands, ["preflight"])

    def test_pending_fence_blocks_a_second_rollout(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            (tmp / "pending.json").write_text('{"host": "anaplian"}\n')
            with self.assertRaisesRegex(RuntimeError, "Interrupted"):
                controller.rollout_from_manifest(
                    [_host("/Users/brianduff")], tmp / "capture-service-0.1.1-darwin-arm64.tar.gz",
                    mock.Mock(), "ABCDEF1234", tmp / "pending.json", tmp, tmp / "d",
                    _capture_config(), tmp,
                )

    def test_engine_inventory_v1_and_identity_delivery_excludes_ca_key(self):
        fleet = json.loads((NL_RELEASE / "hosts.json").read_text())
        hosts = controller.darwin_hosts(fleet, _capture_config())
        payload = controller.endpoints_payload(hosts, _capture_config())
        self.assertEqual(set(payload.keys()), {"version", "hosts"})
        self.assertEqual(payload["version"], 1)
        anaplian = next(h for h in payload["hosts"] if h["name"] == "anaplian")
        self.assertEqual(set(anaplian.keys()), {"name", "endpoint", "server_name", "repositories"})
        self.assertEqual(anaplian["endpoint"], "https://anaplian.local:7443")
        self.assertEqual(anaplian["server_name"], "anaplian.local")
        self.assertEqual(anaplian["repositories"], ["spinyfin/mono"])
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            ca = _write(tmp / "ca.pem", b"-----BEGIN CERTIFICATE-----\nCA\n-----END CERTIFICATE-----\n")
            cert = _write(tmp / "engine-client.pem", b"cert\n")
            key = _write(tmp / "engine-client-key.pem", b"key\n", 0o600)
            engine_dir = tmp / "engine"
            controller.write_engine_inventory(
                engine_dir, hosts, _capture_config(), ca, engine_cert=cert, engine_key=key,
            )
            self.assertTrue((engine_dir / "inventory.json").is_file())
            self.assertTrue((engine_dir / "ca.crt").is_file())
            self.assertTrue((engine_dir / "client.crt").is_file())
            self.assertEqual(oct(os.stat(engine_dir / "client.key").st_mode & 0o777), "0o600")
            self.assertFalse((engine_dir / "ca-key.pem").exists())

    def test_transport_uses_pinned_ssh_options(self):
        options = service_install.ssh_options("/tmp/id", "/tmp/known")
        self.assertIn("BatchMode=yes", options)
        self.assertIn("StrictHostKeyChecking=yes", options)
        transport = controller.Transport("/tmp/id", "/tmp/known")
        self.assertEqual(transport.options, options)


def _extract_steps(yaml_path: Path) -> list[list[str]]:
    found: list[list[str]] = []
    current: list[str] | None = None
    for line in yaml_path.read_text(encoding="utf-8").splitlines():
        if line.startswith("  - "):
            current = []
            found.append(current)
        if current is not None and line.strip() and not line.lstrip().startswith("#"):
            current.append(line)
    return found


class PipelineWiringTest(unittest.TestCase):
    def test_fragment_gates_with_block_and_nativelink_concurrency(self):
        frag = _extract_steps(REPO / ".buildkite" / "pipeline-capture-release.yml")
        block_keys = [
            next(line.strip().split('"')[1] for line in lines if line.startswith("    key: "))
            for lines in frag
            if lines[0].startswith("  - block: ")
        ]
        self.assertTrue(block_keys, "expected at least one approval block step")
        deploy_steps = [
            lines for lines in frag
            if any("capture-release.sh deploy" in line for line in lines)
        ]
        self.assertTrue(deploy_steps, "expected at least one deploy step")
        for step in deploy_steps:
            text = "\n".join(step)
            self.assertIn('queue: "nativelink-grafana"', text)
            self.assertIn("concurrency: 1", text)
            self.assertIn('concurrency_group: "mono-nativelink-workers"', text)
            self.assertTrue(
                any(block_key in text for block_key in block_keys),
                f"deploy step must depend on an approval block: {block_keys}",
            )

    def test_step_script_select_enforces_main_and_env_and_uploads_fragment(self):
        script = REPO / ".buildkite" / "steps" / "capture-release.sh"
        self.assertTrue((DEPLOY / "jj-version").is_file())
        script_text = script.read_text(encoding="utf-8")
        self.assertNotIn(":-bundled", script_text)
        self.assertIn("jj-version", script_text)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bins = root / "bin"
            bins.mkdir()
            upload_log = root / "uploaded.txt"
            (bins / "git").write_text('#!/bin/bash\nprintf "%040d\\n" 1\n', encoding="utf-8")
            (bins / "git").chmod(0o755)
            (bins / "buildkite-agent").write_text(
                '#!/bin/bash\nprintf "%s|%s\\n" "$CAPTURE_RELEASE_VERSION" "$*" > "$UPLOAD_LOG"\n',
                encoding="utf-8",
            )
            (bins / "buildkite-agent").chmod(0o755)
            base_env = {
                **os.environ,
                "PATH": f"{bins}:{os.environ.get('PATH', '')}",
                "TMPDIR": str(root),
                "BUILDKITE": "true",
                "BUILDKITE_BRANCH": "main",
                "BUILDKITE_PULL_REQUEST": "false",
                "BUILDKITE_BUILD_NUMBER": "77",
                "BUILDKITE_BUILD_CHECKOUT_PATH": str(REPO),
                "CAPTURE_RELEASE": "1",
                "UPLOAD_LOG": str(upload_log),
            }
            for overrides in (
                {"BUILDKITE_BRANCH": "feature"},
                {"BUILDKITE_PULL_REQUEST": "42"},
                {"CAPTURE_RELEASE": "0"},
            ):
                res = subprocess.run(
                    ["bash", str(script), "select"],
                    env={**base_env, **overrides},
                    capture_output=True, text=True, check=False,
                )
                self.assertNotEqual(res.returncode, 0, overrides)
                self.assertFalse(upload_log.exists(), overrides)
            res = subprocess.run(
                ["bash", str(script), "select"],
                env=base_env, capture_output=True, text=True, check=False,
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            recorded = upload_log.read_text(encoding="utf-8").strip()
            self.assertIn("pipeline-capture-release.yml", recorded)


if __name__ == "__main__":
    unittest.main()
