import GRPCCore

/// Exponential backoff with full jitter for `unavailable` and
/// `resourceExhausted`, which mean the link dropped or the engine is shedding
/// load. Neither is worth telling the user about.
///
/// (GRPCCore has its own `RetryPolicy`, hence the name.)
public struct BackoffPolicy: Sendable, Equatable {
    public var initialDelay: Duration
    public var maximumDelay: Duration
    /// Attempts including the first. `nil` retries until the task is cancelled.
    public var maximumAttempts: Int?

    public init(initialDelay: Duration, maximumDelay: Duration, maximumAttempts: Int?) {
        self.initialDelay = initialDelay
        self.maximumDelay = maximumDelay
        self.maximumAttempts = maximumAttempts
    }

    /// For reads and server-deduplicated writes: keep going until cancelled.
    public static let untilCancelled = BackoffPolicy(
        initialDelay: .milliseconds(500), maximumDelay: .seconds(30), maximumAttempts: nil)
    /// For flows where a person is waiting and should eventually see why, inline.
    public static let interactive = BackoffPolicy(
        initialDelay: .milliseconds(500), maximumDelay: .seconds(5), maximumAttempts: 5)
    /// For calls that must not be repeated.
    public static let never = BackoffPolicy(initialDelay: .zero, maximumDelay: .zero, maximumAttempts: 1)

    /// Uniform in `0 ..< min(maximumDelay, initialDelay * 2^(retry - 1))`.
    func delay(beforeRetry retry: Int, random: Double) -> Duration {
        let exponent = min(max(retry - 1, 0), 20)
        return min(maximumDelay, initialDelay * (1 << exponent)) * random
    }

    static func isTransient(_ error: any Error) -> Bool {
        if error is ConnectionReplacedError { return true }
        guard let code = (error as? RPCError)?.code else { return false }
        return code == .unavailable || code == .resourceExhausted
    }
}

/// A `BackoffPolicy` plus its sources of randomness and time.
struct Retrier: Sendable {
    let policy: BackoffPolicy
    var random: @Sendable () -> Double = { Double.random(in: 0..<1) }
    var sleep: @Sendable (Duration) async throws -> Void = { try await Task.sleep(for: $0) }

    func pause(beforeRetry retry: Int) async throws {
        try await sleep(policy.delay(beforeRetry: retry, random: random()))
    }

    func run<Value: Sendable>(_ operation: @Sendable () async throws -> Value) async throws -> Value {
        var retry = 0
        while true {
            try Task.checkCancellation()
            do {
                return try await operation()
            } catch {
                retry += 1
                let attemptsRemain = policy.maximumAttempts.map { retry < $0 } ?? true
                guard attemptsRemain, BackoffPolicy.isTransient(error) else { throw error }
                try await pause(beforeRetry: retry)
            }
        }
    }
}
