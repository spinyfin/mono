"""Tests repository generation against a simulated alternatives-style chain."""

load("@bazel_skylib//lib:unittest.bzl", "asserts", "unittest")
load(":repositories.bzl", "test_runtime_repository_impl_for_testing")

def _generate(os_name, entry, implementation, kernel_release = "6.8.0-test", tool_digest = "a"):
    files = {}
    watched = []
    commands = []
    links = {entry: "/etc/alternatives/awk", "/etc/alternatives/awk": implementation}

    def path(name):
        # Mimic path.realpath following both links, without depending on the
        # configuring machine's OS or installed awk implementation.
        target = links.get(name, name)
        exists = name == entry or name in ["/usr/bin/sha256sum", "/usr/bin/uname", "/bin/uname"]
        if os_name == "mac os x":
            exists = exists or name == "/usr/bin/sw_vers"
        return struct(
            exists = exists,
            realpath = links.get(target, target),
        )

    def execute(command, **_kwargs):
        commands.append(command)
        if command[0] == "/usr/bin/sha256sum":
            return struct(return_code = 0, stdout = tool_digest * 64 + "  " + command[1] + "\n")
        if command[0] == "/usr/bin/sw_vers":
            return struct(return_code = 0, stdout = "fixture-os-build\n")
        if command[0] in ["/usr/bin/uname", "/bin/uname"]:
            return struct(return_code = 0, stdout = "Linux {}\n".format(kernel_release))
        return struct(return_code = 1, stdout = "", stderr = "unexpected command")

    def file(name, content, **_kwargs):
        files[name] = content

    test_runtime_repository_impl_for_testing(struct(
        os = struct(name = os_name, arch = "x86_64", environ = {}),
        attr = struct(
            tools = ["awk"],
            tools_by_os = {},
            required = ["awk"],
            runtime_visibility = ["//visibility:private"],
        ),
        path = path,
        execute = execute,
        file = file,
        watch = watched.append,
    ))
    return struct(files = files, watched = watched, commands = commands)

def _linux_impl(ctx):
    env = unittest.begin(ctx)
    for implementation in ["/usr/bin/gawk", "/usr/bin/mawk"]:
        generated = _generate("linux", "/usr/bin/awk", implementation)
        asserts.equals(env, "awk=/usr/bin/awk\n", generated.files["manifest"])
        asserts.true(env, '"awk": "/usr/bin/awk"' in generated.files["BUILD.bazel"])
        asserts.false(env, implementation in generated.files["BUILD.bazel"])
        asserts.true(env, "scope=repository-client\n" in generated.files["fingerprint"])
        asserts.true(env, "awk=/usr/bin/awk sha256=" in generated.files["fingerprint"])
        asserts.false(env, "os_build=" in generated.files["fingerprint"])
        asserts.equals(env, ["/usr/bin/awk"], generated.watched)
        asserts.equals(env, [["/usr/bin/sha256sum", "/usr/bin/awk"]], generated.commands)
    return unittest.end(env)

def _linux_kernel_release_is_not_fingerprinted_impl(ctx):
    env = unittest.begin(ctx)
    first = _generate("linux", "/usr/bin/awk", "/usr/bin/gawk", kernel_release = "6.8.0-34-generic")
    second = _generate("linux", "/usr/bin/awk", "/usr/bin/gawk", kernel_release = "6.8.0-48-generic")
    asserts.equals(env, first.files, second.files)
    return unittest.end(env)

def _tool_digest_is_fingerprinted_impl(ctx):
    env = unittest.begin(ctx)
    first = _generate("linux", "/usr/bin/awk", "/usr/bin/gawk", tool_digest = "a")
    second = _generate("linux", "/usr/bin/awk", "/usr/bin/gawk", tool_digest = "b")
    asserts.true(env, "sha256=" + "a" * 64 in first.files["fingerprint"])
    asserts.true(env, "sha256=" + "b" * 64 in second.files["fingerprint"])
    asserts.true(env, first.files != second.files)
    return unittest.end(env)

def _linux_bin_fallback_impl(ctx):
    env = unittest.begin(ctx)
    generated = _generate("linux", "/bin/awk", "/usr/bin/mawk")
    asserts.equals(env, "awk=/bin/awk\n", generated.files["manifest"])
    asserts.true(env, '"awk": "/bin/awk"' in generated.files["BUILD.bazel"])
    return unittest.end(env)

def _macos_impl(ctx):
    env = unittest.begin(ctx)
    generated = _generate("mac os x", "/usr/bin/awk", "/resolved/bin/awk")
    asserts.equals(env, "awk=/resolved/bin/awk\n", generated.files["manifest"])
    asserts.true(env, '"awk": "/resolved/bin/awk"' in generated.files["BUILD.bazel"])
    asserts.equals(env, ["/resolved/bin/awk"], generated.watched)
    asserts.equals(
        env,
        "scope=repository-client\n" +
        "os=mac os x x86_64\n" +
        "os_build=fixture-os-build\n" +
        "awk=/resolved/bin/awk sha256=" + "a" * 64 + "\n",
        generated.files["fingerprint"],
    )
    asserts.equals(
        env,
        [
            ["/usr/bin/sha256sum", "/resolved/bin/awk"],
            ["/usr/bin/sw_vers", "-buildVersion"],
        ],
        generated.commands,
    )
    return unittest.end(env)

linux_runtime_repository_test = unittest.make(_linux_impl)
linux_runtime_kernel_release_is_not_fingerprinted_test = unittest.make(_linux_kernel_release_is_not_fingerprinted_impl)
linux_runtime_tool_digest_is_fingerprinted_test = unittest.make(_tool_digest_is_fingerprinted_impl)
linux_runtime_bin_fallback_test = unittest.make(_linux_bin_fallback_impl)
macos_runtime_repository_test = unittest.make(_macos_impl)
