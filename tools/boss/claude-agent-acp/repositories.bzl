"""Pinned source and lockfile-resolved runtime packages; no package-manager install."""

def _source_impl(ctx):
    ctx.download_and_extract(
        url = "https://codeload.github.com/agentclientprotocol/claude-agent-acp/tar.gz/refs/tags/v0.110.0",
        sha256 = "3ead338e23359ce7dc8e243c96026d7251b3873001dd6ebc07e9f9e938975792",
        stripPrefix = "claude-agent-acp-0.110.0",
        type = "tar.gz",
    )
    ctx.patch(ctx.attr.patch, strip = 1)
    ctx.patch(ctx.attr.retry_patch, strip = 1)
    ctx.patch(ctx.attr.lifecycle_patch, strip = 1)
    ctx.patch(ctx.attr.turn_lifecycle_patch, strip = 1)
    ctx.file("src/api-retry.ts", ctx.read(ctx.attr.retry))
    ctx.file("src/native-launch.ts", ctx.read(ctx.attr.launch))
    lock = json.decode(ctx.read("package-lock.json"))
    typecheck_packages = [
        "node_modules/typescript",
        "node_modules/@types/node",
        "node_modules/@tsconfig/node22",
        "node_modules/undici-types",
    ]
    for path, package in lock["packages"].items():
        if not path or package.get("optional", False) or (package.get("dev", False) and path not in typecheck_packages):
            continue

        # The upstream lock includes peer dependencies. Preserve its exact
        # nested node_modules layout, URLs and integrity hashes. Optional SDK
        # CLI binaries are deliberately omitted: Boss selects installed Claude.
        ctx.download_and_extract(
            url = package["resolved"],
            integrity = package["integrity"],
            output = path,
            stripPrefix = "node" if path == "node_modules/@types/node" else "package",
        )
    ctx.file("tsconfig.boss.json", json.encode({
        "extends": "./tsconfig.json",
        "exclude": ["node_modules", "dist", "src/tests", "src/**/*.test.ts"],
    }))
    ctx.file("BUILD.bazel", ctx.read(ctx.attr.build_file))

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
