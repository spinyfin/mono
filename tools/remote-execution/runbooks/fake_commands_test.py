"""Tests for the fake command-line tools used by the runbook tests."""

from __future__ import annotations

import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

from fake_commands import write_fake_command


class FakeCommandTest(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)

    def _interpreter(self, length: int) -> str:
        """Return a working interpreter whose path is exactly ``length`` characters."""
        # The quote checks shell quoting. A space would end the interpreter name in a "#!" line.
        deep = self.tmp / "it's-deep"
        while (missing := length - len(str(deep / "python3"))) > 0:
            # Each new directory also adds a separator, so never leave one character over.
            deep /= "d" * (missing - 1 if missing <= 100 else 50)
        deep.mkdir(parents=True)
        interpreter = deep / "python3"
        interpreter.symlink_to(sys.executable)
        self.assertEqual(len(str(interpreter)), length)
        return str(interpreter)

    def test_runs_through_an_interpreter_path_too_long_for_a_shebang(self) -> None:
        # Longer than the "#!" line limits of both Linux (255 bytes) and macOS (512 bytes).
        interpreter = self._interpreter(520)
        write_fake_command(
            self.tmp, "az",
            "print(json.dumps([sys.argv[1:], sys.stdin.read()]))\nsys.exit(7)\n",
            interpreter=interpreter,
        )
        args = ["vm", "show", "two words", "", "$HOME", "-o", "tsv"]
        result = subprocess.run([str(self.tmp / "az"), *args], input="from stdin", capture_output=True, text=True, check=False)
        self.assertEqual(result.returncode, 7, result.stderr)
        self.assertEqual(json.loads(result.stdout), [args, "from stdin"])

    @unittest.skipUnless(sys.platform == "linux", "only Linux cuts the #! line short without an error")
    def test_launcher_avoids_the_silent_linux_shebang_truncation(self) -> None:
        # At this length Linux cuts "-IS" to "-", so a direct script succeeds and prints nothing.
        interpreter = self._interpreter(251)
        direct = self.tmp / "direct"
        direct.write_text(f"#!{interpreter} -IS\nprint('real output')\n")
        direct.chmod(0o755)
        write_fake_command(self.tmp, "launched", "print('real output')\n", interpreter=interpreter)
        for name, output in (("direct", ""), ("launched", "real output\n")):
            result = subprocess.run([str(self.tmp / name)], input="", capture_output=True, text=True, check=False)
            self.assertEqual((result.returncode, result.stdout), (0, output), f"{name}: {result.stderr}")


if __name__ == "__main__":
    unittest.main()
