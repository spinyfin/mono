import XCTest

@testable import BossClientKit

@MainActor
final class NetworkPathReconnectTests: XCTestCase {
    private var restarts = 0

    private func restartCount(after paths: [NetworkPathSnapshot]) async throws -> Int {
        let channel = BossChannelManager(
            credentials: EngineCredentials(
                endpoint: try XCTUnwrap(EngineEndpoint("127.0.0.1:1")),
                caCertificateDER: nil, deviceID: "device", bearerToken: "token", engineName: "test"),
            identity: ClientIdentity(platform: "test", version: "1"))
        let (stream, continuation) = AsyncStream<NetworkPathSnapshot>.makeStream()
        paths.forEach { continuation.yield($0) }
        continuation.finish()
        restarts = 0
        await channel.reconnect(onChangesIn: stream) { self.restarts += 1 }
        return restarts
    }

    func testOnlyAChangeOfPathReconnects() async throws {
        let wifi = NetworkPathSnapshot(isSatisfied: true, interfaces: ["en0"], gateways: ["10.0.0.1"])
        let otherWifi = NetworkPathSnapshot(isSatisfied: true, interfaces: ["en0"], gateways: ["192.168.1.1"])
        let cellular = NetworkPathSnapshot(isSatisfied: true, interfaces: ["pdp_ip0"])
        let offline = NetworkPathSnapshot(isSatisfied: false, interfaces: [])

        let unchanged = try await restartCount(after: [wifi, wifi])
        let handoff = try await restartCount(after: [wifi, cellular, cellular])
        let roaming = try await restartCount(after: [wifi, otherWifi])
        let outage = try await restartCount(after: [wifi, offline, wifi])

        XCTAssertEqual(unchanged, 0)
        XCTAssertEqual(handoff, 1)
        XCTAssertEqual(roaming, 1)
        XCTAssertEqual(outage, 2)
    }
}
