"""Pinned Codex ACP source, lockfile-resolved runtime packages, and native CLI."""

load("//tools/boss/claude-agent-acp:source.bzl", "download_source")

def _include_package(path, package, typecheck):
    typecheck = typecheck or path.startswith("node_modules/@typescript/")
    return typecheck or not (package.get("optional", False) or package.get("dev", False))

def _source_impl(ctx):
    download_source(
        ctx,
        url = "https://codeload.github.com/agentclientprotocol/codex-acp/tar.gz/refs/tags/v2.14.1",
        sha256 = "a4521c4e07e0417363055ffd60543369317074155bd8d80b27e976f4a45742ac",
        strip_prefix = "codex-acp-2.14.1",
        patches = [ctx.attr.patch],
        typecheck_packages = [
            "node_modules/typescript",
            "node_modules/@types/node",
            "node_modules/@types/cross-spawn",
            "node_modules/undici-types",
        ],
        package_filter = _include_package,
        test_dir = "src/__tests__",
    )

codex_acp_source = repository_rule(
    implementation = _source_impl,
    attrs = {
        "patch": attr.label(mandatory = True),
        "build_file": attr.label(mandatory = True),
    },
)
