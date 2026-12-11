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


def hub_config():
    # This template uses comments, bare keys and trailing commas, the JSON5
    # subset converted here. Expand the same host variables NativeLink reads.
    text = (SOURCE / "hub.json5").read_text()
    values = {
        "NL_HUB_DATA": "/fixture/hub",
        "NL_HUB_CAS_MAX_BYTES": "1000000000",
        "NL_HUB_CLIENT_LISTEN": "127.0.0.1:50051",
        "NL_HUB_WORKER_LISTEN": "127.0.0.1:50061",
        "NL_HUB_ADMIN_LISTEN": "127.0.0.1:50071",
    }
    text = re.sub(r"\$\{([A-Z_]+)\}", lambda m: values[m[1]], text)
    text = re.sub(r"//[^\n]*", "", text)
    text = re.sub(r'([\{,]\s*)([a-zA-Z_][a-zA-Z_0-9]*)(\s*:)', r'\1"\2"\3', text)
    return json.loads(re.sub(r",\s*([}\]])", r"\1", text))


class HubCompressionTests(unittest.TestCase):
    def test_rendered_hub_has_direct_zstd_cas_and_fresh_namespace(self):
        config = hub_config()
        stores = {store["name"]: store for store in config["stores"]}
        cas = stores["CAS_MAIN_STORE"]
        self.assertEqual(set(cas), {"name", "compression"})
        compression = cas["compression"]
        zstd = compression["compression_algorithm"]["zstd"]
        self.assertEqual(zstd["max_recompression_size"], 0)
        self.assertEqual(zstd["compression_level"], 3)
        # ZstdStore::new rejects 0 (the serde default), so the hub would not start.
        self.assertEqual(zstd["max_compressed_upload_size"], "512MiB")
        self.assertEqual(zstd["temp_path"], "/fixture/hub/cas-zstd-stage-v1")
        fs = compression["backend"]["filesystem"]
        self.assertEqual(fs["content_path"], "/fixture/hub/cas-zstd-content-v1")
        self.assertEqual(fs["temp_path"], "/fixture/hub/cas-zstd-tmp-v1")
        self.assertEqual(fs["eviction_policy"]["max_bytes"], "1000000000")
        ac = stores["AC_MAIN_STORE"]["completeness_checking"]
        self.assertEqual(ac["backend"]["filesystem"]["content_path"], "/fixture/hub/ac-content")
        self.assertEqual(ac["cas_store"]["ref_store"]["name"], "CAS_MAIN_STORE")
        services = config["servers"][0]["services"]
        for name in ("cas", "bytestream", "execution"):
            self.assertEqual(services[name][0]["cas_store"], "CAS_MAIN_STORE")
        self.assertTrue(services["capabilities"][0]["remote_cache_compression"])

    def test_real_recipe_applies_and_reuses_exact_patch_set(self):
        with tempfile.TemporaryDirectory(dir=os.environ["TEST_TMPDIR"]) as tmp:
            root = Path(tmp)
            base = root / "base"
            base.mkdir()
            with tarfile.open(ARCHIVE) as archive:
                for member in archive.getmembers():
                    parts = Path(member.name).parts[1:]
                    if not parts:
                        continue
                    self.assertNotIn("..", parts)
                    destination = base.joinpath(*parts)
                    destination.parent.mkdir(parents=True, exist_ok=True)
                    if member.isdir():
                        destination.mkdir(exist_ok=True)
                    elif member.isfile():
                        with archive.extractfile(member) as src, destination.open("wb") as dst:
                            shutil.copyfileobj(src, dst)
                        destination.chmod(member.mode & 0o777)
                    elif member.issym():
                        self.assertTrue(str((destination.parent / member.linkname).resolve()).startswith(str(base) + os.sep))
                        destination.symlink_to(member.linkname)
                    else:
                        self.fail(f"Unexpected archive member: {member.name}")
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
            shutil.copytree(SOURCE / "patches", recipe / "patches")
            text = (SOURCE / "build-worker.sh").read_text()
            self.assertIn('NATIVELINK_COMMIT="37f3b206a8e6d55613abae2b18a0665fff24e096"', text)
            text = re.sub(r'^NATIVELINK_REPOSITORY=.*$', f'NATIVELINK_REPOSITORY="{base.as_uri()}"', text, flags=re.M)
            text = re.sub(r'^NATIVELINK_COMMIT=.*$', f'NATIVELINK_COMMIT="{commit}"', text, flags=re.M)
            script = recipe / "build-worker.sh"
            script.write_text(text)
            # The hub is Linux-only; preparation is platform-independent.
            bin_dir = root / "bin"
            bin_dir.mkdir()
            uname = bin_dir / "uname"
            uname.write_text('#!/bin/sh\necho Linux\n')
            uname.chmod(0o755)
            env["PATH"] = str(bin_dir) + os.pathsep + env["PATH"]
            checkout = root / "checkout"
            command = ["bash", str(script), "--role", "hub", "--src", str(checkout), "--prepare-only"]

            def prepare():
                return subprocess.run(command, env=env, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)

            for _ in range(2):
                result = prepare()
                self.assertEqual(result.returncode, 0, result.stdout)
            self.assertIn('version = "1.8.6+compressed-restart.duration-buckets.zstd-at-rest"',
                          (checkout / "BUILD.bazel").read_text())
            service = (checkout / "nativelink-service/src/bytestream_server.rs").read_text()
            self.assertIn("instance.store.wire_compression_store()", service)
            self.assertIn("let committed_size = if wire_compressor == compressor::Value::Identity", service)
            self.assertTrue((checkout / "nativelink-store/src/zstd_store.rs").is_file())
            tests = (checkout / "nativelink-service/tests/bytestream_server_test.rs").read_text()
            self.assertIn("zstd_store_compressed_read_is_byte_for_byte", tests)
            self.assertIn("zstd_write_query_status_restarts_interrupted_upload_at_zero", tests)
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
            self.assertIn("does not differ from the pinned commit by exactly", result.stdout)


if __name__ == "__main__":
    unittest.main()
