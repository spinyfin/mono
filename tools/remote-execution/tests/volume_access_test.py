"""Unit tests for macOS worker disk/removable-volume TCC verification and grant flow."""

import contextlib
import io
import json
import os
from pathlib import Path
import plistlib
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import MagicMock, patch

import volume_access


class VolumeAccessTests(unittest.TestCase):
    def setUp(self):
        stack = contextlib.ExitStack()
        self.addCleanup(stack.close)
        self.temp = tempfile.TemporaryDirectory(dir=os.environ["TEST_TMPDIR"])
        self.addCleanup(self.temp.cleanup)
        self.home = Path(self.temp.name).resolve()
        (self.home / "nativelink").mkdir()
        self.installed = self.home / "nativelink/nativelink"
        self.installed.write_text("signed-installed")
        release_dir = self.home / ("nativelink/releases/123-" + "a" * 40)
        release_dir.mkdir(parents=True)
        self.candidate = release_dir / "nativelink"
        self.candidate.write_text("signed-candidate")
        self.release_probe = release_dir / "release-probe"
        self.release_probe.write_text("probe-binary")
        self.signer = release_dir / "signer/sign-boss-app.sh"
        self.signer.parent.mkdir()
        self.signer.write_text("#!/bin/sh\nexit 0\n")
        self.host = {"name": "determinist", "home": str(self.home), "hub_host": "rbe.local"}
        self.calls = []
        self.job = None
        self.loaded = False
        self.launchd_exit_code = None
        self.probe_outcome = {"ok": True, "all_files": 1, "removable_volumes": 0,
                              "volumes": ["/Volumes/build-storage"],
                              "checked_volumes": ["/Volumes/build-storage"]}
        self.probe_returncode = 0
        stack.enter_context(patch.object(volume_access.os, "getuid", return_value=501))
        stack.enter_context(patch.object(volume_access.os, "geteuid", return_value=501))
        stack.enter_context(patch.object(volume_access.time, "sleep"))
        stack.enter_context(patch.object(volume_access, "launchctl", side_effect=self.fake_launchctl))

    def fake_launchctl(self, *args):
        self.calls.append(args)
        result = subprocess.CompletedProcess(["launchctl", *args], 0, stdout="", stderr="")
        if args[0] == "bootstrap":
            self.job = plistlib.loads(Path(args[2]).read_bytes())
            self.loaded = True
        elif args[0] == "bootout":
            self.loaded = False
        elif args[0] == "print" and args[1] != "gui/501":
            if not self.loaded:
                result.returncode = 113
            elif self.launchd_exit_code is not None:
                result.stdout = f"last exit code = {self.launchd_exit_code}\n"
        return result

    def assert_cleaned(self):
        self.assertFalse(self.loaded)
        remaining = [p.name for p in (self.home / "nativelink").iterdir()]
        self.assertEqual(sorted(remaining), ["nativelink", "releases"])
        if self.job is not None:
            self.assertIn(("bootout", "gui/501/" + self.job["Label"]), self.calls)
            self.assertNotEqual(self.job["Label"], "com.brianduff.nativelink")

    def test_external_volumes_filters_only_top_level_external_mounts(self):
        plist_bytes = plistlib.dumps({
            "AllDisksAndPartitions": [
                {
                    "DeviceIdentifier": "disk5",
                    "APFSVolumes": [
                        {"DeviceIdentifier": "disk5s1", "MountPoint": "/Volumes/build-storage"},
                        {"DeviceIdentifier": "disk5s2", "MountPoint": "/Volumes/ssd/nested"},
                    ],
                },
                {
                    "DeviceIdentifier": "disk7",
                    "Partitions": [
                        {"DeviceIdentifier": "disk7s1", "MountPoint": "/Volumes/ssd"},
                        {
                            "DeviceIdentifier": "disk7s2",
                            "MountPoint": "/Library/Developer/CoreSimulator/Volumes/iOS_23F77",
                        },
                    ],
                },
            ],
        })
        completed = subprocess.CompletedProcess([], 0, stdout=plist_bytes, stderr=b"")
        with patch.object(volume_access.subprocess, "run", return_value=completed):
            self.assertEqual(volume_access.external_volumes(), ["/Volumes/build-storage", "/Volumes/ssd"])

        empty = subprocess.CompletedProcess([], 0, stdout=plistlib.dumps({"AllDisksAndPartitions": []}), stderr=b"")
        with patch.object(volume_access.subprocess, "run", return_value=empty):
            self.assertEqual(volume_access.external_volumes(), [])

        failed = subprocess.CompletedProcess([], 1, stdout=b"", stderr=b"diskmanagementd unavailable")
        with patch.object(volume_access.subprocess, "run", return_value=failed):
            with self.assertRaisesRegex(RuntimeError, "diskutil list -plist external failed"):
                volume_access.external_volumes()

    def test_verify_designated_requirements_rejects_unsigned_or_mismatched_binaries(self):
        req_a = 'designated => identifier "com.brianduff.nativelink" and certificate leaf[subject.OU] = "6ZYE3S7J62"\n'
        req_b = 'designated => identifier "com.brianduff.nativelink" and certificate leaf[subject.OU] = "OTHERTEAM1"\n'

        def unsigned_installed(cmd, **_kwargs):
            if cmd[0] == "bash" and cmd[3] == str(self.installed):
                return subprocess.CompletedProcess(cmd, 1, "", "adhoc signature")
            return subprocess.CompletedProcess(cmd, 0, "", req_a)

        with patch.object(volume_access.subprocess, "run", side_effect=unsigned_installed):
            with self.assertRaisesRegex(volume_access.VolumeAccessDenied, "ad-hoc/unsigned baseline"):
                volume_access.verify_designated_requirements(
                    self.installed, self.candidate, "6ZYE3S7J62", self.signer
                )

        def mismatched_requirements(cmd, **_kwargs):
            if cmd[0] == "bash":
                return subprocess.CompletedProcess(cmd, 0, "", "")
            out = req_a if cmd[-1] == str(self.installed) else req_b
            return subprocess.CompletedProcess(cmd, 0, "", out)

        with patch.object(volume_access.subprocess, "run", side_effect=mismatched_requirements):
            with self.assertRaisesRegex(volume_access.VolumeAccessDenied, "Designated requirement mismatch"):
                volume_access.verify_designated_requirements(
                    self.installed, self.candidate, "6ZYE3S7J62", self.signer
                )

        def matching(cmd, **_kwargs):
            return subprocess.CompletedProcess(cmd, 0, "", req_a if cmd[0] != "bash" else "")

        with patch.object(volume_access.subprocess, "run", side_effect=matching):
            req = volume_access.verify_designated_requirements(
                self.installed, self.candidate, "6ZYE3S7J62", self.signer
            )
        self.assertIn('identifier "com.brianduff.nativelink"', req)

    def test_child_script_never_touches_volumes_when_ungranted_and_non_interactive(self):
        volume_dir = self.home / "fake-volume"
        volume_dir.mkdir()
        (volume_dir / "marker").write_text("ok")
        config_file = self.home / "cfg.json"
        result_file = self.home / "res.json"

        def run_child(codes_sequence, *, volumes, prompt_external):
            config_file.write_text(json.dumps({"volumes": volumes, "prompt_external": prompt_external}))
            if result_file.exists():
                result_file.unlink()
            codes = iter(codes_sequence)
            fake_tcc = MagicMock()
            fake_tcc.TCCAccessPreflight.side_effect = lambda _ref, _opts: next(codes)
            fake_cf = MagicMock()
            fake_cf.CFStringCreateWithCString.return_value = 1234

            def fake_cdll(path):
                return fake_tcc if "TCC.framework" in path else fake_cf

            listdir_calls = []
            real_listdir = os.listdir

            def tracked_listdir(path):
                listdir_calls.append(str(path))
                return real_listdir(path)

            exit_code = 0
            with patch("ctypes.CDLL", side_effect=fake_cdll), \
                    patch("os.listdir", side_effect=tracked_listdir), \
                    patch.object(sys, "argv", ["check_tcc.py", str(config_file), str(result_file)]):
                try:
                    exec(compile(volume_access._CHILD_CHECK_SCRIPT, "check_tcc.py", "exec"), {"__name__": "__main__"})
                except SystemExit as exc:
                    exit_code = exc.code
            return exit_code, json.loads(result_file.read_text()), listdir_calls

        # Unattended check without TCC grant: must exit 1 WITHOUT touching the volume.
        code, payload, touches = run_child([1, 2], volumes=[str(volume_dir)], prompt_external=False)
        self.assertEqual(code, 1)
        self.assertFalse(payload["ok"])
        self.assertEqual(payload["stage"], "tcc_preflight")
        self.assertEqual(touches, [])

        # Unattended check with RemovableVolumes=0: reads and verifies external volume.
        code, payload, touches = run_child([1, 0], volumes=[str(volume_dir)], prompt_external=False)
        self.assertEqual(code, 0)
        self.assertTrue(payload["ok"])
        self.assertEqual(touches, [str(volume_dir)])

        # Interactive grant prompt: triggers volume read once, sees updated grant, succeeds.
        code, payload, touches = run_child([1, 2, 1, 0], volumes=[str(volume_dir)], prompt_external=True)
        self.assertEqual(code, 0)
        self.assertTrue(payload["ok"])
        self.assertEqual(touches, [str(volume_dir), str(volume_dir)])

    def test_probe_runs_installed_worker_path_in_gui_domain_and_cleans_up(self):
        def fake_probe_run(cmd, **_kwargs):
            probe_dir = Path(self.job["ProgramArguments"][1]).parent
            if self.probe_outcome is not None:
                (probe_dir / "result.json").write_text(json.dumps(self.probe_outcome))
            return subprocess.CompletedProcess(cmd, self.probe_returncode, stdout="ok\n", stderr="")

        scheduler = MagicMock()
        scheduler.worker.return_value = {"id": "determinist-tcc-1", "is_paused": False, "is_draining": False}
        with patch.object(volume_access, "Scheduler", return_value=scheduler), \
                patch.object(volume_access.subprocess, "run", side_effect=fake_probe_run):
            result = volume_access.probe(
                self.installed, self.release_probe, self.host, ["/Volumes/build-storage"]
            )
        self.assertTrue(result["ok"])
        self.assertEqual(self.job["ProgramArguments"][0], str(self.installed.resolve()))
        self.assertNotIn("KeepAlive", self.job)
        self.assert_cleaned()

        # Denied TCC result raises VolumeAccessDenied and still cleans up.
        self.probe_outcome = {
            "ok": False,
            "stage": "tcc_preflight",
            "all_files": 1,
            "removable_volumes": 2,
            "volumes": ["/Volumes/build-storage"],
        }
        self.probe_returncode = 1
        with patch.object(volume_access, "Scheduler", return_value=scheduler), \
                patch.object(volume_access.subprocess, "run", side_effect=fake_probe_run):
            with self.assertRaisesRegex(
                volume_access.VolumeAccessDenied,
                r"FullDiskAccess=denied, RemovableVolumes=not_determined",
            ):
                volume_access.probe(
                    self.installed, self.release_probe, self.host, ["/Volumes/build-storage"]
                )
        self.assert_cleaned()

    def test_check_and_grant_flows_cover_mounted_and_unmounted_external_storage(self):
        ok_fda = {"ok": True, "all_files": 0, "removable_volumes": 2}
        ok_rem = {"ok": True, "all_files": 1, "removable_volumes": 0}
        with patch.object(volume_access, "verify_designated_requirements"), \
                patch.object(volume_access, "external_volumes", return_value=["/Volumes/ssd"]), \
                patch.object(volume_access, "probe") as probe_mock, \
                patch("builtins.input") as prompt_input, \
                contextlib.redirect_stdout(io.StringIO()):
            # Non-interactive preflight failure never prompts on stdin.
            probe_mock.side_effect = volume_access.VolumeAccessDenied("missing grant")
            with self.assertRaisesRegex(volume_access.VolumeAccessDenied, "missing grant"):
                volume_access.check(
                    self.installed, self.candidate, self.release_probe, self.host, "6ZYE3S7J62", self.signer
                )
            probe_mock.assert_called_once()
            prompt_input.assert_not_called()

            # Interactive grant on host with external volume: initial preflight denied,
            # prompt read denied/timed out -> waits for Enter -> fresh verification passes.
            probe_mock.reset_mock()
            probe_mock.side_effect = [
                volume_access.VolumeAccessDenied("missing"),
                volume_access.VolumeAccessDenied("timed out waiting for Allow"),
                ok_rem,
            ]
            volume_access.check(
                self.installed, self.candidate, self.release_probe, self.host, "6ZYE3S7J62", self.signer,
                grant=True,
            )
            self.assertEqual(probe_mock.call_count, 3)
            self.assertFalse(probe_mock.call_args_list[0].kwargs["prompt_external"])
            self.assertTrue(probe_mock.call_args_list[1].kwargs["prompt_external"])
            self.assertFalse(probe_mock.call_args_list[2].kwargs["prompt_external"])
            prompt_input.assert_called_once()

            # Interactive grant when Allow is clicked within the first prompt window.
            probe_mock.reset_mock()
            prompt_input.reset_mock()
            probe_mock.side_effect = [
                volume_access.VolumeAccessDenied("missing"),
                ok_rem,
                ok_rem,
            ]
            volume_access.check(
                self.installed, self.candidate, self.release_probe, self.host, "6ZYE3S7J62", self.signer,
                grant=True,
            )
            self.assertEqual(probe_mock.call_count, 3)
            prompt_input.assert_not_called()

        # Interactive grant on host with NO external volume attached (e.g. gravitas/killingtime):
        # guides owner to Full Disk Access without attempting an external-volume prompt.
        with patch.object(volume_access, "verify_designated_requirements"), \
                patch.object(volume_access, "external_volumes", return_value=[]), \
                patch.object(volume_access, "probe") as probe_mock, \
                patch("builtins.input") as prompt_input, \
                contextlib.redirect_stdout(io.StringIO()) as stdout:
            probe_mock.side_effect = [volume_access.VolumeAccessDenied("no fda"), ok_fda]
            volume_access.check(
                self.installed, self.candidate, self.release_probe, self.host, "6ZYE3S7J62", self.signer,
                grant=True,
            )
            self.assertEqual(probe_mock.call_count, 2)
            self.assertFalse(probe_mock.call_args_list[0].kwargs["prompt_external"])
            self.assertFalse(probe_mock.call_args_list[1].kwargs["prompt_external"])
            prompt_input.assert_called_once()
            self.assertIn("Full Disk Access", stdout.getvalue())
