import BossClientKit
import BossClientProtocol
import Foundation
import GRPCCore
import Observation
import SwiftUI
import Synchronization

/// Launch-argument fixtures for Simulator screenshots.
///
/// Injects a `CredentialsStore`, clipboard, redeem handler, and status
/// `watch` at `AppModel`'s existing initializer. The watch never dials the
/// engine; captions must say so. Pass:
///
/// `--capture-scene <name> [--capture-appearance light|dark]`
@MainActor
@Observable
final class SimulatorCapture {
    enum Scene: String, CaseIterable, Sendable {
        case pairingFresh = "pairing-fresh"
        case pairingExpired = "pairing-expired"
        case pairingLoadFailed = "pairing-load-failed"
        case qrScanner = "qr-scanner"
        case tabsChat = "tabs-chat"
        case tabsInProgress = "tabs-in-progress"
        case tabsReady = "tabs-ready"
        case bannerConnecting = "banner-connecting"
        case bannerLive = "banner-live"
        case bannerUnavailable = "banner-unavailable"
        case sessionSheet = "session-sheet"
        case sessionUnpair = "session-unpair"
    }

    let scene: Scene
    let flags: SimulatorCaptureFlags

    init(scene: Scene, appearance: ColorScheme? = nil) {
        self.scene = scene
        let tab: ShellTab
        switch scene {
        case .tabsInProgress: tab = .inProgress
        case .tabsReady: tab = .ready
        default: tab = .chat
        }
        self.flags = SimulatorCaptureFlags(
            presentQRScanner: scene == .qrScanner,
            presentSessionSheet: scene == .sessionSheet || scene == .sessionUnpair,
            presentUnpairConfirmation: scene == .sessionUnpair,
            selectedTab: tab,
            colorScheme: appearance
        )
    }

    static func parse(_ arguments: [String]) -> SimulatorCapture? {
        guard let name = flagValue("--capture-scene", in: arguments) else { return nil }
        guard let scene = Scene(rawValue: name) else {
            fatalError("unknown --capture-scene \(name)")
        }
        let appearance: ColorScheme?
        switch flagValue("--capture-appearance", in: arguments) {
        case nil: appearance = nil
        case "light": appearance = .light
        case "dark": appearance = .dark
        case let other?:
            fatalError("unknown --capture-appearance \(other)")
        }
        return SimulatorCapture(scene: scene, appearance: appearance)
    }

    func makeModel() -> AppModel {
        let store = MemoryCredentialsStore()
        if needsSavedPairing {
            store.value = Self.fixtureCredentials
        }
        if scene == .pairingLoadFailed {
            store.loadError = .keychain(-25308)
        }
        return AppModel(
            store: store,
            identity: ClientIdentity(platform: "ios", version: "0.0.0-dev-unstamped"),
            deviceName: "Office iPhone",
            clipboard: { self.clipboard },
            redeem: redeemHandler,
            runWatch: needsWatch,
            watch: needsWatch ? watch : nil
        )
    }

    /// Completes async fixture work after `start()` (paste, wait for banner).
    func finishSetup(_ model: AppModel) async {
        if scene == .pairingExpired {
            await model.pastePairingLink()
            return
        }
        guard needsWatch else { return }
        let deadline = ContinuousClock.now + .seconds(2)
        while ContinuousClock.now < deadline {
            if bannerReady(model) { return }
            try? await Task.sleep(for: .milliseconds(20))
        }
    }

    private var needsSavedPairing: Bool {
        switch scene {
        case .pairingLoadFailed, .tabsChat, .tabsInProgress, .tabsReady,
            .bannerConnecting, .bannerLive, .bannerUnavailable, .sessionSheet, .sessionUnpair:
            true
        case .pairingFresh, .pairingExpired, .qrScanner:
            false
        }
    }

    private var needsWatch: Bool {
        switch scene {
        case .tabsChat, .tabsInProgress, .tabsReady, .bannerConnecting, .bannerLive,
            .bannerUnavailable, .sessionSheet, .sessionUnpair:
            true
        case .pairingFresh, .pairingExpired, .pairingLoadFailed, .qrScanner:
            false
        }
    }

    private var clipboard: String? {
        scene == .pairingExpired ? Self.fixturePairingLink : nil
    }

    private var redeemHandler: AppModel.RedeemHandler {
        { _, _, _ in
            throw RPCError(
                code: .unauthenticated,
                message: "pairing token is invalid or no longer active")
        }
    }

    private var watch: StreamStore<EngineStatusProjection>.Subscribe {
        switch scene {
        case .bannerConnecting:
            return { _, _ in try await Task.sleep(for: .seconds(3600)) }
        case .bannerUnavailable:
            return { _, _ in
                throw RPCError(
                    code: .internalError,
                    message: "Lost the connection to Studio.")
            }
        default:
            return { _, deliver in
                var status = Boss_Client_V1_EngineStatus()
                status.health = .healthy
                status.engineVersion = "0.0.0-dev"
                _ = await deliver(status)
                try await Task.sleep(for: .seconds(3600))
            }
        }
    }

    private func bannerReady(_ model: AppModel) -> Bool {
        switch scene {
        case .bannerConnecting:
            model.connectionStatus == .connecting
        case .bannerUnavailable:
            if case .failed = model.connectionStatus { true } else { false }
        case .tabsChat, .tabsInProgress, .tabsReady, .bannerLive, .sessionSheet, .sessionUnpair:
            model.connectionStatus == .live
        default:
            true
        }
    }

    static let fixturePairingLink =
        "boss-pair://v1?endpoint=100.64.0.7:9443&invite=\(String(repeating: "A", count: 43))&name=Studio"

    static var fixtureCredentials: EngineCredentials {
        EngineCredentials(
            endpoint: EngineEndpoint("100.64.0.7:9443")!,
            caCertificateDER: nil,
            deviceID: "device-1",
            bearerToken: "fixture-not-a-live-session",
            engineName: "Studio")
    }
}

struct SimulatorCaptureFlags: Equatable, Sendable {
    var presentQRScanner = false
    var presentSessionSheet = false
    var presentUnpairConfirmation = false
    var selectedTab: ShellTab = .chat
    var colorScheme: ColorScheme?
}

private struct SimulatorCaptureFlagsKey: EnvironmentKey {
    static let defaultValue = SimulatorCaptureFlags()
}

extension EnvironmentValues {
    var simulatorCaptureFlags: SimulatorCaptureFlags {
        get { self[SimulatorCaptureFlagsKey.self] }
        set { self[SimulatorCaptureFlagsKey.self] = newValue }
    }
}

private func flagValue(_ name: String, in arguments: [String]) -> String? {
    var index = arguments.startIndex
    while index < arguments.endIndex {
        let argument = arguments[index]
        if argument == name {
            let next = arguments.index(after: index)
            guard next < arguments.endIndex else { return nil }
            return arguments[next]
        }
        let prefix = "\(name)="
        if argument.hasPrefix(prefix) {
            return String(argument.dropFirst(prefix.count))
        }
        index = arguments.index(after: index)
    }
    return nil
}

private final class MemoryCredentialsStore: CredentialsStore, Sendable {
    private let stored = Mutex<EngineCredentials?>(nil)
    private let error = Mutex<CredentialsStoreError?>(nil)

    var value: EngineCredentials? {
        get { stored.withLock { $0 } }
        set { stored.withLock { $0 = newValue } }
    }

    var loadError: CredentialsStoreError? {
        get { error.withLock { $0 } }
        set { error.withLock { $0 = newValue } }
    }

    func load() throws -> EngineCredentials? {
        if let error = error.withLock({ $0 }) { throw error }
        return stored.withLock { $0 }
    }

    func save(_ credentials: EngineCredentials) throws {
        stored.withLock { $0 = credentials }
    }

    func delete() throws { stored.withLock { $0 = nil } }
}
