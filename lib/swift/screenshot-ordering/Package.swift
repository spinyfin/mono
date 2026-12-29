// swift-tools-version: 6.2
import PackageDescription

let package = Package(
    name: "screenshot-ordering",
    platforms: [.macOS(.v15), .iOS(.v18)],
    products: [
        .library(name: "BossScreenshotOrdering", targets: ["BossScreenshotOrdering"]),
    ],
    targets: [
        .target(name: "BossScreenshotOrdering", path: "Sources"),
        .testTarget(
            name: "BossScreenshotOrderingTests",
            dependencies: ["BossScreenshotOrdering"],
            path: "Tests"
        ),
    ]
)