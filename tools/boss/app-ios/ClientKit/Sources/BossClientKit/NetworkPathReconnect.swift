import Dispatch
import Network

/// The parts of a network path whose change can strand an open connection.
struct NetworkPathSnapshot: Equatable, Sendable {
    var isSatisfied: Bool
    var interfaces: [String]
    var gateways: [String]

    init(isSatisfied: Bool, interfaces: [String], gateways: [String] = []) {
        self.isSatisfied = isSatisfied
        self.interfaces = interfaces
        self.gateways = gateways
    }

    init(_ path: NWPath) {
        self.init(
            isSatisfied: path.status == .satisfied,
            interfaces: path.availableInterfaces.map(\.name),
            gateways: path.gateways.map(\.debugDescription))
    }

    /// The system's paths, starting with the current one.
    static func updates() -> AsyncStream<NetworkPathSnapshot> {
        AsyncStream { continuation in
            let monitor = NWPathMonitor()
            monitor.pathUpdateHandler = { continuation.yield(NetworkPathSnapshot($0)) }
            continuation.onTermination = { _ in monitor.cancel() }
            monitor.start(queue: DispatchQueue(label: "BossClientKit.NetworkPath"))
        }
    }
}

extension BossChannelManager {
    /// Until the task is cancelled, drops the connection whenever the network
    /// path changes, for example between Wi-Fi and cellular. A stalled stream
    /// would otherwise go on looking live.
    ///
    /// `restartingStreams` should call `restart()` on every running stream
    /// store, so that one waiting out a backoff delay resubscribes at once.
    public func reconnectOnNetworkPathChanges(
        restartingStreams: @escaping @MainActor @Sendable () -> Void
    ) async {
        await reconnect(onChangesIn: NetworkPathSnapshot.updates(), restartingStreams: restartingStreams)
    }

    func reconnect(
        onChangesIn paths: AsyncStream<NetworkPathSnapshot>,
        restartingStreams: @escaping @MainActor @Sendable () -> Void
    ) async {
        var current: NetworkPathSnapshot?
        for await path in paths {
            defer { current = path }
            // The first path is the one any connection was dialed on.
            guard let current, current != path else { continue }
            disconnect()
            await restartingStreams()
        }
    }
}
