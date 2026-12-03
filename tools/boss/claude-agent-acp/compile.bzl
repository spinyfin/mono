"""Compile with the pinned native Bun runtime, without cross-runtime downloads."""

def compile_binary(name, entry, mac_only = False, testonly = False):
    """Select a build action whose execution OS/CPU matches the output platform.

    Args:
        name: Private alias name for the selected compiled executable.
        entry: Entry point label in the patched upstream source repository.
        mac_only: Restrict the executable to supported macOS platforms.
        testonly: Mark the generated targets as test-only.
    """
    choices = {}
    for os in (["darwin"] if mac_only else ["darwin", "linux"]):
        for cpu in ["aarch64", "x64"]:
            platform = os + "_" + cpu
            constraints = [
                "@platforms//os:" + ("osx" if os == "darwin" else "linux"),
                "@platforms//cpu:" + ("aarch64" if cpu == "aarch64" else "x86_64"),
            ]
            target = name + "_" + platform
            native.genrule(
                name = target,
                testonly = testonly,
                srcs = ["@claude_agent_acp_source//:sources", entry],
                outs = [target + "/binary"],
                cmd = "$(location :bun) build $(location " + entry + ") --compile --no-compile-autoload-dotenv --no-compile-autoload-bunfig --outfile $@",
                tools = [":bun"],
                exec_compatible_with = constraints,
                target_compatible_with = constraints,
                visibility = ["//visibility:private"],
            )
            choices[":" + platform] = ":" + target
    native.alias(
        name = name,
        testonly = testonly,
        actual = select(choices),
        target_compatible_with = ["@platforms//os:osx"] if mac_only else [],
        visibility = ["//visibility:private"],
    )
