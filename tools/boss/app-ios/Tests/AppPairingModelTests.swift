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
    let loadError = Mutex<CredentialsStoreError?>(nil)

    var value: EngineCredentials? { stored.withLock { $0 } }

    func load() throws -> EngineCredentials? {
        if let error = loadError.withLock({ $0 }) { throw error }
        return stored.withLock { $0 }
    }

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
        watch: StreamStore<EngineStatusProjection>.Subscribe? = nil,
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
            runWatch: watch != nil,
            watch: watch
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
        XCTAssertEqual(model.banner, .info("Connecting to Studio…"))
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
        let model = model(clipboard: "https://example.invalid", redeem: { _, _, _ in
            redeemed.withLock { $0 = true }
            throw RPCError(code: .internalError, message: "should not run")
        })
        model.start()
        await model.pastePairingLink()
        XCTAssertFalse(redeemed.withLock { $0 })
        XCTAssertEqual(model.screen, .pairing)
        XCTAssertEqual(
            model.pairingError,
            "That is not a Boss pairing link. Copy the boss-pair:// link from the Mac terminal.")
    }

    func testExpiredInviteSurfacesAnInlineError() async {
        let model = model(clipboard: link(), redeem: { _, _, _ in
            throw RPCError(code: .unauthenticated, message: "pairing token is invalid or no longer active")
        })
        model.start()
        await model.pastePairingLink()
        XCTAssertEqual(model.screen, .pairing)
        XCTAssertNil(try store.load())
        XCTAssertEqual(
            model.pairingError,
            "This pairing link is invalid or has already been used. Generate a new one with bossctl devices pair.")
    }

    func testUnreachableEngineStaysOnThePairingScreen() async {
        let model = model(clipboard: link(), redeem: { _, _, _ in
            throw RPCError(code: .unavailable, message: "connection refused")
        })
        model.start()
        await model.pastePairingLink()
        XCTAssertEqual(model.screen, .pairing)
        XCTAssertTrue(model.pairingError?.contains("Tailscale") == true)
    }

    func testBlankDeviceNameIsRefusedBeforeRedeem() async {
        let redeemed = Mutex(false)
        let model = model(clipboard: link(), redeem: { _, _, _ in
            redeemed.withLock { $0 = true }
            throw RPCError(code: .internalError, message: "should not run")
        })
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

        model.handleTerminalStreamStatus(.unauthorized, generation: model.sessionGeneration)

        XCTAssertEqual(model.screen, .pairing)
        XCTAssertNil(try store.load())
        XCTAssertEqual(
            model.revocationNotice,
            "This device was unpaired from the engine. Pair it again.")
    }


    func testUpgradeRequiredStaysPairedAndShowsTheEngineMessage() async {
        let stopped = expectation(description: "upgrade required")
        let model = model(clipboard: link(), watch: { _, _ in
            stopped.fulfill()
            throw HandshakeError.upgradeRequired(message: "Update Boss iOS to keep talking to this engine.")
        })
        model.start()
        await model.pastePairingLink()
        await fulfillment(of: [stopped], timeout: 2)
        // The stream's terminal state is applied on the main actor after subscribe returns.
        let deadline = ContinuousClock.now + .seconds(2)
        while model.connectionStatus == .connecting, ContinuousClock.now < deadline {
            try? await Task.sleep(for: .milliseconds(10))
        }
        XCTAssertEqual(model.screen, .session)
        XCTAssertEqual(try store.load()?.deviceID, "device-1")
        XCTAssertEqual(model.banner, .error("Update Boss iOS to keep talking to this engine."))
        model.unpair()
    }

    func testForegroundRestartsAStreamThatFailedForGood() async throws {
        let attempts = Mutex(0)
        let model = model(clipboard: link(), watch: { _, deliver in
            let attempt = attempts.withLock { value in value += 1; return value }
            if attempt == 1 {
                throw RPCError(code: .internalError, message: "client session storage is unavailable")
            }
            _ = await deliver(Boss_Client_V1_EngineStatus())
            try await Task.sleep(for: .seconds(60))
        })
        model.start()
        await model.pastePairingLink()
        await waitFor(.failed("client session storage is unavailable"), in: model)

        model.handleScenePhase(.active)

        await waitFor(.live, in: model)
        XCTAssertEqual(attempts.withLock { $0 }, 2)
        model.unpair()
    }

    private func waitFor(_ status: StreamStatus, in model: AppModel) async {
        let deadline = ContinuousClock.now + .seconds(2)
        while model.connectionStatus != status, ContinuousClock.now < deadline {
            try? await Task.sleep(for: .milliseconds(10))
        }
        XCTAssertEqual(model.connectionStatus, status)
    }

    func testTransientLoadFailurePreservesPairingAndRetryLoadsIt() async throws {
        let model = model(clipboard: link())
        model.start()
        await model.pastePairingLink()
        let saved = try XCTUnwrap(store.value)
        let restarted = self.model()
        store.loadError.withLock { $0 = .keychain(-25308) }
        restarted.start()
        XCTAssertEqual(store.value, saved)
        XCTAssertTrue(restarted.loadFailed)
        XCTAssertTrue(restarted.pairingError?.contains("load") == true)
        await restarted.redeem(linkText: link(name: "Other"))
        XCTAssertEqual(store.value, saved)
        store.loadError.withLock { $0 = nil }
        restarted.start()
        XCTAssertEqual(restarted.screen, .session)
        XCTAssertEqual(restarted.credentials, saved)
        XCTAssertFalse(restarted.loadFailed)
        XCTAssertNil(restarted.pairingError)
    }

    func testCorruptedLoadDeletesTheUnreadableItem() async throws {
        let model = model(clipboard: link())
        model.start()
        await model.pastePairingLink()
        store.loadError.withLock { $0 = .corrupted }
        let restarted = self.model()
        restarted.start()
        XCTAssertNil(store.value)
        XCTAssertEqual(restarted.screen, .pairing)
        XCTAssertFalse(restarted.loadFailed)
        XCTAssertEqual(restarted.pairingError, "Saved pairing could not be read. Pair this device again.")
    }

    func testPairingLinkCannotReplaceAnActiveSession() async throws {
        let model = model(clipboard: link())
        model.start()
        await model.redeem(linkText: link())
        let saved = try XCTUnwrap(store.value)
        let generation = model.sessionGeneration
        await model.redeem(linkText: link(name: "Other"))
        model.start()
        XCTAssertEqual(model.credentials, saved)
        XCTAssertEqual(store.value, saved)
        XCTAssertEqual(model.sessionGeneration, generation)
        XCTAssertNil(model.pairingError)
    }

    func testOldStreamCannotChangeTheNextSession() async throws {
        let attempts = Mutex(0)
        let pending = Mutex<CheckedContinuation<Void, Never>?>(nil)
        let first = expectation(description: "old stream waiting")
        let second = expectation(description: "new stream live")
        let late = expectation(description: "late callback delivered")
        let model = model(clipboard: link(), watch: { _, deliver in
            let attempt = attempts.withLock { value in value += 1; return value }
            var frame = Boss_Client_V1_EngineStatus()
            if attempt == 1 {
                await withCheckedContinuation { continuation in
                    pending.withLock { $0 = continuation }
                    first.fulfill()
                }
                frame.engineVersion = "old"
                _ = await deliver(frame)
                late.fulfill()
                throw RPCError(code: .permissionDenied, message: "old session revoked")
            }
            frame.engineVersion = "new"
            _ = await deliver(frame)
            second.fulfill()
            try await Task.sleep(for: .seconds(60))
        })
        model.start()
        await model.pastePairingLink()
        await fulfillment(of: [first], timeout: 2)
        let oldGeneration = model.sessionGeneration
        model.unpair()
        await model.redeem(linkText: link(name: "Other"))
        await fulfillment(of: [second], timeout: 2)
        pending.withLock { $0?.resume(); $0 = nil }
        await fulfillment(of: [late], timeout: 2)
        model.handleTerminalStreamStatus(.unauthorized, generation: oldGeneration)
        XCTAssertEqual(model.engineStatus?.engineVersion, "new")
        XCTAssertEqual(model.screen, .session)
        XCTAssertEqual(model.credentials?.engineName, "Other")
        model.unpair()
    }

    func testHealthyDropAndReconnectUpdatesBanner() async {
        let probe = BannerProbe()
        let attempts = Mutex(0)
        let reconnected = expectation(description: "healthy again")
        let model = model(clipboard: link(), watch: { _, deliver in
            let attempt = attempts.withLock { value in value += 1; return value }
            await probe.verify(.info("Connecting to Studio…"))
            _ = await deliver(Boss_Client_V1_EngineStatus())
            await probe.verify(.hidden)
            if attempt == 1 {
                throw RPCError(code: .unavailable, message: "asleep")
            }
            reconnected.fulfill()
            try await Task.sleep(for: .seconds(60))
        })
        probe.model = model
        model.start()
        await model.pastePairingLink()
        await fulfillment(of: [reconnected], timeout: 2)
        XCTAssertEqual(model.connectionStatus, .live)
        model.unpair()
    }

}

@MainActor
private final class BannerProbe {
    var model: AppModel?

    func verify(_ expected: ConnectionBanner) {
        guard let model else { return XCTFail("missing observed model") }
        XCTAssertEqual(model.banner, expected)
        if model.connectionStatus == .connecting { XCTAssertNil(model.engineStatus) }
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

