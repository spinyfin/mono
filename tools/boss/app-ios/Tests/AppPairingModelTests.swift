import BossClientKit
import BossClientProtocol
import Foundation
import GRPCCore
import Synchronization
import XCTest

@testable import BossIOS

private let invite = String(repeating: "A", count: 43)

private final class MemoryStore: CredentialsStore, Sendable {
    private let stored = Mutex<EngineCredentials?>(nil)

    var value: EngineCredentials? { stored.withLock { $0 } }

    func load() throws -> EngineCredentials? { stored.withLock { $0 } }

    func save(_ credentials: EngineCredentials) throws {
        stored.withLock { $0 = credentials }
    }

    func delete() throws { stored.withLock { $0 = nil } }
}

@MainActor
final class AppPairingModelTests: XCTestCase {
    private let store = MemoryStore()
    private let identity = ClientIdentity(platform: "ios", version: "test")

    private func link(name: String = "Studio") -> String {
        "boss-pair://v1?endpoint=100.64.0.7:9443&invite=\(invite)&name=\(name)"
    }

    private func model(
        clipboard: String? = nil,
        redeem: AppModel.RedeemHandler? = nil
    ) -> AppModel {
        AppModel(
            store: store,
            identity: identity,
            deviceName: "Office iPhone",
            clipboard: { clipboard },
            redeem: redeem ?? { uri, _, _ in
                EngineCredentials(
                    endpoint: uri.endpoint,
                    caCertificateDER: uri.caCertificateDER,
                    deviceID: "device-1",
                    bearerToken: "boss_dev_secret",
                    engineName: uri.engineName
                )
            },
            runWatch: false
        )
    }

    func testStartWithNoCredentialsShowsPairing() {
        let model = model()
        model.start()
        XCTAssertEqual(model.screen, .pairing)
        XCTAssertNil(model.credentials)
    }

    func testStartWithSavedCredentialsOpensTheSession() throws {
        try store.save(
            EngineCredentials(
                endpoint: try XCTUnwrap(EngineEndpoint("100.64.0.7:9443")),
                caCertificateDER: nil,
                deviceID: "device-1",
                bearerToken: "boss_dev_secret",
                engineName: "Studio"
            ))
        let model = model()
        model.start()
        XCTAssertEqual(model.screen, .session)
        XCTAssertEqual(model.credentials?.deviceID, "device-1")
        XCTAssertEqual(model.connectionStatus, .connecting)
    }

    func testPasteRedeemsAndStoresCredentials() async throws {
        let model = model(clipboard: link())
        model.start()
        await model.pastePairingLink()

        XCTAssertEqual(model.screen, .session)
        XCTAssertEqual(model.credentials?.engineName, "Studio")
        XCTAssertEqual(model.credentials?.deviceID, "device-1")
        XCTAssertEqual(try store.load()?.deviceID, "device-1")
        XCTAssertNil(model.pairingError)
        XCTAssertFalse(String(describing: try XCTUnwrap(store.load())).contains("boss_dev_secret"))
    }

    func testEmptyClipboardExplainsHowToPair() async {
        let model = model(clipboard: "   ")
        model.start()
        await model.pastePairingLink()
        XCTAssertEqual(model.screen, .pairing)
        XCTAssertEqual(
            model.pairingError,
            "The clipboard is empty. Copy the pairing link from the Mac terminal, or scan the QR code.")
    }

    func testDamagedLinkStaysUnpairedAndDoesNotCallRedeem() async {
        let redeemed = Mutex(false)
        let model = model(clipboard: "https://example.invalid") { _, _, _ in
            redeemed.withLock { $0 = true }
            throw RPCError(code: .internalError, message: "should not run")
        }
        model.start()
        await model.pastePairingLink()
        XCTAssertFalse(redeemed.withLock { $0 })
        XCTAssertEqual(model.screen, .pairing)
        XCTAssertEqual(
            model.pairingError,
            "That is not a Boss pairing link. Copy the boss-pair:// link from the Mac terminal.")
    }

    func testExpiredInviteSurfacesAnInlineError() async {
        let model = model(clipboard: link()) { _, _, _ in
            throw RPCError(code: .unauthenticated, message: "pairing token is invalid or no longer active")
        }
        model.start()
        await model.pastePairingLink()
        XCTAssertEqual(model.screen, .pairing)
        XCTAssertNil(try store.load())
        XCTAssertEqual(
            model.pairingError,
            "This pairing link is invalid or has already been used. Generate a new one with bossctl devices pair.")
    }

    func testUnreachableEngineStaysOnThePairingScreen() async {
        let model = model(clipboard: link()) { _, _, _ in
            throw RPCError(code: .unavailable, message: "connection refused")
        }
        model.start()
        await model.pastePairingLink()
        XCTAssertEqual(model.screen, .pairing)
        XCTAssertTrue(model.pairingError?.contains("Tailscale") == true)
    }

    func testBlankDeviceNameIsRefusedBeforeRedeem() async {
        let redeemed = Mutex(false)
        let model = model(clipboard: link()) { _, _, _ in
            redeemed.withLock { $0 = true }
            throw RPCError(code: .internalError, message: "should not run")
        }
        model.deviceName = "  "
        model.start()
        await model.pastePairingLink()
        XCTAssertFalse(redeemed.withLock { $0 })
        XCTAssertEqual(model.pairingError, "Give this iPhone a name so the engine can list it.")
    }

    func testUserUnpairForgetsTheKeychainItem() async throws {
        let model = model(clipboard: link())
        model.start()
        await model.pastePairingLink()
        XCTAssertEqual(model.screen, .session)

        model.unpair()
        XCTAssertEqual(model.screen, .pairing)
        XCTAssertNil(try store.load())
        XCTAssertNil(model.credentials)
        XCTAssertNil(model.revocationNotice)
    }

    func testRevocationReturnsToPairingWithANotice() async throws {
        let model = model(clipboard: link())
        model.start()
        await model.pastePairingLink()

        model.handleTerminalStreamStatus(.unauthorized)

        XCTAssertEqual(model.screen, .pairing)
        XCTAssertNil(try store.load())
        XCTAssertEqual(
            model.revocationNotice,
            "This device was unpaired from the engine. Pair it again.")
    }

    func testUpgradeRequiredStaysPairedAndShowsTheEngineMessage() async {
        let model = model(clipboard: link())
        model.start()
        await model.pastePairingLink()

        model.handleTerminalStreamStatus(.upgradeRequired(message: "Update Boss iOS to keep talking to this engine."))

        XCTAssertEqual(model.screen, .session)
        XCTAssertEqual(try store.load()?.deviceID, "device-1")
        XCTAssertEqual(
            model.banner,
            .error("Update Boss iOS to keep talking to this engine."))
    }
}

final class ConnectionBannerTests: XCTestCase {
    private func status(
        health: Boss_Client_V1_EngineHealth = .healthy,
        message: String = "",
        paused: Bool = false
    ) -> Boss_Client_V1_EngineStatus {
        var status = Boss_Client_V1_EngineStatus()
        status.health = health
        status.healthMessage = message
        status.dispatchPaused = paused
        status.engineVersion = "1.0.0"
        return status
    }

    func testConnectingAndHealthyAndProblems() {
        XCTAssertEqual(
            ConnectionBanner(status: .connecting, engine: nil, engineName: "Studio"),
            .info("Connecting to Studio…"))
        XCTAssertEqual(
            ConnectionBanner(status: .live, engine: status(), engineName: "Studio"),
            .hidden)
        XCTAssertEqual(
            ConnectionBanner(status: .live, engine: status(health: .degraded, message: "Disk is slow"), engineName: "Studio"),
            .warning("Disk is slow"))
        XCTAssertEqual(
            ConnectionBanner(status: .live, engine: status(paused: true), engineName: "Studio"),
            .warning("Dispatch is paused on Studio."))
        XCTAssertEqual(
            ConnectionBanner(status: .failed("no route"), engine: nil, engineName: "Studio"),
            .error("no route"))
        XCTAssertEqual(
            ConnectionBanner(status: .idle, engine: nil, engineName: "Studio"),
            .info("Connecting to Studio…"))
    }
}

final class FriendlyDateIOSTests: XCTestCase {
    private func chicago() -> Calendar {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = TimeZone(identifier: "America/Chicago")!
        return calendar
    }

    func testLocalBucketsOmitTheCurrentYear() {
        let calendar = chicago()
        let now = ISO8601DateFormatter().date(from: "2026-12-23T18:00:00-06:00")!
        let earlier = ISO8601DateFormatter().date(from: "2026-12-23T09:16:00-06:00")!
        XCTAssertEqual(FriendlyDate.format(earlier, now: now, calendar: calendar), "9:16 AM")
        let yesterday = ISO8601DateFormatter().date(from: "2026-12-22T14:00:00-06:00")!
        XCTAssertEqual(FriendlyDate.format(yesterday, now: now, calendar: calendar), "Yesterday 2 PM")
        XCTAssertEqual(FriendlyDate.relative(elapsedSeconds: 4), "just now")
        XCTAssertEqual(FriendlyDate.relative(elapsedSeconds: 120), "2 min ago")
        XCTAssertTrue(FriendlyDate.absolute(now, calendar: calendar).contains("2026"))
    }
}
