// swift-tools-version: 6.2
import PackageDescription

// Lets `swift run Boss` in app-macos resolve the layout. Bazel builds use
// BUILD.bazel.
let package = Package(
    name: "table-layout",
    platforms: [.macOS(.v15), .iOS(.v18)],
    products: [
        .library(name: "BossTableLayout", targets: ["BossTableLayout"]),
    ],
    targets: [
        .target(name: "BossTableLayout", path: "Sources"),
    ]
)
