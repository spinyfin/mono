"""Compile with the pinned native Bun runtime, without cross-runtime downloads."""

def compile_binary(
        name,
        entry,
        mac_only = False,
        testonly = False,
        overlay_entry = False,
        overlay_sources = [],
        source_repo = "@claude_agent_acp_source",
        overlay_filename = "boss-contract.ts"):
    """Select a build action whose execution OS/CPU matches the output platform.

    Args:
        name: Private alias name for the selected compiled executable.
        entry: Entry point label in the patched upstream source repository, or
            a workspace source file to overlay into `src/` when `overlay_entry`
            is True.
        mac_only: Restrict the executable to supported macOS platforms.
        testonly: Mark the generated targets as test-only.
        overlay_entry: Stage `source_repo` in a temporary directory and copy
            `entry` into `src/` so test-only entry points stay out of the
            production source repository and adapter inputs.
        overlay_sources: Additional test helpers copied alongside the entry.
        source_repo: External repository containing the patched adapter sources.
        overlay_filename: Name of the copied entry under `src/` when overlaying.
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
                srcs = [source_repo + "//:sources", source_repo + "//:package.json", entry] + overlay_sources
                cmd = (
                    "repo_root=$$(cd $$(dirname $(location " + source_repo + "//:package.json)) && pwd) && " +
                    "tmp=$$(mktemp -d) && " +
                    "trap 'rm -rf \"$$tmp\"' EXIT && " +
                    "ln -s \"$$repo_root/node_modules\" \"$$tmp/node_modules\" && " +
                    "ln -s \"$$repo_root/package.json\" \"$$tmp/package.json\" && " +
                    "ln -s \"$$repo_root/tsconfig.json\" \"$$tmp/tsconfig.json\" && " +
                    "mkdir \"$$tmp/src\" && " +
                    "for f in \"$$repo_root\"/src/*; do ln -s \"$$f\" \"$$tmp/src/\"; done && " +
                    "cp $(location " + entry + ") \"$$tmp/src/" + overlay_filename + "\" && " +
                    "".join(["cp $(location " + source + ") \"$$tmp/src/\" && " for source in overlay_sources]) +
                    "$(location //tools/boss/claude-agent-acp:bun) build \"$$tmp/src/" + overlay_filename + "\" --compile --no-compile-autoload-dotenv --no-compile-autoload-bunfig --outfile $@"
                )
            else:
                srcs = [source_repo + "//:sources", entry]
                cmd = "$(location //tools/boss/claude-agent-acp:bun) build $(location " + entry + ") --compile --no-compile-autoload-dotenv --no-compile-autoload-bunfig --outfile $@"
            native.genrule(
                name = target,
                testonly = testonly,
                srcs = srcs,
                outs = [target + "/binary"],
                cmd = cmd,
                tools = ["//tools/boss/claude-agent-acp:bun"],
                exec_compatible_with = constraints,
                target_compatible_with = constraints,
                visibility = ["//visibility:private"],
            )
            choices["//tools/boss/claude-agent-acp:" + platform] = ":" + target
    native.alias(
        name = name,
        testonly = testonly,
        actual = select(choices),
        target_compatible_with = ["@platforms//os:osx"] if mac_only else [],
        visibility = ["//visibility:private"],
    )

def signed_binary(name, src, out, entitlements, visibility = ["//visibility:private"], testonly = True):
    """Ad-hoc sign an executable with the installer's entitlements.

    Args:
        name: Signed target name.
        src: Executable to sign.
        out: Signed output path.
        entitlements: Installer entitlements file label.
        visibility: Bazel visibility for the signed target. Defaults to private.
        testonly: Whether the signed output is only used by tests.
    """
    native.genrule(
        name = name,
        testonly = testonly,
        srcs = [src, entitlements],
        outs = [out],
        cmd = "cp $(location " + src + ") $@ && chmod u+w $@ && " +
              "/usr/bin/codesign --force --sign - --options runtime " +
              "--entitlements $(location " + entitlements + ") $@ && " +
              "/usr/bin/codesign --verify --strict $@",
        tags = ["requires-darwin"],
        target_compatible_with = ["@platforms//os:osx"],
        visibility = visibility,
    )
