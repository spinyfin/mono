// swift-tools-version: 6.2
import PackageDescription

// Lets `swift run Boss` in app-macos resolve the parsers. Bazel builds use
// BUILD.bazel.
let package = Package(
    name: "question-explanation",
    platforms: [.macOS(.v15), .iOS(.v18)],
    products: [
        .library(name: "BossQuestionExplanation", targets: ["BossQuestionExplanation"]),
    ],
    targets: [
        .target(name: "BossQuestionExplanation", path: "Sources"),
        .testTarget(
            name: "BossQuestionExplanationTests",
            dependencies: ["BossQuestionExplanation"],
            path: "Tests"
        ),
    ]
)
