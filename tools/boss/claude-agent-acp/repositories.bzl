"""Pinned source and lockfile-resolved runtime packages; no package-manager install."""

load(":source.bzl", "download_source")

def _include_package(_path, package, typecheck):
    return not package.get("optional", False) and (typecheck or not package.get("dev", False))

def _source_impl(ctx):
    download_source(
        ctx,
        url = "https://codeload.github.com/agentclientprotocol/claude-agent-acp/tar.gz/refs/tags/v0.110.0",
        sha256 = "3ead338e23359ce7dc8e243c96026d7251b3873001dd6ebc07e9f9e938975792",
        strip_prefix = "claude-agent-acp-0.110.0",
        patches = [ctx.attr.patch, ctx.attr.retry_patch, ctx.attr.lifecycle_patch, ctx.attr.turn_lifecycle_patch],
        typecheck_packages = [
            "node_modules/typescript",
            "node_modules/@types/node",
            "node_modules/@tsconfig/node22",
            "node_modules/undici-types",
        ],
        package_filter = _include_package,
        test_dir = "src/tests",
    )
    ctx.file("src/api-retry.ts", ctx.read(ctx.attr.retry))
    ctx.file("src/native-launch.ts", ctx.read(ctx.attr.launch))

acp_source = repository_rule(
    implementation = _source_impl,
    attrs = {
        "patch": attr.label(mandatory = True),
        "retry_patch": attr.label(mandatory = True),
        "lifecycle_patch": attr.label(mandatory = True),
        "retry": attr.label(mandatory = True),
        "turn_lifecycle_patch": attr.label(mandatory = True),
        "launch": attr.label(mandatory = True),
        "build_file": attr.label(mandatory = True),
    },
)
