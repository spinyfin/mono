import BossClientProtocol
import GRPCCore
import Observation

/// What a projection did with one frame.
public enum StreamFrameOutcome: Equatable, Sendable {
    case applied
    /// Everything up to the server's watermark has been delivered.
    case caughtUp
    case ignored
    /// The frame does not fit what the client holds: subscribe again from
    /// `resumeCursor`.
    case reopen
}

/// Client state built from a resumable snapshot-and-delta stream.
public protocol StreamProjection: Sendable {
    associatedtype Frame: Sendable

    /// Where the next subscription resumes; `nil` asks for a fresh snapshot.
    var resumeCursor: Boss_Client_V1_Cursor? { get }
    mutating func prepareForSubscription()
    mutating func apply(_ frame: Frame) -> StreamFrameOutcome
}

public enum StreamStatus: Equatable, Sendable {
    case idle
    /// Connecting or reconnecting. Disconnects and throttling stay here.
    case connecting
    case live
    /// The engine refused the device token: pair again.
    case unauthorized
    case upgradeRequired(message: String)
    /// A failure that retrying cannot fix. Show it inline, never as an alert.
    case failed(String)
}

/// Keeps a projection current, resubscribing from its cursor after any drop.
///
/// Drive it with `run()` for as long as the view is on screen, and call
/// `restart()` to resubscribe at once, for example after the channel manager
/// has been disconnected. Only the newest `run()` drives the store.
@MainActor
@Observable
public final class StreamStore<Projection: StreamProjection> {
    /// Hands a frame to the store; `false` means stop reading this subscription.
    public typealias Deliver = @Sendable (Projection.Frame) async -> Bool
    public typealias Subscribe = @Sendable (Boss_Client_V1_Cursor?, @escaping Deliver) async throws -> Void

    public private(set) var projection: Projection
    public private(set) var status: StreamStatus = .idle

    /// `Subscribe` for a request that needs more of the held state than the cursor.
    typealias SubscribeHolding = @Sendable (Projection, @escaping Deliver) async throws -> Void

    @ObservationIgnored private let subscribe: SubscribeHolding
    @ObservationIgnored private let retrier: Retrier
    /// Which `run()` call owns the store; older ones must not write state.
    @ObservationIgnored private var runGeneration = 0
    @ObservationIgnored private var attempt: Task<AttemptEnd, Never>?
    @ObservationIgnored private var restartRequested = false
    /// Drops since the stream last caught up.
    @ObservationIgnored private var drops = 0
    /// Reopens since a live frame last applied.
    @ObservationIgnored private var reopens = 0
    @ObservationIgnored private var reopenRequested = false
    @ObservationIgnored private var isCaughtUp = false

    private enum AttemptEnd: Sendable {
        case disconnected
        case reopen
        case replaced
        case stopped(StreamStatus)
    }

    // The closure is not the last parameter, so a trailing closure always means `Subscribe`.
    init(retrier: Retrier, subscribeHolding: @escaping SubscribeHolding, projection: Projection) {
        self.projection = projection
        self.retrier = retrier
        self.subscribe = subscribeHolding
    }

    convenience init(projection: Projection, retrier: Retrier, subscribe: @escaping Subscribe) {
        self.init(
            retrier: retrier,
            subscribeHolding: { held, deliver in try await subscribe(held.resumeCursor, deliver) },
            projection: projection)
    }

    /// Creates a stream using the standard reconnect backoff.
    public convenience init(projection: Projection, subscribe: @escaping Subscribe) {
        self.init(projection: projection, retrier: Retrier(policy: .untilCancelled), subscribe: subscribe)
    }

    /// Subscribes until the task is cancelled, or until a failure retrying
    /// cannot fix (`unauthorized`, `upgradeRequired`, `failed`). Call it again
    /// to try again.
    ///
    /// A call supersedes any earlier one, which returns without touching the
    /// store again, so a view may cancel one `run()` and start the next at once.
    public func run() async {
        // A call that is already cancelled must not displace a live one.
        guard !Task.isCancelled else { return }
        runGeneration += 1
        let generation = runGeneration
        drops = 0
        reopens = 0
        status = .connecting
        var backoffStep = 0
        while !Task.isCancelled {
            restartRequested = false
            // Left over only when this call supersedes another. Attempts share
            // the projection, so the new one starts after the old one ends.
            let previous = self.attempt
            previous?.cancel()
            let attempt = Task { [backoffStep] in
                _ = await previous?.value
                return await self.subscribeOnce(backoffStep: backoffStep)
            }
            self.attempt = attempt
            let end = await withTaskCancellationHandler {
                await attempt.value
            } onCancel: {
                attempt.cancel()
            }
            guard generation == runGeneration else { return }
            self.attempt = nil
            if Task.isCancelled { break }
            if restartRequested {
                drops = 0
                backoffStep = 0
            } else {
                switch end {
                case .disconnected:
                    drops += 1
                    backoffStep = drops
                case .reopen:
                    // The first reopen is immediate; repeats back off.
                    reopens += 1
                    backoffStep = reopens - 1
                case .replaced:
                    backoffStep = 0
                case .stopped(let final):
                    status = final
                    return
                }
            }
            status = .connecting
        }
        status = .idle
    }

    /// Drops the current subscription and resumes immediately.
    public func restart() {
        guard let attempt else { return }
        restartRequested = true
        attempt.cancel()
    }

    private func subscribeOnce(backoffStep: Int) async -> AttemptEnd {
        reopenRequested = false
        isCaughtUp = false
        do {
            if backoffStep > 0 {
                try await retrier.pause(beforeRetry: backoffStep)
            }
            try Task.checkCancellation()
            projection.prepareForSubscription()
            try await subscribe(projection) { frame in
                await self.receive(frame)
            }
            return reopenRequested ? .reopen : .disconnected
        } catch {
            return reopenRequested ? .reopen : Self.classify(error)
        }
    }

    private func receive(_ frame: Projection.Frame) -> Bool {
        guard !Task.isCancelled else { return false }
        switch projection.apply(frame) {
        case .applied:
            if isCaughtUp { reopens = 0 }
        case .caughtUp:
            isCaughtUp = true
            drops = 0
            status = .live
        case .ignored:
            break
        case .reopen:
            reopenRequested = true
            return false
        }
        return true
    }

    private static func classify(_ error: any Error) -> AttemptEnd {
        switch error {
        case is ConnectionReplacedError:
            return .replaced
        case let handshake as HandshakeError:
            if case .upgradeRequired(let message) = handshake {
                return .stopped(.upgradeRequired(message: message))
            }
            return .stopped(.failed("The engine sent an invalid handshake reply."))
        case let rpc as RPCError:
            if rpc.code == .unauthenticated || rpc.code == .permissionDenied {
                return .stopped(.unauthorized)
            }
            // A server shutting down may cancel its streams.
            if BackoffPolicy.isTransient(rpc) || rpc.code == .cancelled {
                return .disconnected
            }
            return .stopped(.failed(rpc.message))
        case is CancellationError:
            return .disconnected
        default:
            return .stopped(.failed(String(describing: error)))
        }
    }
}
