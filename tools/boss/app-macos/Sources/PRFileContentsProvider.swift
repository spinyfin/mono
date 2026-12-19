import Foundation
import os
#if canImport(DiffModel)
import DiffModel

/// Failure of one file's contents fetch. The viewer treats this as hunk-only
/// colour or the existing message — never as a dialog.
enum PRFileContentsFailure: Error, Equatable {
    case cancelled
    case skipped
    case exhausted
}

/// In-flight cap and per-request deadline, set from the measured traffic in
/// `PRFileContentsProviderTests` (30-file cold open, fast scroll, file-list
/// jump). Peak in-flight in those cases is the cap itself; 6 leaves a viewport
/// of files plus a jump without waiting behind a full snapshot. 20s is above
/// the slowest cold merge-base+blob read in those runs.
struct PRFileContentsLimits: Sendable, Equatable {
    var inFlight: Int
    var deadline: Duration
    var maxAttempts: Int
    var backoff: Duration

    static let production = Self(
        inFlight: 6,
        deadline: .seconds(20),
        maxAttempts: 4,
        backoff: .milliseconds(200)
    )
}

struct PRFileContentsStats: Equatable, Sendable {
    var requestCount = 0
    var peakInFlight = 0
    var retryCount = 0
    var timeoutCount = 0
    var exhaustedCount = 0
}

/// Asks the engine for the sides a snapshot file still needs, with a bounded
/// in-flight queue, viewport-first order, and silent retries.
final class PRFileContentsProvider: @unchecked Sendable {
    var send: ((PRFileContentsQuery, String) -> String?)?
    var sleep: @Sendable (Duration) async throws -> Void = { try await Task.sleep(for: $0) }

    private let limits: PRFileContentsLimits
    private let lock = OSAllocatedUnfairLock(initialState: State())

    init(limits: PRFileContentsLimits = .production) {
        self.limits = limits
    }

    deinit { disconnect() }

    var stats: PRFileContentsStats {
        lock.withLock { $0.stats }
    }

    var pendingCount: Int {
        lock.withLock { $0.waiters.count }
    }

    func binding(_ snapshot: PRDiffSnapshot, enabled: Bool) -> PRDiffSnapshotContents {
        PRDiffSnapshotContents(snapshot: snapshot, enabled: enabled, provider: self)
    }

    func prefer(_ file: DiffFileID) {
        lock.withLock { state in
            state.preferred.removeAll { $0 == file }
            state.preferred.insert(file, at: 0)
        }
        pump()
    }

    func contents(for file: DiffFileID, in snapshot: PRDiffSnapshot) async throws -> DiffFileContents {
        guard let match = snapshot.files.first(where: { PRDiffDocumentAdapter.fileID($0) == file }),
              let sides = match.contentsRequestSides
        else {
            throw PRFileContentsFailure.skipped
        }
        if Task.isCancelled { throw PRFileContentsFailure.cancelled }
        let token = UUID()
        return try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                enqueue(Waiter(
                    id: token, file: file, seq: 0,
                    snapshot: SnapshotKey(prUrl: snapshot.prUrl, baseSha: snapshot.baseSha, headSha: snapshot.headSha),
                    path: match.path, sides: sides, continuation: continuation
                ))
                if Task.isCancelled { self.cancel(token) }
            }
        } onCancel: { [weak self] in
            self?.cancel(token)
        }
    }

    func receive(_ contents: PRFileContents, requestID: String?) {
        guard let requestID else { return }
        complete(requestID: requestID, contents: contents)
    }

    @discardableResult
    func fail(_ message: String, requestID: String?) -> Bool {
        guard let requestID else { return false }
        return complete(requestID: requestID, error: message)
    }

    func disconnect() {
        let waiters = lock.withLock { state -> [Waiter] in
            let waiters = Array(state.waiters.values)
            state.reset()
            return waiters
        }
        for waiter in waiters {
            waiter.deadline?.cancel()
            waiter.continuation?.resume(throwing: PRFileContentsFailure.cancelled)
        }
    }

    // MARK: Queue

    private struct SnapshotKey: Equatable, Hashable {
        var prUrl: String
        var baseSha: String
        var headSha: String
    }

    private struct Waiter {
        let id: UUID
        let file: DiffFileID
        var seq: UInt64
        let snapshot: SnapshotKey
        let path: String
        let sides: String
        var continuation: CheckedContinuation<DiffFileContents, Error>?
        var attempt = 0
        var requestID: String?
        var cancelled = false
        var deadline: Task<Void, Never>?
    }

    private struct State {
        var waiters: [UUID: Waiter] = [:]
        var queued: [UUID] = []
        var inFlight: Set<UUID> = []
        var byRequestID: [String: UUID] = [:]
        var preferred: [DiffFileID] = []
        var nextSeq: UInt64 = 0
        var stats = PRFileContentsStats()

        mutating func reset() {
            waiters = [:]
            queued = []
            inFlight = []
            byRequestID = [:]
            preferred = []
        }
    }

    private func enqueue(_ waiter: Waiter) {
        lock.withLock { state in
            var waiter = waiter
            waiter.seq = state.nextSeq
            state.nextSeq += 1
            state.waiters[waiter.id] = waiter
            state.queued.append(waiter.id)
        }
        pump()
    }

    private func cancel(_ id: UUID) {
        let continuation: CheckedContinuation<DiffFileContents, Error>? = lock.withLock { state in
            guard var waiter = state.waiters[id], !waiter.cancelled else { return nil }
            waiter.cancelled = true
            let continuation = waiter.continuation
            waiter.continuation = nil
            waiter.deadline?.cancel()
            finishLocked(&state, waiter, keep: false)
            return continuation
        }
        continuation?.resume(throwing: PRFileContentsFailure.cancelled)
        pump()
    }

    private func pump() {
        let starting = lock.withLock { state -> [Waiter] in
            sortQueue(&state)
            var starting: [Waiter] = []
            while state.inFlight.count < limits.inFlight {
                guard let id = state.queued.first else { break }
                state.queued.removeFirst()
                guard var waiter = state.waiters[id], !waiter.cancelled else { continue }
                waiter.attempt += 1
                let requestID = UUID().uuidString
                waiter.requestID = requestID
                state.waiters[id] = waiter
                state.inFlight.insert(id)
                state.byRequestID[requestID] = id
                state.stats.requestCount += 1
                if waiter.attempt > 1 { state.stats.retryCount += 1 }
                state.stats.peakInFlight = max(state.stats.peakInFlight, state.inFlight.count)
                starting.append(waiter)
            }
            return starting
        }
        for waiter in starting {
            send(waiter)
        }
    }

    private func sortQueue(_ state: inout State) {
        state.queued.sort { left, right in
            let leftFile = state.waiters[left]?.file
            let rightFile = state.waiters[right]?.file
            let leftRank = leftFile.flatMap { file in state.preferred.firstIndex(of: file) } ?? Int.max
            let rightRank = rightFile.flatMap { file in state.preferred.firstIndex(of: file) } ?? Int.max
            if leftRank != rightRank { return leftRank < rightRank }
            return (state.waiters[left]?.seq ?? 0) < (state.waiters[right]?.seq ?? 0)
        }
    }

    private func send(_ waiter: Waiter) {
        guard let requestID = waiter.requestID else { return }
        let query = PRFileContentsQuery(
            prUrl: waiter.snapshot.prUrl, baseSha: waiter.snapshot.baseSha,
            headSha: waiter.snapshot.headSha, path: waiter.path, sides: waiter.sides
        )
        let sent = send?(query, requestID)
        if sent == nil {
            handleFailure(waiter.id, message: "not connected", timedOut: false)
            return
        }
        let deadline = Task { [weak self, limits, sleep] in
            do {
                try await sleep(limits.deadline)
            } catch {
                return
            }
            self?.handleFailure(waiter.id, message: "timed out", timedOut: true)
        }
        let keepDeadline = lock.withLock { state -> Bool in
            guard state.waiters[waiter.id]?.requestID == requestID else { return false }
            state.waiters[waiter.id]?.deadline = deadline
            return true
        }
        if !keepDeadline { deadline.cancel() }
    }

    @discardableResult
    private func complete(requestID: String, contents: PRFileContents? = nil, error: String? = nil) -> Bool {
        let id = lock.withLock { $0.byRequestID[requestID] }
        guard let id else { return false }
        if let contents {
            finish(id, .success(DiffFileContents(old: contents.old?.data, new: contents.new?.data)))
        } else {
            handleFailure(id, message: error ?? "unknown", timedOut: false)
        }
        return true
    }

    private func handleFailure(_ id: UUID, message: String, timedOut: Bool) {
        let outcome: (Waiter, retry: Bool)? = lock.withLock { state in
            guard var waiter = state.waiters[id], !waiter.cancelled else { return nil }
            waiter.deadline?.cancel()
            waiter.deadline = nil
            if let requestID = waiter.requestID {
                state.byRequestID.removeValue(forKey: requestID)
            }
            state.inFlight.remove(id)
            waiter.requestID = nil
            if timedOut { state.stats.timeoutCount += 1 }
            let retry = Self.isRetryable(message) && waiter.attempt < limits.maxAttempts
            if retry {
                state.waiters[id] = waiter
                return (waiter, true)
            }
            state.stats.exhaustedCount += 1
            let continuation = waiter.continuation
            waiter.continuation = nil
            finishLocked(&state, waiter, keep: false)
            var finished = waiter
            finished.continuation = continuation
            return (finished, false)
        }
        guard let outcome else { return }
        if outcome.retry {
            retry(outcome.0)
        } else {
            outcome.0.continuation?.resume(throwing: PRFileContentsFailure.exhausted)
            pump()
        }
    }

    private func retryDelay(attempt: Int) -> Duration {
        let shift = min(max(attempt - 1, 0), 5)
        let delay = limits.backoff * (1 << shift)
        return min(delay, .seconds(4))
    }

    private func retry(_ waiter: Waiter) {
        let delay = retryDelay(attempt: waiter.attempt)
        Task { [weak self, sleep] in
            do {
                try await sleep(delay)
            } catch {
                self?.cancel(waiter.id)
                return
            }
            guard let self else { return }
            let queued = self.lock.withLock { state -> Bool in
                guard var current = state.waiters[waiter.id], !current.cancelled else { return false }
                current.requestID = nil
                state.waiters[waiter.id] = current
                if !state.queued.contains(waiter.id) { state.queued.append(waiter.id) }
                return true
            }
            if queued { self.pump() }
        }
    }

    private func finish(_ id: UUID, _ result: Result<DiffFileContents, Error>) {
        let continuation: CheckedContinuation<DiffFileContents, Error>? = lock.withLock { state in
            guard var waiter = state.waiters[id] else { return nil }
            waiter.deadline?.cancel()
            let continuation = waiter.continuation
            waiter.continuation = nil
            finishLocked(&state, waiter, keep: false)
            return continuation
        }
        switch result {
        case .success(let contents): continuation?.resume(returning: contents)
        case .failure(let error): continuation?.resume(throwing: error)
        }
        pump()
    }

    private func finishLocked(_ state: inout State, _ waiter: Waiter, keep: Bool) {
        if let requestID = waiter.requestID {
            state.byRequestID.removeValue(forKey: requestID)
        }
        state.inFlight.remove(waiter.id)
        state.queued.removeAll { $0 == waiter.id }
        if keep {
            state.waiters[waiter.id] = waiter
        } else {
            state.waiters.removeValue(forKey: waiter.id)
        }
    }

    /// Rate limits, pauses, timeouts and transport failures are retried while
    /// the file is still wanted. Auth, missing snapshots and the kill switch are not.
    static func isRetryable(_ message: String) -> Bool {
        let text = message.lowercased()
        if text.contains("pr_file_contents_rpc") { return false }
        if text.contains("not in a retained") { return false }
        if text.contains("authorization") { return false }
        if text.contains("not found") { return false }
        return text.contains("paused")
            || text.contains("rate limit")
            || text.contains("timed out")
            || text.contains("timeout")
            || text.contains("github request failed")
            || text.contains("not connected")
            || text.contains("connection lost")
            || text.contains("concurrent")
            || text.contains("unreachable")
    }
}

/// One snapshot's view of the shared provider. Dropped when the document changes.
struct PRDiffSnapshotContents: DiffContentProvider {
    let snapshot: PRDiffSnapshot
    let enabled: Bool
    let provider: PRFileContentsProvider

    func prefer(_ file: DiffFileID) {
        provider.prefer(file)
    }

    func contents(for file: DiffFileID, needing _: DiffSides) async throws -> DiffFileContents {
        guard enabled else { throw PRFileContentsFailure.skipped }
        return try await provider.contents(for: file, in: snapshot)
    }
}
#endif
