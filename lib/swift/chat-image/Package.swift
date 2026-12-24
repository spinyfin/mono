// swift-tools-version: 6.2
import PackageDescription

// Lets `swift run Boss` in app-macos resolve the image helpers. Bazel builds
// use BUILD.bazel.
let package = Package(
    name: "chat-image",
    platforms: [.macOS(.v15), .iOS(.v18)],
    products: [
        .library(name: "BossChatImage", targets: ["BossChatImage"]),
    ],
    targets: [
        .target(name: "BossChatImage", path: "Sources"),
        .testTarget(
            name: "BossChatImageTests",
            dependencies: ["BossChatImage"],
            path: "Tests"
        ),
    ]
)
