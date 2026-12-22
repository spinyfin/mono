"""Apply the real hub recipe offline and check the deployed CAS boundary."""

import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest

REPO = Path(os.environ["TEST_SRCDIR"]) / os.environ["TEST_WORKSPACE"]
SOURCE = REPO / "tools/remote-execution/nativelink"
ARCHIVE = Path(sys.argv.pop(1)).resolve()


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
    """Materialize the pinned source and a recipe that prepares it."""
    base = root / "base"
    base.mkdir()
    with tarfile.open(ARCHIVE) as archive:
        for member in archive.getmembers():
            parts = Path(member.name).parts[1:]
            if not parts:
                continue
            test.assertNotIn("..", parts)
            destination = base.joinpath(*parts)
            destination.parent.mkdir(parents=True, exist_ok=True)
            if member.isdir():
                destination.mkdir(exist_ok=True)
            elif member.isfile():
                with archive.extractfile(member) as src, destination.open("wb") as dst:
                    shutil.copyfileobj(src, dst)
                destination.chmod(member.mode & 0o777)
            elif member.issym():
                test.assertTrue(str((destination.parent / member.linkname).resolve()).startswith(str(base) + os.sep))
                destination.symlink_to(member.linkname)
            else:
                test.fail(f"Unexpected archive member: {member.name}")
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
    def test_module_bazel_hub_source_matches_build_worker_pin(self):
        pin = parse_build_worker_pin()
        repo = pin["NATIVELINK_REPOSITORY"]
        version = pin["NATIVELINK_VERSION"]
        commit = pin["NATIVELINK_COMMIT"]
        module_text = (REPO / "MODULE.bazel").read_text()
        match = re.search(
            r'http_file\(\s*name\s*=\s*"nativelink_hub_source"(.*?)\)',
            module_text,
            flags=re.S,
        )
        self.assertIsNotNone(match, "MODULE.bazel is missing http_file(name = 'nativelink_hub_source')")
        block = match.group(1)
        expected_url = f"{repo}/archive/{commit}.tar.gz"
        expected_archive = f"nativelink-{version}-spinyfin-{commit[:12]}.tar.gz"
        self.assertIn(f'urls = ["{expected_url}"]', block)
        self.assertIn(f'downloaded_file_path = "{expected_archive}"', block)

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
            service = (checkout / "nativelink-service/src/bytestream_server.rs").read_text()
            self.assertIn("instance.store.wire_compression_store()", service)
            self.assertIn("let committed_size = if wire_compressor == compressor::Value::Identity", service)
            self.assertTrue((checkout / "nativelink-store/src/zstd_store.rs").is_file())
            tests = (checkout / "nativelink-service/tests/bytestream_server_test.rs").read_text()
            self.assertIn("zstd_store_compressed_read_is_byte_for_byte", tests)
            self.assertIn("zstd_write_query_status_restarts_interrupted_upload_at_zero", tests)
            partition = (checkout / "nativelink-store/src/size_partitioning_store.rs").read_text()
            self.assertIn("impl WireCompressionStore for SizePartitioningStore", partition)
            self.assertIn("digest.size_bytes() < self.partition_size", partition)
            self.assertIn("self.wire_partition(digest)?", partition)
            store_tests = (checkout / "nativelink-store/tests/zstd_store_test.rs").read_text()
            self.assertIn("size_partitioning_preserves_compressed_frames_on_both_routes", store_tests)
            self.assertIn("size_partitioning_requires_wire_capability_on_both_routes", store_tests)
            self.assertIn("//nativelink-store:integration_tests/size_partitioning_store_test_test", text)
            self.assertIn("//:nativelink_signal_test", text)
            unrelated = checkout / "unrelated-file"
            unrelated.write_text("unexpected")
            result = prepare()
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("untracked, staged or deleted files", result.stdout)
            unrelated.unlink()
            with (checkout / "nativelink-store/src/zstd_store.rs").open("a") as stream:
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
            self.assertIn('"//tools:rules_rust-toolchain-rust-objcopy.diff"',
                          (checkout / "MODULE.bazel").read_text())
            objcopy_diff = (checkout / "tools/rules_rust-toolchain-rust-objcopy.diff").read_text()
            self.assertIn("+    rust_objcopy = {rust_objcopy_label},", objcopy_diff)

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
