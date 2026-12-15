"""Pinned, self-contained opencode release archives; no runtime installs."""

load("@bazel_tools//tools/build_defs/repo:http.bzl", "http_archive")

def opencode_repositories():
    """Fetch the macOS executables with release-published SHA-256 digests."""
    for platform, digest in {
        "arm64": "c0be3f34dde2fdcb31b25120f303c6ed5b69b828f16e5e0fbecff21a882adda1",
        "x64": "39aabb10005059f80f007a119a33405dcd46325300993eb6cbcc961c7243dd31",
    }.items():
        http_archive(
            name = "opencode_darwin_" + platform,
            urls = ["https://github.com/anomalyco/opencode/releases/download/v1.19.6/opencode-darwin-" + platform + ".zip"],
            sha256 = digest,
            build_file = "//tools/boss/opencode-acp:source.BUILD",
        )

def _extension_impl(_ctx):
    opencode_repositories()

opencode = module_extension(implementation = _extension_impl)
