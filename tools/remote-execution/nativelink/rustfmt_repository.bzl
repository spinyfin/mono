"""The exact rustfmt NativeLink's release build checks patched Rust with.

The release build runs NativeLink's own rules_rust `rustfmt` aspect, which uses
`rust.toolchain(rustfmt_version = "nightly/2026-08-26", edition = "2024")` from
the pinned NativeLink source. To run that same check before merge, this
repository materializes the same checksum-pinned rustfmt and rustc archives
into one tree, as rules_rust's toolchain repository does: rustfmt loads
`librustc_driver` from the rustc archive next to its `bin` directory.

Keep the version and checksums in step with the pinned NativeLink archive's
`rust.toolchain` `rustfmt_version` and `sha256s` entries.
"""

# Rust release -> per-target archive sha256s, from NativeLink's MODULE.bazel.
_RUSTFMT_SHA256 = {
    "aarch64-apple-darwin": "07eb90895af653ad857d081954d95cd7ef44cff911228370e4d35962796963e6",
    "x86_64-unknown-linux-gnu": "e0c21e33071676ce246099fa07ecf54ba27538a019ddb0074f8a2c7bef3f2bbf",
}

_RUSTC_SHA256 = {
    "aarch64-apple-darwin": "36350952bd979f04b99dbd23d30e7f273ebf3013ff9e39149f3956ea7ef8fc8a",
    "x86_64-unknown-linux-gnu": "7e878ee96083cead25fb1f5755e8c4bad0f8c3acf8b7bc6fd07532cc672c952e",
}

_RUST_NIGHTLY_DATE = "2026-08-26"

def _nativelink_rustfmt_repository_impl(ctx):
    arch = "aarch64" if ctx.os.arch in ("aarch64", "arm64") else "x86_64"
    if ctx.os.name == "mac os x":
        triple = arch + "-apple-darwin"
    elif ctx.os.name == "linux":
        triple = arch + "-unknown-linux-gnu"
    else:
        fail("the NativeLink rustfmt check does not support " + ctx.os.name)
    if triple not in _RUSTFMT_SHA256:
        fail("the NativeLink rustfmt check does not support " + triple)

    ctx.download_and_extract(
        url = "https://static.rust-lang.org/dist/{}/rustfmt-nightly-{}.tar.xz".format(
            _RUST_NIGHTLY_DATE,
            triple,
        ),
        sha256 = _RUSTFMT_SHA256[triple],
        stripPrefix = "rustfmt-nightly-{}/rustfmt-preview".format(triple),
    )
    ctx.download_and_extract(
        url = "https://static.rust-lang.org/dist/{}/rustc-nightly-{}.tar.xz".format(
            _RUST_NIGHTLY_DATE,
            triple,
        ),
        sha256 = _RUSTC_SHA256[triple],
        stripPrefix = "rustc-nightly-{}/rustc".format(triple),
    )
    ctx.file("BUILD.bazel", """
filegroup(
    name = "rustfmt",
    srcs = ["bin/rustfmt"],
    data = glob(["lib/**"]),
    visibility = {visibility},
)
""".format(visibility = repr(ctx.attr.visible_to)))

nativelink_rustfmt_repository = repository_rule(
    implementation = _nativelink_rustfmt_repository_impl,
    attrs = {
        "visible_to": attr.string_list(mandatory = True),
    },
)
