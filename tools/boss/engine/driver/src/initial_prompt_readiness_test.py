"""Replay Antigravity's idle screens through the production terminal reader."""

import json
import os
import pathlib
import pty
import subprocess
import sys
import tempfile
import time
import unittest
from unittest import mock

import initial_prompt as launcher


MARKERS = [b"? for shortcuts", b"esc to cancel", b"Press up to edit queued messages"]
COMPOSER = "────\n>\n────".encode()
FOOTERS = (
    "? for shortcGemini Helium · medium · AI: 18 (/credits to add more)",
    " Gemini Helium · high · AI: 18 (/credits to add more)",
    "? for shortcuts           Gemini Helium · medium · AI: 18 (/credits to add more)",
)


def screen(footer):
    return ("Antigravity CLI 1.6.4\r\nGemini Helium (Medium)\r\n"
            "/workspace\r\n\r\n────\r\n>\r\n────\r\n" + footer).encode()


class ReadinessReplay(unittest.TestCase):
    def test_runtime_switch_restores_footer_only_readiness(self):
        # The helper is embedded ahead of the launcher in production, sharing
        # its globals. Exercise that same fragment against a real override file.
        namespace = {"os": os}
        exec(pathlib.Path(launcher.__file__).with_name("guard_feature_flags.py").read_text(), namespace)
        config = {"agent_markers": [m.decode() for m in MARKERS],
                  "composer_ready_marker": COMPOSER.decode(), "composer_ready_flag": "composer_frame_readiness"}
        view = launcher.TerminalTail()
        view.feed(screen(FOOTERS[1]))
        with tempfile.TemporaryDirectory() as directory:
            path = pathlib.Path(directory) / "flags.toml"
            with mock.patch.dict(os.environ, {"BOSS_FEATURE_FLAGS_PATH": str(path)}), mock.patch.object(
                    launcher, "feature_flag_disabled", namespace["feature_flag_disabled"], create=True):
                for enabled in (True, False, True):
                    path.write_text(f"composer_frame_readiness = {str(enabled).lower()}\n")
                    self.assertEqual(bool(launcher.ready_for_prompt(
                        view, True, True, launcher.readiness_markers(config), [])), enabled)

    def test_original_markers_miss_truncated_and_missing_hint(self):
        for index, footer in enumerate(FOOTERS):
            for fragment in (1, 7, 65536):
                with self.subTest(case=index, fragment=fragment):
                    view = launcher.TerminalTail()
                    output = screen(footer)
                    for start in range(0, len(output), fragment):
                        view.feed(output[start:start + fragment])
                    # With raw/paste readiness satisfied and no starting marker,
                    # the footer alone explains cases A and B. Case C's final
                    # screen is ready; it cannot prove the state at the deadline.
                    self.assertEqual(
                        bool(launcher.ready_for_prompt(view, True, True, MARKERS, [])),
                        index == 2,
                    )

    def test_composer_frame_accepts_all_three_screens(self):
        for footer in FOOTERS:
            view = launcher.TerminalTail()
            view.feed(screen(footer))
            self.assertTrue(launcher.ready_for_prompt(view, True, True, MARKERS + [COMPOSER], []))

    def test_frame_still_requires_raw_paste_and_no_starting_screen(self):
        for raw, paste, starting in ((False, True, []), (True, False, []),
                                     (True, True, [b"Choose your color scheme"])):
            view = launcher.TerminalTail()
            view.feed(b"Choose your color scheme\r\n" + screen(FOOTERS[1]))
            self.assertFalse(launcher.ready_for_prompt(view, raw, paste, MARKERS + [COMPOSER], starting))

    def test_banner_and_selection_menus_are_not_composers(self):
        for body in ("", "Choose your color scheme\r\n> Dark\r\n Light",
                     "Do you trust the contents of this project?\r\n> Yes, I trust this folder\r\n No, exit",
                     "Select login method:\r\n> 1. Google OAuth\r\n 2. Use a Google Cloud project"):
            view = launcher.TerminalTail()
            view.feed(("Antigravity CLI 1.6.4\r\n" + body).encode())
            self.assertFalse(launcher.ready_for_prompt(view, True, True, MARKERS + [COMPOSER], []))

    def test_real_relay_delivers_each_screen_with_frame_marker(self):
        for footer in FOOTERS:
            with self.subTest(footer=footer):
                result = self.relay(screen(footer), MARKERS + [COMPOSER])
                self.assertEqual(result["exit"], 0, result)
                self.assertEqual(result["received"], "\x1b[200~private brief sentinel\x1b[201~\r")

    def test_real_relay_reproduces_missing_marker_and_reports_it(self):
        for footer in FOOTERS[:2]:
            with self.subTest(footer=footer):
                result = self.relay(screen(footer), MARKERS)
                self.assertIn("ready composer marker", result["error"])
                self.assertIn("readiness stability", result["error"])
                self.assertNotIn("paste mode", result["error"])
                self.assertNotIn("raw mode", result["error"])
                self.assertEqual(result["received"], "")
                self.assertFalse(result["steps"][-1][1]["brief_attempted"])

    def test_timeout_lists_all_unmet_conditions(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            check = root / "check.json"
            check.write_text(json.dumps({"log_path": str(root / "cli.log"), "expected": "unused",
                                         "require": ["hooks loaded", "authenticated"]}))
            watch = launcher.SettingsLogWatcher(check)
            view = launcher.TerminalTail()
            view.feed(b"Signing in...")
            gate = type("Gate", (), {"done": False, "phase": "composer"})()
            reason = launcher.readiness_unmet(view, False, False, MARKERS, [b"Signing in..."],
                                              3, settings_watch=watch, pre_gate=gate)
            for condition in ("terminal raw mode", "bracketed paste mode", "ready composer marker",
                              "Signing in...", "settings log initialization", "hooks loaded", "authenticated",
                              "settings log settle", "pre-brief gate (composer)", "readiness stability"):
                self.assertIn(condition, reason)

    def test_pre_brief_paste_timeouts_name_pending_input_and_composer_conditions(self):
        for phase in ("setup_paste", "handshake_paste"):
            with self.subTest(phase=phase), tempfile.TemporaryDirectory() as directory:
                gate_path = pathlib.Path(directory) / "pre-brief-gate.json"
                gate_path.write_text(json.dumps({
                    "setup_commands": [{"text": "/setup"}],
                    "handshake_prompt": "check line",
                }))
                gate = launcher.PreBriefGateRunner(gate_path, 0, 1)
                gate.phase = phase
                gate.deadline = 0
                view = launcher.TerminalTail()
                view.feed(b"booting")
                with self.assertRaises(TimeoutError) as caught:
                    gate.step(1, view, True, True, MARKERS, [], False,
                             lambda *args, **fields: None)
                message = str(caught.exception)
                self.assertIn("unsent pending input", message)
                self.assertIn("ready composer marker", message)
                self.assertIn(f"pre-brief gate ({phase})", message)

    def test_full_footer_still_times_out_without_paste_mode(self):
        result = self.relay(screen(FOOTERS[2]), MARKERS, paste=False)
        self.assertIn("bracketed paste mode", result["error"])
        self.assertNotIn("ready composer marker", result["error"])
        self.assertFalse(result["steps"][-1][1]["brief_attempted"])

    def test_manual_input_before_readiness_prevents_safe_retry_evidence(self):
        result = self.relay(screen(FOOTERS[1]), MARKERS, manual_input=b"manual instructions\r")
        self.assertEqual(result["received"], "manual instructions\r")
        self.assertTrue(result["steps"][-1][1]["brief_attempted"])
        self.assertNotIn("ready", [step for step, _ in result["steps"]])

    @staticmethod
    def relay(output, markers, paste=True, manual_input=None):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            (root / "screen").write_bytes((b"\x1b[?2004h" if paste else b"") + output)
            (root / "markers.json").write_text(json.dumps([m.decode() for m in markers]))
            (root / "stub.py").write_text('''
import os, pathlib, sys, tty
root = pathlib.Path(sys.argv[1])
tty.setraw(0)
os.write(1, (root / 'screen').read_bytes())
(root / 'started').touch()
data = b''
while not data.endswith(b'\\x1b[201~'):
    data += os.read(0, 4096)
    (root / 'received').write_bytes(data)
os.write(1, b'\\r\\nprivate brief sentinel')
while not data.endswith(b'\\r'):
    data += os.read(0, 4096)
(root / 'received').write_bytes(data)
''')
            code = '''
import importlib.util, json, pathlib, sys
root = pathlib.Path(sys.argv[1])
spec = importlib.util.spec_from_file_location('relay', sys.argv[2])
relay = importlib.util.module_from_spec(spec)
spec.loader.exec_module(relay)
relay.prompt_home = lambda: root
steps = []
result = {'steps': steps}
try:
    result['exit'] = relay.run([sys.executable, str(root / 'stub.py'), str(root)],
        b'private brief sentinel', [m.encode() for m in json.loads((root / 'markers.json').read_text())], [],
        readiness_timeout=3, log=lambda step, **fields: steps.append((step, fields)))
except Exception as error:
    result['error'] = str(error)
result['received'] = (root / 'received').read_bytes().decode() if (root / 'received').exists() else ''
(root / 'result.json').write_text(json.dumps(result))
'''
            argv = [sys.executable, "-I", "-c", code, str(root), launcher.__file__]
            if manual_input is None:
                result = subprocess.run(argv, stdin=subprocess.DEVNULL, capture_output=True, timeout=20)
                if result.returncode:
                    raise AssertionError(result.stderr.decode())
            else:
                master, slave = pty.openpty()
                proc = subprocess.Popen(argv, stdin=slave, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
                os.close(slave)
                try:
                    deadline = time.monotonic() + 2
                    while not (root / "started").exists():
                        if proc.poll() is not None or time.monotonic() >= deadline:
                            raise AssertionError("stub never started")
                        time.sleep(0.01)
                    os.write(master, manual_input)
                    _, stderr = proc.communicate(timeout=20)
                    if proc.returncode:
                        raise AssertionError(stderr.decode())
                finally:
                    if proc.poll() is None:
                        proc.kill()
                        proc.wait(timeout=5)
                    os.close(master)
            return json.loads((root / "result.json").read_text())


if __name__ == "__main__":
    unittest.main()
