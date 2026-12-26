// swift-tools-version: 6.2
import PackageDescription

let package = Package(
    name: "chat-presentation",
    platforms: [.macOS(.v15), .iOS(.v18)],
    products: [.library(name: "BossChatPresentation", targets: ["BossChatPresentation"])],
    targets: [
        .target(name: "BossChatPresentation", path: "Sources"),
        .testTarget(
            name: "BossChatPresentationTests",
            dependencies: ["BossChatPresentation"],
            path: "Tests"
        ),
    ]
)
