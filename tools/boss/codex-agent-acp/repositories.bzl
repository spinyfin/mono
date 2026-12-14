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
    typecheck_packages = [
        "node_modules/typescript",
        "node_modules/@types/node",
        "node_modules/@types/cross-spawn",
        "node_modules/undici-types",
    ]
    for path, package in lock["packages"].items():
        typecheck = path in typecheck_packages or path.startswith("node_modules/@typescript/")
        if not path or (not typecheck and (package.get("optional", False) or package.get("dev", False))):
            continue
        if "resolved" not in package or "integrity" not in package:
            continue

        # Preserve the lockfile's nested node_modules layout, URLs and
        # integrity hashes. Optional @openai/codex-{os} packages are omitted:
        # Boss ships the matching native CLI as sibling `codex-cli`.
        strip_prefix = "package"
        if path.startswith("node_modules/@types/"):
            strip_prefix = path.rsplit("/", 1)[-1]
        ctx.download_and_extract(
            url = package["resolved"],
            integrity = package["integrity"],
            output = path,
            stripPrefix = strip_prefix,
        )
    ctx.file("tsconfig.boss.json", json.encode({
        "extends": "./tsconfig.json",
        "exclude": ["node_modules", "dist", "src/__tests__", "src/**/*.test.ts"],
    }))
    ctx.file("BUILD.bazel", ctx.read(ctx.attr.build_file))

codex_acp_source = repository_rule(
    implementation = _source_impl,
    attrs = {
        "patch": attr.label(mandatory = True),
        "build_file": attr.label(mandatory = True),
    },
)
