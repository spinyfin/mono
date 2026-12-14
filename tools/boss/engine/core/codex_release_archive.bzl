"""Checksum-pinned openai/codex release archive (CLI + code-mode host).

Coordinator packaging and worker compatibility tests both download the same
GitHub release layout. Callers supply version, asset checksums, the CLI
filegroup name, and visibility so the two pins stay independent.
"""

def _codex_release_archive_impl(repo_ctx):
    tag = "rust-v" + repo_ctx.attr.version
    asset = repo_ctx.attr.asset
    repo_ctx.download_and_extract(
        url = "https://github.com/openai/codex/releases/download/" + tag + "/" + asset + ".tar.gz",
        sha256 = repo_ctx.attr.sha256,
    )
    host_asset = asset.replace("codex-", "codex-code-mode-host-", 1)
    repo_ctx.download_and_extract(
        url = "https://github.com/openai/codex/releases/download/" + tag + "/" + host_asset + ".tar.gz",
        sha256 = repo_ctx.attr.host_sha256,
    )
    if repo_ctx.attr.license_sha256:
        repo_ctx.download(
            url = "https://raw.githubusercontent.com/openai/codex/" + tag + "/LICENSE",
            output = "LICENSE",
            sha256 = repo_ctx.attr.license_sha256,
        )
        repo_ctx.download(
            url = "https://raw.githubusercontent.com/openai/codex/" + tag + "/NOTICE",
            output = "NOTICE",
            sha256 = repo_ctx.attr.notice_sha256,
        )
    vis = ", ".join(['"{}"'.format(label) for label in repo_ctx.attr.build_visibility])
    license_group = ""
    if repo_ctx.attr.license_sha256:
        license_group = (
            'filegroup(name = "license", srcs = ["LICENSE"])\n' +
            'filegroup(name = "notice", srcs = ["NOTICE"])\n'
        )
    repo_ctx.file(
        "BUILD.bazel",
        "package(default_visibility = [{vis}])\n".format(vis = vis) +
        'filegroup(name = "{name}", srcs = ["{asset}"])\n'.format(
            name = repo_ctx.attr.cli_target,
            asset = asset,
        ) +
        'filegroup(name = "code_mode_host", srcs = ["{}"])\n'.format(host_asset) +
        license_group,
    )

codex_release_archive = repository_rule(
    implementation = _codex_release_archive_impl,
    attrs = {
        "version": attr.string(mandatory = True),
        "asset": attr.string(mandatory = True),
        "sha256": attr.string(mandatory = True),
        "host_sha256": attr.string(mandatory = True),
        "cli_target": attr.string(mandatory = True),
        "build_visibility": attr.string_list(mandatory = True),
        "license_sha256": attr.string(default = ""),
        "notice_sha256": attr.string(default = ""),
    },
)
