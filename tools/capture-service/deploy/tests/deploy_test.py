"""Capture fleet pack, install, rollout and pipeline wiring."""

from __future__ import annotations

import json
import os
from pathlib import Path
import plistlib
import shutil
import subprocess
import sys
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


class PackTests(unittest.TestCase):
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
                prerequisites={"bazel": "9.3.3", "jj": "0.30.0", "cube": "0.1.0"},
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
            self.assertTrue((dest / "runtime/install.py").is_file())
            self.assertTrue((dest / "runtime/service_install.py").is_file())
            runtime_names = {p.name for p in (dest / "runtime").iterdir()}
            self.assertEqual(runtime_names, {"install.py", "service_install.py"})
            self.assertNotIn("nativelink", (dest / "capture-config.json").read_text())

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
            "prerequisites": {"bazel": "9.3.3", "jj": "0.30.0", "helper": "com.brianduff.capture-helper"},
            "files": files,
        }) + "\n")
        self.inst = install.Installation(
            self.release, host, "ABCDEF1234", json.loads((DEPLOY / "config.json").read_text()),
        )

    def test_install_module_does_not_import_nativelink_drain_or_health(self):
        source = (DEPLOY / "install.py").read_text(encoding="utf-8")
        for name in ("from health", "import health", "from config", "import config",
                     "Scheduler", "nativelink"):
            self.assertNotIn(name, source)

    def test_verify_release_rejects_symlink(self):
        target = self.release / "capture-service"
        evil = self.release / "link-out"
        evil.symlink_to(target)
        files = json.loads((self.release / "manifest.json").read_text())
        files["files"]["link-out"] = service_install.digest(target)
        (self.release / "manifest.json").write_text(json.dumps(files) + "\n")
        with self.assertRaisesRegex(ValueError, "Unsafe"):
            install.verify_release(self.release)

    def test_preflight_names_missing_screen_recording(self):
        def fake_run(cmd, **kwargs):
            cmd = [str(c) for c in cmd]
            result = mock.Mock()
            result.returncode = 0
            result.stdout = ""
            result.stderr = ""
            if cmd[:3] == ["stat", "-f", "%Su"]:
                result.stdout = "brianduff\n"
            elif cmd[:2] == ["launchctl", "print"]:
                result.stdout = "session = Aqua\n"
            elif cmd[0].endswith("capture-helper") and cmd[-1] == "preflight":
                result.stdout = json.dumps({
                    "status": "error",
                    "code": "screen_recording_denied",
                    "message": "Screen Recording is not granted",
                })
                result.returncode = 1
            elif cmd[:1] == ["ioreg"]:
                result.stdout = "<key>CGSSessionScreenIsLocked</key><false/>"
            elif "--version" in cmd:
                result.stdout = "bazel 9.3.3\n" if "bazel" in cmd[0] else "jj 0.30.0\n"
            return result

        with mock.patch.object(self.inst, "signature"), \
                mock.patch.object(install.os, "getuid", return_value=501), \
                mock.patch.object(install.pwd, "getpwuid", return_value=mock.Mock(pw_name="brianduff")):
            with self.assertRaises(install.PreflightFailed) as raised:
                self.inst.preflight(run_cmd=fake_run)
        self.assertIn("Screen Recording", str(raised.exception))
        self.assertIn("anaplian", str(raised.exception))

    def test_drain_waits_on_capture_spool_not_nativelink(self):
        busy = self.home / "capture-service" / "spool" / "busy"
        busy.parent.mkdir(parents=True)
        busy.write_text("1\n")
        sleeps = []

        def fake_sleep(_seconds):
            sleeps.append(True)
            busy.unlink()

        with mock.patch.object(self.inst, "_service_active", return_value=True):
            self.inst.drain(timeout_seconds=5, sleep=fake_sleep)
        self.assertTrue(sleeps)
        self.assertFalse((self.home / "nativelink").exists())

    def test_deploy_restores_previous_snapshot_on_failure(self):
        previous = self.home / "capture-service"
        previous.mkdir(parents=True)
        _write(previous / "capture-service", b"old\n", 0o755)
        (self.home / "Library/LaunchAgents").mkdir(parents=True)

        def fail_start():
            raise RuntimeError("bootstrap failed")

        with mock.patch.object(self.inst, "preflight", return_value=(
                json.loads((self.release / "manifest.json").read_text()), {})), \
                mock.patch.object(self.inst, "drain"), \
                mock.patch.object(self.inst, "stop"), \
                mock.patch.object(self.inst, "write_installation"), \
                mock.patch.object(self.inst, "start", side_effect=fail_start), \
                mock.patch.object(self.inst, "restore_snapshot") as restore, \
                mock.patch.object(self.inst, "_service_active", return_value=False):
            with self.assertRaises(install.RestoredAfterFailure):
                self.inst.deploy()
        restore.assert_called()

    def test_tls_keeps_previous_leaf_for_overlap(self):
        tls = self.home / "capture-service" / "tls"
        tls.mkdir(parents=True)
        _write(tls / "server.pem", b"old-cert\n")
        self.inst.install_tls({
            "cert": b"new-cert\n",
            "key": b"new-key\n",
            "ca": b"ca\n",
        })
        self.assertEqual((tls / "previous-server.pem").read_bytes(), b"old-cert\n")
        self.assertEqual((tls / "server.pem").read_bytes(), b"new-cert\n")
        self.assertEqual(oct(os.stat(tls / "server-key.pem").st_mode & 0o777), "0o600")

    def test_render_plist_substitutes_home_port_and_hostname(self):
        rendered = install.render_plist(
            DEPLOY / "com.brianduff.capture-service.plist",
            "/Users/brianduff", 7443, "anaplian.local",
        )
        plist = plistlib.loads(rendered)
        self.assertEqual(plist["Label"], "com.brianduff.capture-service")
        self.assertIn("0.0.0.0:7443", plist["ProgramArguments"])
        self.assertEqual(plist["LimitLoadToSessionType"], "Aqua")
        self.assertEqual(plist["ProcessType"], "Interactive")
        self.assertTrue(plist["KeepAlive"])
        self.assertEqual(plist["EnvironmentVariables"]["CAPTURE_HOSTNAME"], "anaplian.local")
        watchdog = plistlib.loads(install.render_plist(
            DEPLOY / "com.brianduff.capture-watchdog.plist",
            "/Users/brianduff", 7443, "anaplian.local",
        ))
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

    def test_endpoints_come_from_the_same_inventory(self):
        fleet = json.loads((NL_RELEASE / "hosts.json").read_text())
        hosts = controller.darwin_hosts(fleet, _capture_config())
        payload = controller.endpoints_payload(hosts, _capture_config())
        self.assertEqual(payload["port"], 7443)
        self.assertEqual({h["name"] for h in payload["hosts"]}, {h["name"] for h in hosts})
        anaplian = next(h for h in payload["hosts"] if h["name"] == "anaplian")
        self.assertEqual(anaplian["endpoint"], "https://anaplian.local:7443")
        self.assertEqual(anaplian["server_name"], "anaplian.local")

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
        by_key = {
            next(line.strip().split('"')[1] for line in lines if line.startswith("    key: ")): lines
            for lines in frag
        }
        self.assertIn("capture-release-prepare", by_key)
        self.assertIn("capture-release-build-darwin", by_key)
        self.assertIn("capture-release-publish", by_key)
        self.assertIn("capture-release-approve", by_key)
        self.assertIn("capture-release-deploy", by_key)
        approve = "\n".join(by_key["capture-release-approve"])
        deploy = "\n".join(by_key["capture-release-deploy"])
        self.assertTrue(by_key["capture-release-approve"][0].startswith("  - block: "))
        self.assertIn("capture-release-publish", approve)
        self.assertIn('queue: "nativelink-grafana"', deploy)
        self.assertIn("concurrency: 1", deploy)
        self.assertIn('concurrency_group: "mono-nativelink-workers"', deploy)
        self.assertIn("capture-release-approve", deploy)

    def test_step_script_select_enforces_main_and_env_and_uploads_fragment(self):
        script = REPO / ".buildkite" / "steps" / "capture-release.sh"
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
