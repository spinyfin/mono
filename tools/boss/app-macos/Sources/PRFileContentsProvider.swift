import Foundation
import os
#if canImport(DiffModel)
import DiffModel

/// Shared owner for callers that omit an explicit surface id. A fresh `UUID()`
/// default would mint a different owner on every call.
private let prFileContentsDefaultOwner = UUID(uuid: (0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0))

/// Failure of one file's contents fetch. The viewer treats this as hunk-only
/// colour or the existing message — never as a dialog.
enum PRFileContentsFailure: Error, Equatable {
    case cancelled
    case skipped
    case exhausted
}

/// In-flight cap and per-request deadline. Uncapped demand on a 30-file
/// snapshot is 30 in-flight (`testNaturalPeakDemandWithHighCap`); production
/// `inFlight` 6 is a throttle below that peak so a jump and a neighbour
/// viewport share the budget. 20s is well above a single blob read. Eight
/// attempts with 200ms doubling, capped at 4s, cover a brief engine restart
/// or rate-limit pause while the file stays near the viewport (~14s of
/// backoff). Live GitHub traffic for cold app/engine start cannot be driven
/// from these unit tests (they mock `send`); reconnect, cold open, scroll
/// and jump are the same provider queue with the production cap.
struct PRFileContentsLimits: Sendable, Equatable {
    var inFlight: Int
    var deadline: Duration
    var maxAttempts: Int
    var backoff: Duration

    static let production = Self(
        inFlight: 6,
        deadline: .seconds(20),
        maxAttempts: 8,
        backoff: .milliseconds(200)
    )
}

struct PRFileContentsStats: Equatable, Sendable {
    var requestCount = 0
    var peakInFlight = 0
    var retryCount = 0
    var timeoutCount = 0
    var exhaustedCount = 0
    var peakQueued = 0
}

/// Asks the engine for the sides a snapshot file still needs, with a bounded
/// in-flight queue, viewport-first order, and silent retries.
final class PRFileContentsProvider: @unchecked Sendable {
    var send: ((PRFileContentsQuery, String) -> String?)?
    var sleep: @Sendable (Duration) async throws -> Void = { try await Task.sleep(for: $0) }
    /// Reload the snapshot once when the engine says it is no longer retained.
    var onNeedsReload: ((String) -> Void)?

    private let limits: PRFileContentsLimits
    private let lock = OSAllocatedUnfairLock(initialState: State())

    init(limits: PRFileContentsLimits = .production) {
        self.limits = limits
    }

    deinit { shutdown() }

    var stats: PRFileContentsStats {
        lock.withLock { $0.stats }
    }

    var pendingCount: Int {
        lock.withLock { $0.waiters.count }
    }

    var inFlightCount: Int {
        lock.withLock { $0.inFlight.count }
    }

    var queuedCount: Int {
        lock.withLock { $0.queued.count }
    }

    var isPaused: Bool {
        lock.withLock { $0.paused }
    }

    func binding(_ snapshot: PRDiffSnapshot, enabled: Bool, owner: UUID = prFileContentsDefaultOwner) -> PRDiffSnapshotContents {
        PRDiffSnapshotContents(snapshot: snapshot, enabled: enabled, owner: owner, provider: self)
    }

    func prefer(_ files: [DiffFileID], in snapshot: PRDiffSnapshot, owner: UUID = prFileContentsDefaultOwner) {
        let key = OwnerKey(owner: owner, snapshot: SnapshotKey(snapshot))
        lock.withLock { state in
            state.near[key] = files
            let near = Set(files)
            var parked: [UUID] = []
            var kept: [UUID] = []
            for id in state.queued {
                guard let waiter = state.waiters[id] else { continue }
                if waiter.ownerKey == key, !near.contains(waiter.file) {
                    parked.append(id)
                } else {
                    kept.append(id)
                }
            }
            state.queued = kept
            for id in parked {
                guard var waiter = state.waiters[id] else { continue }
                waiter.parked = true
                state.waiters[id] = waiter
            }
            let unpark = state.waiters.compactMap { id, waiter -> UUID? in
                waiter.ownerKey == key && waiter.parked && near.contains(waiter.file) ? id : nil
            }
            for id in unpark {
                guard var waiter = state.waiters[id] else { continue }
                waiter.parked = false
                state.waiters[id] = waiter
                if !state.queued.contains(id), !state.inFlight.contains(id) {
                    state.queued.append(id)
                }
            }
            sortQueue(&state)
        }
        pump()
    }

    func contents(for file: DiffFileID, in snapshot: PRDiffSnapshot, owner: UUID = prFileContentsDefaultOwner) async throws -> DiffFileContents {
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
                    id: token, owner: owner, file: file, seq: 0,
                    snapshot: SnapshotKey(snapshot),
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

    /// Drop waiters for one surface, optionally only one snapshot.
    func cancel(owner: UUID, snapshot: PRDiffSnapshot? = nil) {
        let key = snapshot.map { OwnerKey(owner: owner, snapshot: SnapshotKey($0)) }
        let waiters: [Waiter] = lock.withLock { state in
            let ids = state.waiters.values
                .filter { waiter in
                    waiter.owner == owner && (key == nil || waiter.ownerKey == key)
                }
                .map(\.id)
            return ids.compactMap { id in finishWaiterLocked(&state, id) }
        }
        for waiter in waiters {
            waiter.deadline?.cancel()
            waiter.continuation?.resume(throwing: PRFileContentsFailure.cancelled)
        }
        pump()
    }

    /// Park live waiters across a dropped connection so they resume after
    /// reconnect instead of being lost for the open document.
    func pause() {
        lock.withLock { state in
            state.paused = true
            for id in state.inFlight {
                guard var waiter = state.waiters[id] else { continue }
                if let requestID = waiter.requestID {
                    state.byRequestID.removeValue(forKey: requestID)
                    state.retire(requestID)
                }
                waiter.requestID = nil
                waiter.deadline?.cancel()
                waiter.deadline = nil
                state.waiters[id] = waiter
                if !waiter.parked, !state.queued.contains(id) {
                    state.queued.insert(id, at: 0)
                }
            }
            state.inFlight.removeAll()
        }
    }

    func resume() {
        lock.withLock { $0.paused = false }
        pump()
    }

    func disconnect() {
        pause()
    }

    func shutdown() {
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

        init(_ snapshot: PRDiffSnapshot) {
            prUrl = snapshot.prUrl
            baseSha = snapshot.baseSha
            headSha = snapshot.headSha
        }

        init(prUrl: String, baseSha: String, headSha: String) {
            self.prUrl = prUrl
            self.baseSha = baseSha
            self.headSha = headSha
        }
    }

    private struct OwnerKey: Equatable, Hashable {
        var owner: UUID
        var snapshot: SnapshotKey
    }

    private struct Waiter {
        let id: UUID
        let owner: UUID
        let file: DiffFileID
        var seq: UInt64
        let snapshot: SnapshotKey
        let path: String
        let sides: String
        var continuation: CheckedContinuation<DiffFileContents, Error>?
        var attempt = 0
        var requestID: String?
        var cancelled = false
        var parked = false
        var deadline: Task<Void, Never>?

        var ownerKey: OwnerKey { OwnerKey(owner: owner, snapshot: snapshot) }
    }

    private struct State {
        var waiters: [UUID: Waiter] = [:]
        var queued: [UUID] = []
        var inFlight: Set<UUID> = []
        var byRequestID: [String: UUID] = [:]
        var near: [OwnerKey: [DiffFileID]] = [:]
        var nextSeq: UInt64 = 0
        var paused = false
        var reloaded: Set<SnapshotKey> = []
        var retired: [String] = []
        var stats = PRFileContentsStats()

        static let retiredLimit = 256

        mutating func reset() {
            waiters = [:]
            queued = []
            inFlight = []
            byRequestID = [:]
            near = [:]
            paused = false
            reloaded = []
        }

        mutating func retire(_ requestID: String) {
            retired.removeAll { $0 == requestID }
            retired.append(requestID)
            if retired.count > Self.retiredLimit {
                retired.removeFirst(retired.count - Self.retiredLimit)
            }
        }

        mutating func claimRetired(_ requestID: String) -> Bool {
            guard let index = retired.firstIndex(of: requestID) else { return false }
            retired.remove(at: index)
            return true
        }
    }

    private func enqueue(_ waiter: Waiter) {
        lock.withLock { state in
            var waiter = waiter
            waiter.seq = state.nextSeq
            state.nextSeq += 1
            let near = state.near[waiter.ownerKey]
            waiter.parked = near.map { !$0.contains(waiter.file) } ?? false
            state.waiters[waiter.id] = waiter
            if !waiter.parked {
                state.queued.append(waiter.id)
                state.stats.peakQueued = max(state.stats.peakQueued, state.queued.count)
            }
        }
        pump()
    }

    private func cancel(_ id: UUID) {
        let waiter = lock.withLock { state in finishWaiterLocked(&state, id) }
        waiter?.deadline?.cancel()
        waiter?.continuation?.resume(throwing: PRFileContentsFailure.cancelled)
        pump()
    }

    private func finishWaiterLocked(_ state: inout State, _ id: UUID) -> Waiter? {
        guard var waiter = state.waiters[id], !waiter.cancelled else { return nil }
        waiter.cancelled = true
        let continuation = waiter.continuation
        waiter.continuation = nil
        waiter.deadline?.cancel()
        if let requestID = waiter.requestID {
            state.byRequestID.removeValue(forKey: requestID)
            state.retire(requestID)
        }
        state.inFlight.remove(id)
        state.queued.removeAll { $0 == id }
        state.waiters.removeValue(forKey: id)
        var finished = waiter
        finished.continuation = continuation
        return finished
    }

    private func pump() {
        let starting = lock.withLock { state -> [Waiter] in
            guard !state.paused else { return [] }
            sortQueue(&state)
            var starting: [Waiter] = []
            while state.inFlight.count < limits.inFlight {
                guard let id = state.queued.first else { break }
                state.queued.removeFirst()
                guard var waiter = state.waiters[id], !waiter.cancelled, !waiter.parked else { continue }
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
        let waiters = state.waiters
        let near = state.near
        var queued = state.queued
        queued.sort { left, right in
            let leftWaiter = waiters[left]
            let rightWaiter = waiters[right]
            let leftRank = Self.rank(leftWaiter, near: near)
            let rightRank = Self.rank(rightWaiter, near: near)
            if leftRank != rightRank { return leftRank < rightRank }
            return (leftWaiter?.seq ?? 0) < (rightWaiter?.seq ?? 0)
        }
        state.queued = queued
        state.stats.peakQueued = max(state.stats.peakQueued, queued.count)
    }

    private static func rank(_ waiter: Waiter?, near: [OwnerKey: [DiffFileID]]) -> Int {
        guard let waiter else { return Int.max }
        let files = near[waiter.ownerKey] ?? []
        return files.firstIndex(of: waiter.file) ?? (files.isEmpty ? Int.max : Int.max - 1)
    }

    private func isNear(_ waiter: Waiter, state: State) -> Bool {
        guard let files = state.near[waiter.ownerKey] else { return true }
        return files.contains(waiter.file)
    }

    private func send(_ waiter: Waiter) {
        guard let requestID = waiter.requestID else { return }
        let query = PRFileContentsQuery(
            prUrl: waiter.snapshot.prUrl, baseSha: waiter.snapshot.baseSha,
            headSha: waiter.snapshot.headSha, path: waiter.path, sides: waiter.sides
        )
        let sent = send?(query, requestID)
        if sent == nil {
            handleFailure(waiter.id, requestID: requestID, message: "not connected", timedOut: false)
            return
        }
        let deadline = Task { [weak self, limits, sleep] in
            do {
                try await sleep(limits.deadline)
            } catch {
                return
            }
            self?.handleFailure(waiter.id, requestID: requestID, message: "timed out", timedOut: true)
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
        enum Claim {
            case waiter(UUID)
            case retired
            case unknown
        }
        let claim = lock.withLock { state -> Claim in
            if let id = state.byRequestID[requestID] {
                return .waiter(id)
            }
            return state.claimRetired(requestID) ? .retired : .unknown
        }
        switch claim {
        case .unknown:
            return false
        case .retired:
            return true
        case .waiter(let id):
            let current = lock.withLock { $0.waiters[id]?.requestID }
            guard current == requestID else {
                lock.withLock { state in
                    state.byRequestID.removeValue(forKey: requestID)
                    state.retire(requestID)
                }
                return true
            }
            if let contents {
                finish(id, .success(DiffFileContents(old: contents.old?.data, new: contents.new?.data)))
            } else {
                handleFailure(id, requestID: requestID, message: error ?? "unknown", timedOut: false)
            }
            return true
        }
    }

    private func handleFailure(_ id: UUID, requestID: String?, message: String, timedOut: Bool) {
        let outcome: (Waiter, retry: Bool, reloadURL: String?)? = lock.withLock { state in
            guard var waiter = state.waiters[id], !waiter.cancelled else { return nil }
            if let requestID, waiter.requestID != requestID { return nil }
            waiter.deadline?.cancel()
            waiter.deadline = nil
            if let active = waiter.requestID {
                state.byRequestID.removeValue(forKey: active)
                state.retire(active)
            }
            state.inFlight.remove(id)
            waiter.requestID = nil
            if timedOut { state.stats.timeoutCount += 1 }
            let notRetained = Self.isNotRetained(message)
            if notRetained, state.reloaded.insert(waiter.snapshot).inserted {
                state.waiters[id] = waiter
                return (waiter, true, waiter.snapshot.prUrl)
            }
            let retry = !notRetained && Self.isRetryable(message) && waiter.attempt < limits.maxAttempts
            if retry {
                state.waiters[id] = waiter
                return (waiter, true, nil)
            }
            state.stats.exhaustedCount += 1
            let continuation = waiter.continuation
            waiter.continuation = nil
            finishLocked(&state, waiter)
            var finished = waiter
            finished.continuation = continuation
            return (finished, false, nil)
        }
        if let reloadURL = outcome?.reloadURL {
            onNeedsReload?(reloadURL)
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
                if !self.isNear(current, state: state) {
                    current.parked = true
                    state.waiters[waiter.id] = current
                    state.queued.removeAll { $0 == waiter.id }
                    return false
                }
                current.parked = false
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
            finishLocked(&state, waiter)
            return continuation
        }
        switch result {
        case .success(let contents): continuation?.resume(returning: contents)
        case .failure(let error): continuation?.resume(throwing: error)
        }
        pump()
    }

    private func finishLocked(_ state: inout State, _ waiter: Waiter) {
        if let requestID = waiter.requestID {
            state.byRequestID.removeValue(forKey: requestID)
            state.retire(requestID)
        }
        state.inFlight.remove(waiter.id)
        state.queued.removeAll { $0 == waiter.id }
        state.waiters.removeValue(forKey: waiter.id)
    }

    static func isNotRetained(_ message: String) -> Bool {
        message.lowercased().contains("not in a retained")
    }

    /// Rate limits, pauses, timeouts, admission rejections and transport
    /// failures are retried while the file is still wanted. Auth, missing
    /// snapshots and the kill switch are not.
    static func isRetryable(_ message: String) -> Bool {
        let text = message.lowercased()
        if text.contains("pr_file_contents_rpc") { return false }
        if isNotRetained(message) { return false }
        if text.contains("authorization") { return false }
        if text.contains("not found") { return false }
        return text.contains("engine busy, retry")
            || text.contains("paused")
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
    let owner: UUID
    let provider: PRFileContentsProvider

    func prefer(_ files: [DiffFileID]) {
        provider.prefer(files, in: snapshot, owner: owner)
    }

    func cancel() {
        provider.cancel(owner: owner, snapshot: snapshot)
    }

    func contents(for file: DiffFileID, needing _: DiffSides) async throws -> DiffFileContents {
        guard enabled else { throw PRFileContentsFailure.skipped }
        return try await provider.contents(for: file, in: snapshot, owner: owner)
    }
}
#endif
