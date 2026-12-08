"""Inspect linked Mach-O metadata without executing either TCP probe."""

import os
from pathlib import Path
import sys
import unittest

ROOT = Path(os.environ["TEST_SRCDIR"]) / os.environ["TEST_WORKSPACE"] / "tools/remote-execution"
sys.path.insert(0, str(ROOT / "nativelink/release"))
import macos_metadata


class MetadataTests(unittest.TestCase):
    def test_linked_plist_and_uuid_are_present(self):
        macos_metadata.verify(ROOT / "local_network_probe_metadata")

    def test_bare_executable_is_rejected(self):
        with self.assertRaisesRegex(RuntimeError, "no embedded"):
            macos_metadata.verify(ROOT / "local_network_probe_bare")


if __name__ == "__main__":
    unittest.main()
