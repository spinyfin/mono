"""Compile with the pinned native Bun runtime, without cross-runtime downloads."""

def compile_binary(name, entry, mac_only = False, testonly = False, overlay_entry = False, overlay_sources = []):
    """Select a build action whose execution OS/CPU matches the output platform.

    Args:
        name: Private alias name for the selected compiled executable.
        entry: Entry point label in the patched upstream source repository, or
            a workspace source file to overlay into `src/` when `overlay_entry`
            is True.
        mac_only: Restrict the executable to supported macOS platforms.
        testonly: Mark the generated targets as test-only.
        overlay_entry: Stage `@claude_agent_acp_source` in a temporary directory
            and copy `entry` into `src/` so test-only entry points stay out of
            the production source repository and adapter inputs.
        overlay_sources: Additional test helpers copied alongside the entry.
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
            if overlay_entry:
                srcs = ["@claude_agent_acp_source//:sources", "@claude_agent_acp_source//:package.json", entry] + overlay_sources
                cmd = (
                    "repo_root=$$(cd $$(dirname $(location @claude_agent_acp_source//:package.json)) && pwd) && " +
                    "tmp=$$(mktemp -d) && " +
                    "trap 'rm -rf \"$$tmp\"' EXIT && " +
                    "ln -s \"$$repo_root/node_modules\" \"$$tmp/node_modules\" && " +
                    "ln -s \"$$repo_root/package.json\" \"$$tmp/package.json\" && " +
                    "ln -s \"$$repo_root/tsconfig.json\" \"$$tmp/tsconfig.json\" && " +
                    "mkdir \"$$tmp/src\" && " +
                    "for f in \"$$repo_root\"/src/*; do ln -s \"$$f\" \"$$tmp/src/\"; done && " +
                    "cp $(location " + entry + ") \"$$tmp/src/boss-contract.ts\" && " +
                    "".join(["cp $(location " + source + ") \"$$tmp/src/\" && " for source in overlay_sources]) +
                    "$(location :bun) build \"$$tmp/src/boss-contract.ts\" --compile --no-compile-autoload-dotenv --no-compile-autoload-bunfig --outfile $@"
                )
            else:
                srcs = ["@claude_agent_acp_source//:sources", entry]
                cmd = "$(location :bun) build $(location " + entry + ") --compile --no-compile-autoload-dotenv --no-compile-autoload-bunfig --outfile $@"
            native.genrule(
                name = target,
                testonly = testonly,
                srcs = srcs,
                outs = [target + "/binary"],
                cmd = cmd,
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
