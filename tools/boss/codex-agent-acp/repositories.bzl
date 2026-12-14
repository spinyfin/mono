"""Pinned Codex ACP source, lockfile-resolved runtime packages, and native CLI."""

def _source_impl(ctx):
    ctx.download_and_extract(
        url = "https://codeload.github.com/agentclientprotocol/codex-acp/tar.gz/refs/tags/v2.14.1",
        sha256 = "a4521c4e07e0417363055ffd60543369317074155bd8d80b27e976f4a45742ac",
        stripPrefix = "codex-acp-2.14.1",
        type = "tar.gz",
    )
    ctx.patch(ctx.attr.patch, strip = 1)
    lock = json.decode(ctx.read("package-lock.json"))
    for path, package in lock["packages"].items():
        if not path or package.get("optional", False) or package.get("dev", False):
            continue
        if "resolved" not in package or "integrity" not in package:
            continue

        # Preserve the lockfile's nested node_modules layout, URLs and
        # integrity hashes. Optional @openai/codex-{os} packages are omitted:
        # Boss ships the matching native CLI as sibling `codex-cli`.
        ctx.download_and_extract(
            url = package["resolved"],
            integrity = package["integrity"],
            output = path,
            stripPrefix = "node" if path == "node_modules/@types/node" else "package",
        )
    ctx.file("BUILD.bazel", ctx.read(ctx.attr.build_file))

codex_acp_source = repository_rule(
    implementation = _source_impl,
    attrs = {
        "patch": attr.label(mandatory = True),
        "build_file": attr.label(mandatory = True),
    },
)

def _cli_impl(ctx):
    tag = "rust-v0.177.3"
    asset = ctx.attr.asset
    ctx.download_and_extract(
        url = "https://github.com/openai/codex/releases/download/" + tag + "/" + asset + ".tar.gz",
        sha256 = ctx.attr.sha256,
    )
    host_asset = asset.replace("codex-", "codex-code-mode-host-", 1)
    ctx.download_and_extract(
        url = "https://github.com/openai/codex/releases/download/" + tag + "/" + host_asset + ".tar.gz",
        sha256 = ctx.attr.host_sha256,
    )
    ctx.file(
        "BUILD.bazel",
        'package(default_visibility = ["@@//tools/boss/codex-agent-acp:__pkg__"])\n' +
        'filegroup(name = "cli", srcs = ["{}"])\n'.format(asset) +
        'filegroup(name = "code_mode_host", srcs = ["{}"])\n'.format(host_asset),
    )

codex_acp_cli = repository_rule(
    implementation = _cli_impl,
    attrs = {
        "asset": attr.string(mandatory = True),
        "sha256": attr.string(mandatory = True),
        "host_sha256": attr.string(mandatory = True),
    },
)
