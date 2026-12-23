import BossClientKit
import BossClientProtocol
import Foundation
import GRPCCore
import Observation
import SwiftUI

/// Owns pairing, the Keychain session, and the live engine-status stream.
@MainActor
@Observable
final class AppModel {
    enum Screen: Equatable {
        case launching
        case pairing
        case session
    }

    enum UnpairReason: Equatable {
        case user
        case revoked
        case corrupted
    }

    typealias RedeemHandler = @Sendable (PairingURI, String, ClientIdentity) async throws -> EngineCredentials

    private(set) var screen: Screen = .launching
    private(set) var credentials: EngineCredentials?
    private(set) var pairingError: String?
    private(set) var pairingInProgress = false
    private(set) var revocationNotice: String?
    private(set) var connectionStatus: StreamStatus = .idle
    private(set) var engineStatus: Boss_Client_V1_EngineStatus?
    var deviceName: String

    let identity: ClientIdentity

    @ObservationIgnored private let store: any CredentialsStore
    @ObservationIgnored private let clipboard: () -> String?
    @ObservationIgnored private let redeemHandler: RedeemHandler
    @ObservationIgnored private let runWatch: Bool
    @ObservationIgnored private var channel: BossChannelManager?
    @ObservationIgnored private var sessionTask: Task<Void, Never>?

    init(
        store: any CredentialsStore = KeychainCredentialsStore(),
        identity: ClientIdentity = AppModel.currentIdentity,
        deviceName: String = "iPhone",
        clipboard: @escaping () -> String? = { nil },
        redeem: @escaping RedeemHandler = { link, name, identity in
            try await BossChannelManager.redeem(link, deviceName: name, identity: identity)
        },
        runWatch: Bool = true
    ) {
        self.store = store
        self.identity = identity
        self.deviceName = deviceName
        self.clipboard = clipboard
        self.redeemHandler = redeem
        self.runWatch = runWatch
    }

    /// Bundle version sent in Handshake and RedeemPairingToken.
    static var currentIdentity: ClientIdentity {
        let version = Bundle.main.object(forInfoDictionaryKey: "BossFullVersion") as? String
            ?? Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String
            ?? "0.0.0-dev"
        return ClientIdentity(platform: "ios", version: version)
    }

    func start() {
        do {
            if let credentials = try store.load() {
                self.credentials = credentials
                screen = .session
                beginSession(with: credentials)
                return
            }
        } catch {
            pairingError = Self.describe(error)
            try? store.delete()
        }
        screen = .pairing
    }

    /// Reads Universal Clipboard and redeems a `boss-pair://v1` link when present.
    func pastePairingLink() async {
        guard let text = clipboard()?.trimmingCharacters(in: .whitespacesAndNewlines), !text.isEmpty else {
            pairingError = "The clipboard is empty. Copy the pairing link from the Mac terminal, or scan the QR code."
            return
        }
        await redeem(linkText: text)
    }

    func redeem(linkText: String) async {
        guard !pairingInProgress else { return }
        pairingError = nil
        let uri: PairingURI
        do {
            uri = try PairingURI(parsing: linkText)
        } catch {
            pairingError = Self.describe(error)
            return
        }
        let name = deviceName.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !name.isEmpty else {
            pairingError = "Give this iPhone a name so the engine can list it."
            return
        }
        pairingInProgress = true
        defer { pairingInProgress = false }
        do {
            let credentials = try await redeemHandler(uri, name, identity)
            try store.save(credentials)
            self.credentials = credentials
            revocationNotice = nil
            pairingError = nil
            screen = .session
            beginSession(with: credentials)
        } catch {
            pairingError = Self.describe(error)
        }
    }

    func unpair(reason: UnpairReason = .user) {
        sessionTask?.cancel()
        sessionTask = nil
        let channel = self.channel
        self.channel = nil
        credentials = nil
        engineStatus = nil
        connectionStatus = .idle
        try? store.delete()
        screen = .pairing
        switch reason {
        case .user:
            revocationNotice = nil
            pairingError = nil
        case .revoked:
            revocationNotice = "This device was unpaired from the engine. Pair it again."
            pairingError = nil
        case .corrupted:
            revocationNotice = nil
            pairingError = "Saved pairing could not be read. Pair this device again."
        }
        if let channel {
            Task { await channel.disconnect() }
        }
    }

    /// Drops the TLS connection so the next RPC dials again. Call when the
    /// scene becomes active; stream stores then resume from their cursors.
    func handleScenePhase(_ phase: ScenePhase) {
        guard phase == .active, screen == .session else { return }
        Task { await channel?.disconnect() }
    }

    func applyEngineStatus(_ status: Boss_Client_V1_EngineStatus) {
        engineStatus = status
        connectionStatus = .live
    }

    func handleTerminalStreamStatus(_ status: StreamStatus) {
        connectionStatus = status
        if case .unauthorized = status {
            unpair(reason: .revoked)
        }
    }

    var banner: ConnectionBanner {
        ConnectionBanner(
            status: connectionStatus,
            engine: engineStatus,
            engineName: credentials?.engineName ?? "the engine"
        )
    }

    static func describe(_ error: any Error) -> String {
        switch error {
        case PairingURIError.notAPairingLink:
            return "That is not a Boss pairing link. Copy the boss-pair:// link from the Mac terminal."
        case PairingURIError.unsupportedVersion:
            return "This pairing link is from a newer Boss. Update the iOS app."
        case PairingURIError.malformed, PairingURIError.duplicateParameter,
             PairingURIError.invalidEndpoint, PairingURIError.invalidCertificate,
             PairingURIError.invalidInvite:
            return "This pairing link is damaged. Generate a new one with bossctl devices pair."
        case let PairingURIError.missingParameter(name):
            return "This pairing link is missing \(name). Generate a new one with bossctl devices pair."
        case let HandshakeError.upgradeRequired(message):
            return message
        case let rpc as RPCError:
            switch rpc.code {
            case .unauthenticated, .permissionDenied:
                return "This pairing link is invalid or has already been used. Generate a new one with bossctl devices pair."
            case .unavailable:
                return "Could not reach the engine. Confirm Tailscale is connected on this iPhone and the Mac, and that the listener is on."
            case .deadlineExceeded:
                return "The engine did not answer in time. Confirm the Mac is awake and on the tailnet."
            default:
                return rpc.message.isEmpty ? "Pairing failed." : rpc.message
            }
        case CredentialsStoreError.corrupted:
            return "Saved pairing could not be read. Pair this device again."
        case let CredentialsStoreError.keychain(status):
            return "Could not store the pairing (Keychain status \(status))."
        default:
            return "Pairing failed."
        }
    }

    private func beginSession(with credentials: EngineCredentials) {
        sessionTask?.cancel()
        connectionStatus = .connecting
        engineStatus = nil
        let channel = BossChannelManager(credentials: credentials, identity: identity)
        self.channel = channel
        guard runWatch else { return }
        sessionTask = Task { [weak self] in
            await self?.runSession(channel: channel)
        }
    }

    private func runSession(channel: BossChannelManager) async {
        let monitor = Task {
            await channel.reconnectOnNetworkPathChanges {}
        }
        await withTaskCancellationHandler {
            await watchEngineStatus(on: channel)
        } onCancel: {
            monitor.cancel()
            Task { await channel.disconnect() }
        }
        monitor.cancel()
        await monitor.value
    }

    private func watchEngineStatus(on channel: BossChannelManager) async {
        connectionStatus = .connecting
        let apply: @Sendable (Boss_Client_V1_EngineStatus) async -> Void = { [weak self] frame in
            await self?.applyEngineStatus(frame)
        }
        while !Task.isCancelled {
            do {
                connectionStatus = .connecting
                try await channel.call(retry: .untilCancelled) { client in
                    try await Boss_Client_V1_SessionService.Client(wrapping: client)
                        .watchEngineStatus(Boss_Client_V1_WatchEngineStatusRequest()) { response in
                            for try await frame in response.messages {
                                await apply(frame)
                            }
                        }
                }
            } catch is CancellationError {
                break
            } catch let handshake as HandshakeError {
                handleTerminalStreamStatus(Self.classify(handshake))
                return
            } catch let rpc as RPCError {
                if rpc.code == .cancelled { continue }
                handleTerminalStreamStatus(Self.classify(rpc))
                return
            } catch is ConnectionReplacedError {
                continue
            } catch {
                handleTerminalStreamStatus(.failed(String(describing: error)))
                return
            }
        }
        if !Task.isCancelled {
            connectionStatus = .idle
        }
    }

    private static func classify(_ handshake: HandshakeError) -> StreamStatus {
        if case .upgradeRequired(let message) = handshake {
            return .upgradeRequired(message: message)
        }
        return .failed("The engine sent an invalid handshake reply.")
    }

    private static func classify(_ rpc: RPCError) -> StreamStatus {
        if rpc.code == .unauthenticated || rpc.code == .permissionDenied {
            return .unauthorized
        }
        return .failed(rpc.message.isEmpty ? "The engine closed the connection." : rpc.message)
    }
}
