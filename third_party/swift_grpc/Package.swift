// swift-tools-version: 6.1
import PackageDescription

// Pins for the Swift protobuf / gRPC stack. This manifest has no targets of its
// own: Bazel reads it (with Package.resolved) through rules_swift_package_manager.
// To change a version, edit it here and refresh Package.resolved with
// `swift package --package-path third_party/swift_grpc resolve`.
// Bazel only watches Package.resolved, so check that the refresh rewrote it.
let package = Package(
    name: "BossSwiftGRPC",
    platforms: [.macOS(.v15), .iOS(.v18)],
    dependencies: [
        .package(url: "https://github.com/apple/swift-protobuf.git", exact: "1.44.0"),
        .package(url: "https://github.com/grpc/grpc-swift-2.git", exact: "2.4.4"),
        .package(url: "https://github.com/grpc/grpc-swift-nio-transport.git", exact: "2.13.3"),
        .package(url: "https://github.com/grpc/grpc-swift-protobuf.git", exact: "2.5.0"),
        // Already in the graph through the transport; named here so tests can
        // generate throwaway TLS certificates.
        .package(url: "https://github.com/apple/swift-asn1.git", exact: "1.8.1"),
        .package(url: "https://github.com/apple/swift-certificates.git", exact: "1.23.1"),
        .package(url: "https://github.com/apple/swift-crypto.git", exact: "5.4.0"),
    ]
)
