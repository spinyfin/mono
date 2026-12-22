load("@rules_cc//cc:cc_library.bzl", "cc_library")

package(default_visibility = ["//visibility:private"])

cc_library(
    name = "utf8proc",
    testonly = True,
    srcs = ["utf8proc.c"],
    hdrs = ["utf8proc.h"],
    copts = [
        "-std=c99",
        "-w",
    ],
    defines = ["UTF8PROC_STATIC"],
    includes = ["."],
    linkstatic = True,
    target_compatible_with = ["@platforms//os:osx"],
    textual_hdrs = ["utf8proc_data.c"],
    visibility = ["@tmux_source//:__pkg__"],
)
