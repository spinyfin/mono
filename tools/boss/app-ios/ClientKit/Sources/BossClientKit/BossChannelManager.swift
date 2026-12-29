import BossClientProtocol
import Foundation
import GRPCCore
import GRPCNIOTransportHTTP2Posix

public typealias BossGRPCClient = GRPCClient<HTTP2ClientTransport.Posix>

/// The wire epoch this client speaks, sent in the handshake and on every call.
enum WireEpoch {
    static let current: UInt32 = 1
    static let metadataKey = "x-boss-wire-epoch"
}

/// Who is connecting, as reported in the handshake and at pairing.
public struct ClientIdentity: Sendable, Equatable {
    public let platform: String
    public let version: String
    public let capabilities: [String]

    public init(platform: String, version: String, capabilities: [String] = []) {
        self.platform = platform
        self.version = version
        self.capabilities = capabilities
    }
}

/// What the engine said about itself in the handshake.
public struct ServerInfo: Sendable, Equatable {
    public let engineVersion: String
    public let capabilities: [String]

    init(_ response: Boss_Client_V1_HandshakeResponse) throws {
        switch response.outcome {
        case .accepted(let accepted) where accepted.wireEpoch == WireEpoch.current:
            engineVersion = accepted.engineVersion
            capabilities = accepted.serverCapabilities
        case .rejected(let rejected):
            throw HandshakeError.upgradeRequired(message: rejected.upgradeMessage)
        case .accepted, nil:
            // A reply that does not say yes is never treated as yes.
            throw HandshakeError.invalidResponse
        }
    }
}

public enum HandshakeError: Error, Equatable, Sendable {
    /// The engine does not speak this client's wire epoch.
    case upgradeRequired(message: String)
    case invalidResponse
}

/// The connection was closed by `disconnect()` while this call was using it.
public struct ConnectionReplacedError: Error {}

/// Owns the pinned-TLS connection to a paired engine.
///
/// The connection is dialed on first use and handshaken before any call. Call
/// `disconnect()` when the app returns to the foreground: the next call dials
/// afresh, and stream stores resume from their cursors. Run
/// `reconnectOnNetworkPathChanges(restartingStreams:)` to do the same whenever
/// the network path changes.
public actor BossChannelManager {
    public nonisolated let credentials: EngineCredentials
    private let identity: ClientIdentity

    private struct Connection {
        let client: BossGRPCClient
        let runner: Task<Void, Never>
        var serverInfo: ServerInfo?
    }

    private var connection: Connection?
    private var generation = 0
    private var serverInfoObservers: [UUID: AsyncStream<ServerInfo>.Continuation] = [:]

    public init(credentials: EngineCredentials, identity: ClientIdentity) {
        self.credentials = credentials
        self.identity = identity
    }

    deinit {
        connection?.runner.cancel()
        for continuation in serverInfoObservers.values {
            continuation.finish()
        }
    }

    /// The last successful handshake on the current connection.
    public var serverInfo: ServerInfo? { connection?.serverInfo }

    /// Completes a handshake on the current connection if needed and returns
    /// the engine's reported `ServerInfo`.
    public func ensureServerInfo() async throws -> ServerInfo {
        _ = try await handshakenClient()
        guard let info = connection?.serverInfo else {
            throw HandshakeError.invalidResponse
        }
        return info
    }

    /// Yields each accepted handshake's `ServerInfo` so capability-gated
    /// streams can resubscribe when an engine restarts with changed flags.
    public func serverInfoUpdates() -> AsyncStream<ServerInfo> {
        let id = UUID()
        let current = connection?.serverInfo
        return AsyncStream { continuation in
            serverInfoObservers[id] = continuation
            if let current {
                continuation.yield(current)
            }
            continuation.onTermination = { [weak self] _ in
                Task { await self?.removeServerInfoObserver(id) }
            }
        }
    }

    private func removeServerInfoObserver(_ id: UUID) {
        serverInfoObservers.removeValue(forKey: id)
    }

    private func broadcastServerInfo(_ info: ServerInfo) {
        for continuation in serverInfoObservers.values {
            continuation.yield(info)
        }
    }

    /// Runs a unary RPC, retrying `unavailable` and `resourceExhausted`.
    ///
    /// Retrying is safe for reads and for writes the engine deduplicates
    /// (`SendMessage` and `UploadChatImage`, by their client ids). Pass
    /// `.never` for anything else. There is no default, so that every call site
    /// states whether it may be repeated.
    public func call<Value: Sendable>(
        retry: BackoffPolicy,
        _ body: @escaping @Sendable (BossGRPCClient) async throws -> Value
    ) async throws -> Value {
        try await Retrier(policy: retry).run {
            try await self.withClient(body)
        }
    }

    /// One attempt against the handshaken client.
    func withClient<Value: Sendable>(
        _ body: @Sendable (BossGRPCClient) async throws -> Value
    ) async throws -> Value {
        let generation = self.generation
        do {
            return try await body(try await handshakenClient())
        } catch {
            if generation != self.generation { throw ConnectionReplacedError() }
            // The engine may have restarted, so handshake again before the next call.
            if (error as? RPCError)?.code == .unavailable { connection?.serverInfo = nil }
            throw error
        }
    }

    /// Closes the connection, abruptly ending calls and streams that use it.
    public func disconnect() {
        generation += 1
        connection?.client.beginGracefulShutdown()
        connection?.runner.cancel()
        connection = nil
    }

    private func handshakenClient() async throws -> BossGRPCClient {
        let generation = self.generation
        let current: Connection
        if let connection {
            current = connection
        } else {
            current = try makeConnection()
            connection = current
        }
        if current.serverInfo == nil {
            let response = try await Self.handshake(current.client, identity: identity)
            guard generation == self.generation else { throw ConnectionReplacedError() }
            let info = try ServerInfo(response)
            connection?.serverInfo = info
            broadcastServerInfo(info)
        }
        return current.client
    }

    private func makeConnection() throws -> Connection {
        let client = GRPCClient(
            transport: try Self.makeTransport(
                endpoint: credentials.endpoint, pinnedCA: credentials.caCertificateDER),
            interceptors: [MetadataInterceptor(bearerToken: credentials.bearerToken)]
        )
        // Connection failures surface on the calls that needed the connection.
        let runner = Task { _ = try? await client.runConnections() }
        return Connection(client: client, runner: runner, serverInfo: nil)
    }

    private static func handshake(
        _ client: BossGRPCClient, identity: ClientIdentity
    ) async throws -> Boss_Client_V1_HandshakeResponse {
        var request = Boss_Client_V1_HandshakeRequest()
        request.minWireEpoch = WireEpoch.current
        request.maxWireEpoch = WireEpoch.current
        request.clientPlatform = identity.platform
        request.clientVersion = identity.version
        request.clientCapabilities = identity.capabilities
        return try await Boss_Client_V1_SessionService.Client(wrapping: client).handshake(request)
    }

    /// TLS to `endpoint`, trusting only `pinnedCA` when there is one. The
    /// certificate must always name the host or IP address being dialed.
    static func makeTransport(endpoint: EngineEndpoint, pinnedCA: Data?) throws -> HTTP2ClientTransport.Posix {
        let security = HTTP2ClientTransport.Posix.TransportSecurity.tls { tls in
            tls.serverCertificateVerification = .fullVerification
            tls.trustRoots = pinnedCA.map { .certificates([.bytes(Array($0), format: .der)]) } ?? .systemDefault
        }
        return switch endpoint.addressFamily {
        case .ipv4:
            try HTTP2ClientTransport.Posix(
                target: .ipv4(address: endpoint.host, port: endpoint.port), transportSecurity: security)
        case .ipv6:
            try HTTP2ClientTransport.Posix(
                target: .ipv6(address: endpoint.host, port: endpoint.port), transportSecurity: security)
        case .name:
            try HTTP2ClientTransport.Posix(
                target: .dns(host: endpoint.host, port: endpoint.port), transportSecurity: security)
        }
    }
}

// MARK: - Pairing

extension BossChannelManager {
    /// Exchanges a pairing link's invite for this device's credentials. The
    /// caller saves them in a `CredentialsStore`.
    public static func redeem(
        _ link: PairingURI, deviceName: String, identity: ClientIdentity
    ) async throws -> EngineCredentials {
        var request = Boss_Client_V1_RedeemPairingTokenRequest()
        request.pairingToken = link.invite
        request.deviceName = deviceName
        request.clientPlatform = identity.platform
        request.clientVersion = identity.version
        return try await Retrier(policy: .interactive).run { [request] in
            let transport = try makeTransport(endpoint: link.endpoint, pinnedCA: link.caCertificateDER)
            return try await withGRPCClient(
                transport: transport, interceptors: [MetadataInterceptor(bearerToken: nil)]
            ) { client in
                let response = try await Boss_Client_V1_SessionService.Client(wrapping: client)
                    .redeemPairingToken(request)
                guard !response.deviceID.isEmpty, !response.bearerToken.isEmpty else {
                    throw HandshakeError.invalidResponse
                }
                return EngineCredentials(
                    endpoint: link.endpoint,
                    caCertificateDER: link.caCertificateDER,
                    deviceID: response.deviceID,
                    bearerToken: response.bearerToken,
                    engineName: link.engineName
                )
            }
        }
    }
}

/// Adds the wire epoch and, once paired, the bearer token to every call.
struct MetadataInterceptor: ClientInterceptor {
    let bearerToken: String?

    func intercept<Input: Sendable, Output: Sendable>(
        request: StreamingClientRequest<Input>,
        context: ClientContext,
        next: (StreamingClientRequest<Input>, ClientContext) async throws -> StreamingClientResponse<Output>
    ) async throws -> StreamingClientResponse<Output> {
        var request = request
        request.metadata.replaceOrAddString(String(WireEpoch.current), forKey: WireEpoch.metadataKey)
        if let bearerToken {
            request.metadata.replaceOrAddString("Bearer \(bearerToken)", forKey: "authorization")
        }
        return try await next(request, context)
    }
}
