"""Bazel client attribution preserves flags, cache inputs and explicit ids."""

import importlib.util
import os
from pathlib import Path
import unittest
import uuid

ROOT = Path(os.environ["TEST_SRCDIR"]) / os.environ["TEST_WORKSPACE"]
spec = importlib.util.spec_from_file_location("metadata", ROOT / "tools/remote-execution/client_metadata.py")
metadata = importlib.util.module_from_spec(spec)
spec.loader.exec_module(metadata)


class ClientMetadataTests(unittest.TestCase):
    def test_ci_step_is_stable_across_builds_but_request_ids_are_unique(self):
        env = {"BUILDKITE": "true", "BUILDKITE_PIPELINE_SLUG": "mono",
               "BUILDKITE_STEP_KEY": "bazel-build-test", "BOSS_RUN_ID": "inherited"}
        args = ["--max_idle_secs=300", "test", "//tools/example:test"]
        first = metadata.tagged_arguments(args, env, "Linux")
        second = metadata.tagged_arguments(args, env, "Linux")
        self.assertEqual(first[:2] + first[3:], args)
        self.assertTrue(first[2].startswith("--build_request_id=nl/v1/linux/ci:mono:bazel-build-test/"))
        self.assertNotEqual(first[2], second[2])
        uuid.UUID(first[2].rsplit("/", 1)[1])

    def test_workers_and_developers_are_distinct_and_no_internal_id_is_sent(self):
        worker = metadata.tagged_arguments(["build", "//..."], {"BOSS_RUN_ID": "private-value"}, "Darwin")
        self.assertIn("/macos/worker-pr/", worker[1])
        self.assertNotIn("private-value", str(worker))
        developer = metadata.tagged_arguments(["build", "//..."], {}, "Darwin", "laptop.local")
        self.assertIn("/macos/developer:laptop/", developer[1])

    def test_explicit_ids_and_non_build_commands_are_preserved(self):
        for args in (["info"], ["query", "//..."], ["query", "build"],
                     ["--output_base", "/tmp/build", "info"],
                     ["test", "--build_request_id=chosen", "//..."],
                     ["build", "--build_request_id", "chosen", "//..."]):
            self.assertEqual(metadata.tagged_arguments(args, {}), args)
        args = ["test", "//..."]
        self.assertEqual(metadata.tagged_arguments(args, {"BAZEL_BUILD_REQUEST_ID": "chosen"}), args)

    def test_separate_value_startup_options_do_not_hide_the_command(self):
        for startup in (["--output_base", "/tmp/build"], ["--bazelrc", "/x"],
                        ["--output_base", "build"], ["--max_idle_secs", "300", "--bazelrc", "test"]):
            for command in ("build", "test"):
                args = startup + [command, "//..."]
                tagged = metadata.tagged_arguments(args, {}, "Darwin", "laptop")
                at = len(startup) + 1
                self.assertEqual(tagged[:at], startup + [command])
                self.assertTrue(tagged[at].startswith("--build_request_id=nl/v1/"))
                self.assertEqual(tagged[at + 1:], ["//..."])
        for args in (["--output_base", "build", "info"], ["--output_base", "test", "query", "//..."]):
            self.assertEqual(metadata.tagged_arguments(args, {}), args)

    def test_run_residue_is_not_interpreted_as_bazel_options(self):
        args = ["run", "//app", "--", "--build_request_id=application-argument"]
        tagged = metadata.tagged_arguments(args, {}, "Darwin", "laptop")
        self.assertEqual(tagged[2:], args[1:])
        self.assertIn("/developer:laptop/", tagged[1])

    def test_untrusted_source_components_are_short_and_cannot_add_path_segments(self):
        env = {"BUILDKITE": "true", "BUILDKITE_PIPELINE_SLUG": "a/b\nc",
               "BUILDKITE_STEP_KEY": "step" * 100}
        tagged = metadata.tagged_arguments(["build", "//..."], env, "Linux")[1]
        self.assertIn("/ci:a_b_c:", tagged)
        self.assertLess(len(tagged), 230)


if __name__ == "__main__":
    unittest.main()
