#!/usr/bin/env python3
"""Compare the metadata and full artifacts naturally produced by pipelining."""
import os
import subprocess
import sys

rustc = sys.argv[1]
artifacts = " ".join(sys.argv[2:]).split()
assert len(artifacts) == 2, artifacts
hashes = []
for artifact in artifacts:
    metadata = subprocess.check_output(
        [rustc, "-Zls=root", artifact],
        env=dict(os.environ, RUSTC_BOOTSTRAP="1"), text=True,
    )
    hashes.append(next(line.split()[1] for line in metadata.splitlines()
                       if line.startswith("hash ")))
assert hashes[0] == hashes[1], f"metadata/full crate hash mismatch: {hashes}"
