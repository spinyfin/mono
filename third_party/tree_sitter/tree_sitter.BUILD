load("@build_bazel_rules_swift//swift:swift_interop_hint.bzl", "swift_interop_hint")
load("@rules_cc//cc:cc_library.bzl", "cc_library")

package(default_visibility = ["//visibility:private"])

swift_interop_hint(
    name = "tree_sitter_swift_interop",
    module_name = "TreeSitter",
)

cc_library(
    name = "TreeSitter",
    srcs = glob(
        [
            "lib/src/*.c",
            "lib/src/**/*.h",
        ],
        exclude = [
            "lib/src/lib.c",
        ],
    ),
    hdrs = ["lib/include/tree_sitter/api.h"],
    aspect_hints = [":tree_sitter_swift_interop"],
    copts = [
        "-std=c11",
        "-fPIC",
    ],
    includes = [
        "lib/include",
        "lib/src",
    ],
    linkstatic = True,
    local_defines = [
        "_POSIX_C_SOURCE=200112L",
        "_DEFAULT_SOURCE",
    ] + select({
        "@platforms//os:macos": ["_DARWIN_C_SOURCE"],
        "//conditions:default": [],
    }),
    visibility = [
        "@@//third_party/tree_sitter:__pkg__",
    ],
)

exports_files(
    [
        "LICENSE",
        "lib/src/unicode/LICENSE",
    ],
    visibility = ["@@//third_party/tree_sitter:__pkg__"],
)
