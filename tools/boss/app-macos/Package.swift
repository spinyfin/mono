// swift-tools-version: 6.2
import PackageDescription

let package = Package(
    name: "Boss",
    platforms: [.macOS(.v15)],
    products: [
        .executable(name: "Boss", targets: ["Boss"]),
    ],
    dependencies: [
        .package(url: "https://github.com/gonzalezreal/textual", from: "0.3.1"),
        .package(path: "../../../lib/swift/chat-image"),
        .package(path: "../../../lib/swift/chat-presentation"),
        .package(path: "../../../lib/swift/flow-layout"),
        .package(path: "../../../lib/swift/friendly-date"),
        .package(path: "../../../lib/swift/question-explanation"),
        .package(path: "../../../lib/swift/screenshot-ordering"),
        .package(path: "../../../lib/swift/table-layout"),
    ],
    targets: [
        .binaryTarget(
            name: "GhosttyKit",
            path: "ThirdParty/GhosttyKit.xcframework"
        ),
        .target(name: "ProcessExitGuard", path: "Sources/ProcessExitGuard"),
        .target(name: "DiagnosticIO", path: "Sources/DiagnosticIO"),
        .target(
            name: "UpdateCore",
            dependencies: ["DiagnosticIO"],
            path: "Sources/UpdateCore"
        ),
        .target(
            name: "PaneLayout",
            path: "Sources/PaneLayout"
        ),
        .target(
            name: "CrashWatchdog",
            path: "Sources/CrashWatchdog"
        ),
        .executableTarget(
            name: "Boss",
            dependencies: [
                .product(name: "Textual", package: "textual"),
                .product(name: "BossChatImage", package: "chat-image"),
                .product(name: "BossChatPresentation", package: "chat-presentation"),
                .product(name: "BossFlowLayout", package: "flow-layout"),
                .product(name: "BossFriendlyDate", package: "friendly-date"),
                .product(name: "BossQuestionExplanation", package: "question-explanation"),
                .product(name: "BossScreenshotOrdering", package: "screenshot-ordering"),
                .product(name: "BossTableLayout", package: "table-layout"),
                "GhosttyKit",
                "UpdateCore",
                "DiagnosticIO",
                "CrashWatchdog",
                "ProcessExitGuard",
                "PaneLayout",
            ],
            path: "Sources",
            // RelaunchHelper holds a C source (exit-observer.c) built by Bazel; SwiftPM
            // rejects mixed-language targets, so keep it out of the Boss target.
            exclude: ["ProcessExitGuard", "DiagnosticIO", "UpdateCore", "CrashWatchdog", "PaneLayout", "Resources/RelaunchHelper"],
            resources: [
                .copy("Resources/TrekIcons"),
            ],
            swiftSettings: [
                // Required so @inlinable code in the Textual library (e.g.
                // .textual.textSelection) expands to the real implementation
                // rather than the no-op #else branch.
                .define("TEXTUAL_ENABLE_TEXT_SELECTION"),
            ],
            linkerSettings: [
                .linkedFramework("Carbon"),
                .linkedLibrary("c++"),
            ]
        ),
        .testTarget(
            name: "BossTests",
            dependencies: ["Boss", "PaneLayout", .product(name: "BossFlowLayout", package: "flow-layout")],
            path: "Tests/BossTests"
        ),
        .testTarget(
            name: "PaneLayoutTests",
            dependencies: ["PaneLayout"],
            path: "Tests/PaneLayout"
        ),
        .testTarget(
            name: "UpdateTests",
            dependencies: ["UpdateCore"],
            path: "Tests/UpdateCore"
        ),
    ]
)
