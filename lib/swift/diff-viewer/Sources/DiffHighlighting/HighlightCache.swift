import CryptoKit
import DiffModel
import Foundation

/// A single-flight, byte-bounded LRU of immutable results. Source text and parse
/// trees are never retained in the completed cache. Cancelling one subscriber
/// leaves shared work alive; cancelling the last subscriber stops it.
actor HighlightCache {
    typealias Operation = @Sendable (Data, HighlightLanguage, _ includingContext: Bool) async throws -> FileSyntaxHighlights

    private struct Key: Hashable, Sendable {
        let digest: SHA256.Digest
        let language: HighlightLanguage
        let includingContext: Bool
    }
    private struct Entry {
        let value: FileSyntaxHighlights
        var used: UInt64
    }
    private struct Flight {
        let generation: UUID
        let task: Task<Void, Never>
        var waiters: [UUID: CheckedContinuation<FileSyntaxHighlights, Error>]
    }

    let byteLimit: Int
    private let operation: Operation
    private var entries: [Key: Entry] = [:]
    private var flights: [Key: Flight] = [:]
    private var clock: UInt64 = 0
    private(set) var byteCount = 0
    var entryCount: Int { entries.count }
    var waiterCount: Int { flights.values.reduce(0) { $0 + $1.waiters.count } }

    init(byteLimit: Int, operation: @escaping Operation) {
        precondition(byteLimit >= 0)
        self.byteLimit = byteLimit
        self.operation = operation
    }

    /// A result with context also answers a request without it, never the reverse.
    func highlights(_ contents: Data, language: HighlightLanguage,
                    includingContext: Bool) async throws -> FileSyntaxHighlights {
        try Task.checkCancellation()
        let digest = SHA256.hash(data: contents)
        let key = Key(digest: digest, language: language, includingContext: includingContext)
        clock &+= 1
        let full = Key(digest: digest, language: language, includingContext: true)
        for candidate in [full, key] {
            guard var entry = entries[candidate] else { continue }
            entry.used = clock
            entries[candidate] = entry
            return entry.value
        }
        let waiter = UUID()
        return try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                guard !Task.isCancelled else {
                    continuation.resume(throwing: CancellationError())
                    return
                }
                if flights[key] != nil {
                    flights[key]?.waiters[waiter] = continuation
                    return
                }
                let generation = UUID()
                let task = Task.detached { [operation] in
                    let result: Result<FileSyntaxHighlights, Error>
                    do {
                        try Task.checkCancellation()
                        let value = try await operation(contents, language, includingContext)
                        try Task.checkCancellation()
                        result = .success(value)
                    } catch {
                        result = .failure(error)
                    }
                    await self.finish(key, generation: generation, result: result)
                }
                flights[key] = Flight(generation: generation, task: task, waiters: [waiter: continuation])
            }
        } onCancel: {
            Task { await self.cancel(key, waiter: waiter) }
        }
    }

    private func cancel(_ key: Key, waiter: UUID) {
        guard let continuation = flights[key]?.waiters.removeValue(forKey: waiter) else { return }
        continuation.resume(throwing: CancellationError())
        if flights[key]?.waiters.isEmpty == true {
            flights.removeValue(forKey: key)?.task.cancel()
        }
    }

    private func finish(_ key: Key, generation: UUID, result: Result<FileSyntaxHighlights, Error>) {
        guard flights[key]?.generation == generation, let flight = flights.removeValue(forKey: key) else { return }
        if case let .success(value) = result, value.cacheByteCost <= byteLimit {
            // The result with context replaces the one without it.
            if key.includingContext {
                let plain = Key(digest: key.digest, language: key.language, includingContext: false)
                if let removed = entries.removeValue(forKey: plain) { byteCount -= removed.value.cacheByteCost }
            }
            while byteCount > byteLimit - value.cacheByteCost,
                  let oldest = entries.min(by: { $0.value.used < $1.value.used })?.key {
                if let removed = entries.removeValue(forKey: oldest) { byteCount -= removed.value.cacheByteCost }
            }
            clock &+= 1
            entries[key] = Entry(value: value, used: clock)
            byteCount += value.cacheByteCost
        }
        for continuation in flight.waiters.values { continuation.resume(with: result) }
    }
}
