import BossClientKit
import BossClientProtocol
import Foundation
import GRPCCore
import Observation
import SwiftUI

/// Owns pairing, the Keychain session, the live engine-status stream, the
/// coordinator chat and the read-only board stream.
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
    private(set) var statusStore: StreamStore<EngineStatusProjection>?
    /// The chat of the current session. It dials nothing until a view shows it.
    private(set) var chat: CoordinatorChatViewModel?
    /// The read-only board stream of the current session. It dials nothing until a work tab shows it.
    private(set) var board: WorkBoardViewModel?
    var connectionStatus: StreamStatus { statusStore?.status ?? .idle }
    var engineStatus: Boss_Client_V1_EngineStatus? {
        connectionStatus == .live ? statusStore?.projection.latest : nil
    }
    /// Products from the last live status frame, preserved across transient
    /// status disconnects so the work board keeps its selection, cards, and
    /// resume cursor. Cleared when pairing/session changes.
    var boardProducts: [Boss_Client_V1_ProductSummary]? {
        statusStore?.projection.lastProducts
    }
    private(set) var loadFailed = false
    @ObservationIgnored private(set) var sessionGeneration = 0
    var deviceName: String

    let identity: ClientIdentity

    @ObservationIgnored private let store: any CredentialsStore
    @ObservationIgnored private let clipboard: () -> String?
    @ObservationIgnored private let redeemHandler: RedeemHandler
    @ObservationIgnored private let runWatch: Bool
    @ObservationIgnored private let watch: StreamStore<EngineStatusProjection>.Subscribe?
    @ObservationIgnored private let chatTransport: (any CoordinatorChatTransport)?
    @ObservationIgnored private let boardTransport: (any BoardTransport)?
    @ObservationIgnored private let productSelectionStore: any ProductSelectionStore
    @ObservationIgnored private var channel: BossChannelManager?
    /// Watches the network path for as long as the session lasts.
    @ObservationIgnored private var pathMonitorTask: Task<Void, Never>?
    /// The latest `run()` of `statusStore`, which ends on a terminal status.
    @ObservationIgnored private var streamTask: Task<Void, Never>?

    init(
        store: any CredentialsStore = KeychainCredentialsStore(),
        identity: ClientIdentity = AppModel.currentIdentity,
        deviceName: String = "iPhone",
        clipboard: @escaping () -> String? = { nil },
        redeem: @escaping RedeemHandler = { link, name, identity in
            try await BossChannelManager.redeem(link, deviceName: name, identity: identity)
        },
        runWatch: Bool = true,
        watch: StreamStore<EngineStatusProjection>.Subscribe? = nil,
        chatTransport: (any CoordinatorChatTransport)? = nil,
        boardTransport: (any BoardTransport)? = nil,
        productSelectionStore: any ProductSelectionStore = UserDefaultsProductSelectionStore()
    ) {
        self.store = store
        self.identity = identity
        self.deviceName = deviceName
        self.clipboard = clipboard
        self.redeemHandler = redeem
        self.runWatch = runWatch
        self.watch = watch
        self.chatTransport = chatTransport
        self.boardTransport = boardTransport
        self.productSelectionStore = productSelectionStore
    }

    /// Bundle version sent in Handshake and RedeemPairingToken.
    static var currentIdentity: ClientIdentity {
        let version = Bundle.main.object(forInfoDictionaryKey: "BossFullVersion") as? String
            ?? Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String
            ?? "0.0.0-dev"
        return ClientIdentity(platform: "ios", version: version)
    }

    func start() {
        guard screen != .session, !pairingInProgress else { return }
        loadFailed = false
        pairingError = nil
        do {
            if let credentials = try store.load() {
                self.credentials = credentials
                screen = .session
                beginSession(with: credentials)
                return
            }
        } catch CredentialsStoreError.corrupted {
            unpair(reason: .corrupted)
            return
        } catch {
            loadFailed = true
            pairingError = "Could not load the saved pairing. Unlock this iPhone and retry."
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
        guard screen == .pairing, !loadFailed, !pairingInProgress else { return }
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
        let generation = sessionGeneration
        pairingInProgress = true
        defer { pairingInProgress = false }
        do {
            let credentials = try await redeemHandler(uri, name, identity)
            guard generation == sessionGeneration, screen == .pairing else { return }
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
        sessionGeneration += 1
        cancelSessionTasks()
        let channel = self.channel
        self.channel = nil
        credentials = nil
        statusStore = nil
        chat?.stop()
        chat = nil
        board?.clearScreenshotCache()
        board?.stop()
        board = nil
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
    /// scene becomes active; the status and chat streams then resume from their
    /// cursors, or start over if an earlier failure ended them.
    func handleScenePhase(_ phase: ScenePhase) {
        guard phase == .active, screen == .session else { return }
        let channel = self.channel
        Task {
            await channel?.disconnect()
            resumeStatusStream()
            chat?.resume()
            board?.resume()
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
        sessionGeneration += 1
        let generation = sessionGeneration
        cancelSessionTasks()
        let channel = BossChannelManager(credentials: credentials, identity: identity)
        self.channel = channel
        let subscribe: StreamStore<EngineStatusProjection>.Subscribe = watch ?? { _, deliver in
            try await channel.call(retry: .never) { client in
                try await Boss_Client_V1_SessionService.Client(wrapping: client)
                    .watchEngineStatus(Boss_Client_V1_WatchEngineStatusRequest()) { response in
                        for try await frame in response.messages {
                            guard await deliver(frame) else { break }
                        }
                    }
            }
        }
        let stream = StreamStore(projection: EngineStatusProjection(), subscribe: subscribe)
        statusStore = stream
        chat?.stop()
        chat = CoordinatorChatViewModel(
            deviceID: credentials.deviceID,
            transport: chatTransport ?? LiveCoordinatorChatTransport(channel: channel))
        board?.clearScreenshotCache()
        board?.stop()
        board = WorkBoardViewModel(
            selectionStore: productSelectionStore,
            transport: boardTransport ?? LiveBoardTransport(channel: channel))
        guard runWatch else { return }
        pathMonitorTask = Task { [weak self] in
            await channel.reconnectOnNetworkPathChanges {
                self?.resumeStatusStream()
                self?.chat?.resume()
                self?.board?.resume()
            }
        }
        run(stream, generation: generation)
    }

    private func run(_ stream: StreamStore<EngineStatusProjection>, generation: Int) {
        // A cancelled task that has not started yet never displaces the new run.
        streamTask?.cancel()
        streamTask = Task { [weak self] in
            await stream.run()
            self?.handleTerminalStreamStatus(stream.status, generation: generation)
        }
    }

    /// Resubscribes at once. `restart()` does nothing after a terminal failure,
    /// so that case needs a new run.
    private func resumeStatusStream() {
        guard runWatch, screen == .session, let stream = statusStore else { return }
        switch stream.status {
        case .failed, .upgradeRequired:
            run(stream, generation: sessionGeneration)
        case .idle, .connecting, .live, .unauthorized:
            stream.restart()
        }
    }

    private func cancelSessionTasks() {
        pathMonitorTask?.cancel()
        pathMonitorTask = nil
        streamTask?.cancel()
        streamTask = nil
    }

    func handleTerminalStreamStatus(_ status: StreamStatus, generation: Int) {
        guard generation == sessionGeneration, screen == .session else { return }
        if case .unauthorized = status { unpair(reason: .revoked) }
    }
}

/// Every status frame is a complete snapshot, so reconnects need no cursor.
struct EngineStatusProjection: StreamProjection {
    var latest: Boss_Client_V1_EngineStatus?
    /// Products reported by the last live status frame, retained across
    /// reconnects so a transient drop does not look like zero products.
    var lastProducts: [Boss_Client_V1_ProductSummary]?
    var resumeCursor: Boss_Client_V1_Cursor? { nil }
    mutating func prepareForSubscription() { latest = nil }
    mutating func apply(_ frame: Boss_Client_V1_EngineStatus) -> StreamFrameOutcome {
        latest = frame
        lastProducts = frame.products
        return .caughtUp
    }
}
