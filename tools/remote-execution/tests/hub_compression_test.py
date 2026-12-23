"""Exercise the real recipe against a local Git fixture and check the CAS config.

Fork implementation regressions run in fork CI and the release role tests.
This fixture covers mono-owned checkout, stamping, reuse and dirty-tree refusal.
"""

import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import unittest

REPO = Path(os.environ["TEST_SRCDIR"]) / os.environ["TEST_WORKSPACE"]
SOURCE = REPO / "tools/remote-execution/nativelink"


def parse_build_worker_pin():
    """Read NATIVELINK_REPOSITORY, NATIVELINK_VERSION, and NATIVELINK_COMMIT from build-worker.sh."""
    text = (SOURCE / "build-worker.sh").read_text()
    values = {}
    for key in ("NATIVELINK_REPOSITORY", "NATIVELINK_VERSION", "NATIVELINK_COMMIT"):
        match = re.search(rf'^{key}="([^"]+)"$', text, flags=re.M)
        if not match:
            raise AssertionError(f"build-worker.sh is missing {key}")
        values[key] = match.group(1)
    return values


def hub_config(policy):
    # This template uses comments, bare keys and trailing commas, the JSON5
    # subset converted here. Expand the same host variables NativeLink reads.
    text = (SOURCE / "hub.json5").read_text()
    values = {
        "NL_HUB_DATA": "/fixture/hub",
        "NL_HUB_CAS_LARGE_MAX_BYTES": str(policy["cas_large_max_bytes"]),
        "NL_HUB_CLIENT_LISTEN": "127.0.0.1:50051",
        "NL_HUB_WORKER_LISTEN": "127.0.0.1:50061",
        "NL_HUB_ADMIN_LISTEN": "127.0.0.1:50071",
    }
    text = re.sub(r"\$\{([A-Z_]+)\}", lambda m: values[m[1]], text)
    text = re.sub(r"//[^\n]*", "", text)
    text = re.sub(r'([\{,]\s*)([a-zA-Z_][a-zA-Z_0-9]*)(\s*:)', r'\1"\2"\3', text)
    return json.loads(re.sub(r",\s*([}\]])", r"\1", text))


def recipe_fixture(test, root, role="hub", platform="Linux"):
    """Create a minimal Git source tree for the production preparation recipe."""
    base = root / "base"
    base.mkdir()
    (base / "BUILD.bazel").write_text(
        'rust_binary(\n'
        '    name = "nativelink",\n'
        '    srcs = [\n'
        '        "src/bin/nativelink.rs",\n'
        '    ],\n'
        '    deps = [\n'
        '        ":nativelink_lib",\n'
        '        "//nativelink-config",\n'
        '    ],\n'
        ')\n'
    )
    (base / "src/bin").mkdir(parents=True)
    (base / "src/bin/nativelink.rs").write_text("fn main() {}\n")
    (base / "nativelink-service/tests/data").mkdir(parents=True)
    (base / "nativelink-service/tests/data/mono-hub.json5").write_text("{}\n")
    env = dict(os.environ, TMPDIR=str(root), GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull,
               GIT_AUTHOR_NAME="Fixture", GIT_AUTHOR_EMAIL="fixture@example.invalid",
               GIT_COMMITTER_NAME="Fixture", GIT_COMMITTER_EMAIL="fixture@example.invalid")

    def git(*args):
        return subprocess.check_output(["git", "-C", str(base), *args], env=env, text=True).strip()

    git("init", "--quiet")
    git("add", ".")
    git("commit", "--quiet", "-m", "NativeLink source fixture")
    commit = git("rev-parse", "HEAD")
    recipe = root / "recipe"
    recipe.mkdir()
    shutil.copyfile(SOURCE / "hub.json5", recipe / "hub.json5")
    shutil.copyfile(SOURCE / "macos-worker-info.plist", recipe / "macos-worker-info.plist")
    (recipe / "release").mkdir()
    shutil.copyfile(SOURCE / "release/macho_uuid.py", recipe / "release/macho_uuid.py")
    shutil.copyfile(SOURCE / "release/macos_metadata.py", recipe / "release/macos_metadata.py")
    text = (SOURCE / "build-worker.sh").read_text()
    pin = parse_build_worker_pin()
    test.assertEqual(pin["NATIVELINK_REPOSITORY"], "https://github.com/spinyfin/nativelink")
    test.assertRegex(pin["NATIVELINK_COMMIT"], r"^[0-9a-f]{40}$")
    test.assertNotIn("PATCHES=(", text)
    text = re.sub(r'^NATIVELINK_REPOSITORY=.*$', f'NATIVELINK_REPOSITORY="{base.as_uri()}"', text, flags=re.M)
    text = re.sub(r'^NATIVELINK_COMMIT=.*$', f'NATIVELINK_COMMIT="{commit}"', text, flags=re.M)
    expected_version = f'{pin["NATIVELINK_VERSION"]}+spinyfin.{commit[:12]}'
    script = recipe / "build-worker.sh"
    script.write_text(text)
    bin_dir = root / "bin"
    bin_dir.mkdir()
    uname = bin_dir / "uname"
    uname.write_text(f'#!/bin/sh\necho {platform}\n')
    uname.chmod(0o755)
    env["PATH"] = str(bin_dir) + os.pathsep + env["PATH"]
    checkout = root / "checkout"
    command = ["bash", str(script), "--role", role, "--src", str(checkout), "--prepare-only"]

    def prepare():
        return subprocess.run(command, env=env, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)

    return checkout, text, expected_version, prepare


def hub_fixture(test, root):
    return recipe_fixture(test, root, role="hub", platform="Linux")


class HubCompressionTests(unittest.TestCase):
    def test_rendered_hub_partitions_compressed_cas_with_bounded_budget(self):
        policy = json.loads((SOURCE / "release/hub.json").read_text())
        config = hub_config(policy)
        stores = {store["name"]: store for store in config["stores"]}
        cas = stores["CAS_MAIN_STORE"]
        self.assertEqual(set(cas), {"name", "size_partitioning"})
        partitions = cas["size_partitioning"]
        self.assertEqual(partitions["size"], 1048576)
        total = 0
        for route, name, cap in (("lower_store", "small", 300000000000),
                                 ("upper_store", "large", policy["cas_large_max_bytes"])):
            compression = partitions[route]["compression"]
            zstd = compression["compression_algorithm"]["zstd"]
            self.assertEqual(zstd["max_recompression_size"], 0)
            self.assertEqual(zstd["compression_level"], 3)
            self.assertEqual(zstd["max_compressed_upload_size"], "512MiB")
            self.assertEqual(zstd["temp_path"], f"/fixture/hub/cas-zstd-{name}-stage-v1")
            fs = compression["backend"]["cache_metrics"]["backend"]["filesystem"]
            self.assertEqual(fs["content_path"], f"/fixture/hub/cas-zstd-{name}-content-v1")
            self.assertEqual(fs["temp_path"], f"/fixture/hub/cas-zstd-{name}-tmp-v1")
            self.assertEqual(int(fs["eviction_policy"]["max_bytes"]), cap)
            total += cap
        ac = stores["AC_MAIN_STORE"]["completeness_checking"]
        self.assertEqual(ac["backend"]["cache_metrics"]["backend"]["filesystem"]["content_path"], "/fixture/hub/ac-content")
        self.assertEqual(ac["cas_store"]["ref_store"]["name"], "CAS_MAIN_STORE")
        ac_cap = ac["backend"]["cache_metrics"]["backend"]["filesystem"]["eviction_policy"]["max_bytes"]
        self.assertEqual(ac_cap, 20000000000)
        # Caps already count block rounding; leave the release's staging and free-space reserve.
        self.assertLess(total + ac_cap + policy["staging_reserve_bytes"],
                        3936818806784 * policy["disk_max_percent"] / 100)
        fleet = json.loads((SOURCE / "release/hosts.json").read_text())
        headcrash = next(host for host in fleet["hosts"] if host["name"] == "headcrash")
        self.assertEqual(headcrash["store_cap"], 150000000000)
        self.assertEqual(headcrash["data"], "/mnt/ssd/nativelink-linux-worker/v1.8")
        services = config["servers"][0]["services"]
        for name in ("cas", "bytestream", "execution"):
            self.assertEqual(services[name][0]["cas_store"], "CAS_MAIN_STORE")
        self.assertTrue(services["capabilities"][0]["remote_cache_compression"])

    def test_real_recipe_stamps_and_reuses_pinned_fork_commit(self):
        with tempfile.TemporaryDirectory(dir=os.environ["TEST_TMPDIR"]) as tmp:
            root = Path(tmp)
            checkout, text, expected_version, prepare = hub_fixture(self, root)
            for _ in range(2):
                result = prepare()
                self.assertEqual(result.returncode, 0, result.stdout)
            build_bazel = (checkout / "BUILD.bazel").read_text()
            self.assertIn(f'version = "{expected_version}"', build_bazel)
            self.assertNotIn('version = "0.0.0"', build_bazel)
            self.assertEqual((checkout / "nativelink-service/tests/data/mono-hub.json5").read_bytes(),
                             (SOURCE / "hub.json5").read_bytes())
            self.assertIn("//nativelink-store:integration_tests/size_partitioning_store_test_test", text)
            self.assertIn("//:nativelink_signal_test", text)
            unrelated = checkout / "unrelated-file"
            unrelated.write_text("unexpected")
            result = prepare()
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("untracked, staged or deleted files", result.stdout)
            unrelated.unlink()
            with (checkout / "src/bin/nativelink.rs").open("a") as stream:
                stream.write("\n// Unexpected edit\n")
            result = prepare()
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("does not differ from the pinned commit", result.stdout)

    def test_darwin_worker_recipe_embeds_plist_and_version_stamp(self):
        with tempfile.TemporaryDirectory(dir=os.environ["TEST_TMPDIR"]) as tmp:
            root = Path(tmp)
            checkout, _, expected_version, prepare = recipe_fixture(self, root, role="worker", platform="Darwin")
            for _ in range(2):
                result = prepare()
                self.assertEqual(result.returncode, 0, result.stdout)
            build_bazel = (checkout / "BUILD.bazel").read_text()
            self.assertIn(f'version = "{expected_version}"', build_bazel)
            self.assertIn('name = "nativelink_info_plist"', build_bazel)
            self.assertIn("-sectcreate,__TEXT,__info_plist", build_bazel)

    def test_both_recipe_tests_each_gate_and_stages_one_binary_for_worker_and_hub(self):
        def build(role):
            with tempfile.TemporaryDirectory(dir=os.environ["TEST_TMPDIR"]) as tmp:
                root = Path(tmp)
                checkout, _, version, _ = recipe_fixture(self, root, role=role)
                calls = root / "calls"
                bazel = root / "bin/bazel"
                # Records each invocation; only the first one in a run writes the
                # stand-in binary. The assertions pin the invocation sequence and
                # that the staged copies match, not the number of compiles.
                bazel.write_text(
                    '#!/bin/bash\n'
                    'printf "%s " "$@" >> "$CALLS"; echo >> "$CALLS"\n'
                    '[[ -e bazel-bin/nativelink ]] && exit 0\n'
                    'mkdir -p bazel-bin\n'
                    f'printf "#!/bin/sh\\necho nativelink {version}\\n# %s\\n" "$RANDOM$RANDOM" '
                    '> bazel-bin/nativelink\n'
                    'chmod 755 bazel-bin/nativelink\n')
                bazel.chmod(0o755)
                sha256sum = root / "bin/sha256sum"
                sha256sum.write_text(
                    '#!/usr/bin/env python3\nimport hashlib, sys\n'
                    'print(hashlib.sha256(open(sys.argv[1], "rb").read()).hexdigest() + "  " + sys.argv[1])\n')
                sha256sum.chmod(0o755)
                # The hermetic test PATH has no `install`, which staging uses.
                install = root / "bin/install"
                install.write_text('#!/bin/bash\nset -e\n[[ "$1" == -m ]]\ncp "$3" "$4"\nchmod "$2" "$4"\n')
                install.chmod(0o755)
                out = root / "out"
                env = dict(os.environ, TMPDIR=str(root), CALLS=str(calls), CI_REAL_BAZEL=str(bazel),
                           CI_BAZEL_STARTUP_FLAGS="", GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull,
                           PATH=str(root / "bin") + os.pathsep + os.environ["PATH"])
                result = subprocess.run(
                    ["bash", str(root / "recipe/build-worker.sh"), "--role", role,
                     "--src", str(checkout), "--out", str(out)],
                    env=env, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
                self.assertEqual(result.returncode, 0, result.stdout)
                staged = {str(p.relative_to(out)): p.read_bytes() for p in out.rglob("*") if p.is_file()}
                return [tuple(line.split()) for line in calls.read_text().splitlines()], staged

        worker_calls, _ = build("worker")
        hub_calls, _ = build("hub")
        calls, staged = build("both")
        # Same invocations as the separate roles: every target is kept, and the
        # worker's test filters never reach the hub's tests.
        self.assertEqual(calls, worker_calls + hub_calls)
        self.assertEqual(set(staged), {"nativelink", "nativelink.sha256",
                                       "hub/nativelink", "hub/nativelink.sha256"})
        self.assertEqual(staged["nativelink"], staged["hub/nativelink"])
        self.assertEqual(staged["nativelink.sha256"], staged["hub/nativelink.sha256"])

    def test_linux_worker_recipe_stamps_fork_version_and_refuses_darwin_hub(self):
        with tempfile.TemporaryDirectory(dir=os.environ["TEST_TMPDIR"]) as tmp:
            root = Path(tmp)
            checkout, _, expected_version, prepare = recipe_fixture(self, root, role="worker", platform="Linux")
            result = prepare()
            self.assertEqual(result.returncode, 0, result.stdout)
            build_bazel = (checkout / "BUILD.bazel").read_text()
            self.assertIn(f'version = "{expected_version}"', build_bazel)
            self.assertNotIn('name = "nativelink_info_plist"', build_bazel)
        with tempfile.TemporaryDirectory(dir=os.environ["TEST_TMPDIR"]) as tmp:
            root = Path(tmp)
            _, _, _, prepare = recipe_fixture(self, root, role="hub", platform="Darwin")
            result = prepare()
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("unsupported role/platform combination", result.stdout)


if __name__ == "__main__":
    unittest.main()
