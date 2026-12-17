load("@build_bazel_rules_swift//swift:swift.bzl", "swift_library")

package(
    default_visibility = ["//visibility:private"],
    features = ["swift.treat_warnings_as_errors"],
)

swift_library(
    name = "SwiftTreeSitter",
    srcs = glob(["Sources/SwiftTreeSitter/*.swift"]),
    copts = [
        "-enable-experimental-feature",
        "StrictConcurrency",
    ],
    module_name = "SwiftTreeSitter",
    target_compatible_with = ["@platforms//os:macos"],
    visibility = [
        "@@//lib/swift/diff-viewer/Sources/DiffHighlighting:__pkg__",
        "@@//lib/swift/diff-viewer/Tests/DiffHighlighting:__pkg__",
    ],
    deps = ["@@//third_party/tree_sitter:tree_sitter"],
)

exports_files(
    ["LICENSE"],
    visibility = ["@@//third_party/tree_sitter:__pkg__"],
)
