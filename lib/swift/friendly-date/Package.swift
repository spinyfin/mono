// swift-tools-version: 6.2
import PackageDescription

// Lets `swift run Boss` in app-macos resolve the formatter. Bazel builds use
// BUILD.bazel.
let package = Package(
    name: "friendly-date",
    platforms: [.macOS(.v15), .iOS(.v18)],
    products: [
        .library(name: "BossFriendlyDate", targets: ["BossFriendlyDate"]),
    ],
    targets: [
        .target(name: "BossFriendlyDate", path: "Sources"),
        .testTarget(
            name: "BossFriendlyDateTests",
            dependencies: ["BossFriendlyDate"],
            path: "Tests"
        ),
    ]
)
