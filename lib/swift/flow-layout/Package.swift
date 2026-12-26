// swift-tools-version: 6.2
import PackageDescription

// Lets `swift run Boss` in app-macos resolve the layout. Bazel builds use
// BUILD.bazel.
let package = Package(
    name: "flow-layout",
    platforms: [.macOS(.v15), .iOS(.v18)],
    products: [
        .library(name: "BossFlowLayout", targets: ["BossFlowLayout"]),
    ],
    targets: [
        .target(name: "BossFlowLayout", path: "Sources"),
        .testTarget(
            name: "BossFlowLayoutTests",
            dependencies: ["BossFlowLayout"],
            path: "Tests"
        ),
    ]
)
