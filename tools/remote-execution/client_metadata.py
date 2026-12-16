"""Tag REAPI correlated_invocations_id without changing action/cache keys.

Bazel's invocation UUID remains untouched. --build_request_id accepts a prefix
followed by a UUID and is sent as RequestMetadata.correlated_invocations_id.
NativeLink admits bounded source groups, never the UUID, job, branch or PR id.
"""

import os
import platform
import re
import socket
import sys
import uuid


def component(value):
    return re.sub(r"[^a-zA-Z0-9_.-]", "_", value)[:64] or "unknown"


# Bazel startup options that take a value. Passed as `--name value` (no `=`),
# the next token belongs to the option and must not be read as the command.
VALUE_STARTUP_OPTIONS = frozenset({
    "--bazelrc", "--connect_timeout_secs", "--digest_function", "--failure_detail_out",
    "--host_jvm_args", "--host_jvm_profile", "--install_base", "--io_nice_level",
    "--local_startup_timeout_secs", "--macos_qos_class", "--max_idle_secs",
    "--output_base", "--output_user_root", "--server_javabase", "--command_port",
    "--unix_digest_hash_attribute_name", "--bazel_cpuprofile",
})


def command_index(args):
    """Index of the Bazel command, skipping startup options and their values."""
    i = 0
    while i < len(args):
        arg = args[i]
        if not arg.startswith("-"):
            return i
        i += 2 if arg in VALUE_STARTUP_OPTIONS else 1
    return None


def tagged_arguments(args, environ, system=None, hostname=None):
    """Keep explicit ids and non-build commands unchanged; no flags after --."""
    before_separator = args[:args.index("--")] if "--" in args else args
    if environ.get("BAZEL_BUILD_REQUEST_ID") or any(
        arg == "--build_request_id" or arg.startswith("--build_request_id=")
        for arg in before_separator
    ):
        return args
    # Bazel startup options precede the command. Recognise only build commands;
    # queries/info/shutdown retain their exact argument vector.
    command = command_index(before_separator)
    if command is None or before_separator[command] not in ("build", "test", "run", "coverage"):
        return args
    os_name = {"Darwin": "macos", "Linux": "linux"}.get(system or platform.system(), "unknown")
    if environ.get("BUILDKITE") == "true":
        source = "ci:{}:{}".format(component(environ.get("BUILDKITE_PIPELINE_SLUG", "")),
                                   component(environ.get("BUILDKITE_STEP_KEY", "")))
    elif environ.get("BOSS_RUN_ID"):
        source = "worker-pr"
    else:
        source = "developer:" + component((hostname or socket.gethostname()).split(".")[0])
    tag = f"--build_request_id=nl/v1/{os_name}/{source}/{uuid.uuid4()}"
    return args[:command + 1] + [tag] + args[command + 1:]


if __name__ == "__main__":
    real = os.environ["BAZEL_REAL"]  # Bazelisk supplies the downloaded binary.
    os.execv(real, [real, *tagged_arguments(sys.argv[1:], os.environ)])
