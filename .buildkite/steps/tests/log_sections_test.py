"""Dry-run the real install tail and warm step with external work stubbed."""
import os
from pathlib import Path
import subprocess
import tempfile

root = Path(os.environ["TEST_SRCDIR"]) / os.environ["TEST_WORKSPACE"]
steps = root / ".buildkite/steps"
with tempfile.TemporaryDirectory() as tmp:
    work = Path(tmp)
    # Run the actual shared install block, without CI host setup/network access.
    source = (steps / "ci-env.sh").read_text()
    install = source[source.index('echo "--- :package: installing repobin'):]
    (work / "ci-env.sh").write_text(
        'bazel() { echo "operation: bazel $*"; }\n' + install)
    installer = work / "bazel-bin/tools/repobin/repobin"
    installer.parent.mkdir(parents=True)
    installer.write_text('#!/bin/bash\necho "operation: repobin $*"\n')
    installer.chmod(0o755)
    (work / "boss-release-warm.sh").write_text(
        (steps / "boss-release-warm.sh").read_text())
    (work / "boss-release-build.sh").write_text(
        'ci_boss_release_build_setup() { echo "operation: credentials"; BUILD_FLAGS=(--config=release); }\n')
    stub = work / "tools/boss/app-macos/scripts/stub-ghosttykit-xcframework.sh"
    stub.parent.mkdir(parents=True)
    stub.write_text('#!/bin/bash\necho "operation: packaging prep"\n')
    stub.chmod(0o755)
    result = subprocess.run(["bash", str(work / "boss-release-warm.sh")],
                            cwd=work, text=True, capture_output=True, check=True)
    print(result.stdout)
    section = ""
    for line in result.stdout.splitlines():
        if line.startswith("--- "):
            section = line
        elif line.startswith("operation:"):
            if "//tools/repobin:repobin" in line or "operation: repobin" in line:
                assert "installing repobin" in section, (section, line)
                if "operation: repobin" in line:
                    assert "--no-path-warning" in line, line
            elif "operation: credentials" in line:
                assert "credentials" in section, (section, line)
            elif "operation: packaging prep" in line:
                assert "preparing app packaging" in section, (section, line)
            elif "bazel build" in line:
                assert "warming the opt release build cache" in section, (section, line)
            elif "bazel test" in line:
                assert "testing release packaging" in section, (section, line)
            else:
                raise AssertionError(line)
    # The shared installer must also close its section without a warm caller.
    result = subprocess.run(["bash", str(work / "ci-env.sh")], cwd=work,
                            text=True, capture_output=True, check=True)
    assert result.stdout.splitlines()[-1].startswith("--- :arrow_forward:"), result.stdout
