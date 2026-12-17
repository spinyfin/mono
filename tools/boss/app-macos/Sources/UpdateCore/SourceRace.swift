import Foundation
import os.log

private let raceLog = Logger(subsystem: "dev.spinyfin.bossmacapp", category: "updater")

// MARK: - Source race types

/// A candidate source that must be dropped for the remainder of the current
/// download attempt (HTTP 403/404/410/416, wrong size, wrong range, or validator mismatch).
struct DroppedSource: Equatable, Sendable {
    let source: UpdateSource
    let reason: String
    let status: Int?
}

/// Result of probing a single source for one sample range during a dual-source race.
struct SourceProbeResult: Sendable {
    enum Outcome: Sendable {
        /// Delivered the entire requested sample cleanly.
        case complete
        /// Delivered some valid bytes before the race ended (cancelled after timeout
        /// or sibling win, or transient drop mid-body).
        case partial(error: (any Error)?)
        /// Returned 403, 404, wrong size, wrong range, or validator mismatch — drop
        /// this source for this attempt.
        case dropSource(reason: String, status: Int?)
        /// Failed before delivering any valid bytes with a retryable/transient error.
        case failed(any Error)
        /// Cancelled before delivering any valid bytes (lost race or race timed out).
        case cancelled

        var logLabel: String {
            switch self {
            case .complete:
                return "complete"
            case .partial(let error):
                return error == nil ? "partial" : "partial-error"
            case .dropSource(let reason, _):
                return "dropped:\(reason)"
            case .failed(let error):
                return "error:\(error.localizedDescription)"
            case .cancelled:
                return "cancelled"
            }
        }
    }

    let source: ReleaseSourceAsset
    let outcome: Outcome
    let data: Data
    let etag: String?
    let lastModified: String?
}

/// Outcome of racing two or more sources over the same sample byte range.
struct SourceRaceOutcome: Sendable {
    /// Winning probe (guaranteed `winner.data.count > 0`), or `nil` when no source
    /// delivered valid bytes.
    let winner: SourceProbeResult?
    let reason: String
    let droppedSources: [DroppedSource]
    let probes: [SourceProbeResult]
    let durationMs: Int
    /// True when the race timer expired with zero bytes received and no remaining
    /// source answered with a non-stall error (counted as a stall by the caller).
    let timedOutWithNoBytes: Bool
    /// Representative failure when `winner == nil`.
    let lastError: (any Error)?
}

// MARK: - Sample race coordinator

/// Races a short ranged sample (default 4 MiB, or what remains if less) across all
/// usable sources starting at `offset`.
///
/// - First source to deliver all `sampleSize` bytes wins immediately; losing probes
///   are cancelled and their sessions invalidated.
/// - After `raceTimeout` (default 10 s), all probes are cancelled and whichever
///   received more valid bytes wins.
/// - Sources returning 404, 403, wrong size, wrong range, or a changed validator are
///   flagged in `droppedSources` so the caller removes them for this attempt.
enum SourceRace {
    /// Default race sample size (4 MiB).
    static let defaultSampleSize = 4 * 1024 * 1024
    /// Default race time limit (10 seconds).
    static let defaultRaceTimeout: TimeInterval = 10

    /// Validate response headers for a ranged sample `[offset, offset + sampleSize - 1]`.
    enum SampleResponseDecision: Equatable, Sendable {
        case allowRange
        case allowFullBodyFromStart
        case dropSource(reason: String, status: Int?)
        case retryable(status: Int)
    }

    static func validateResponse(
        _ info: RangeResponseInfo,
        offset: Int,
        sampleSize: Int,
        expectedSize: Int,
        storedETag: String?,
        storedLastModified: String?
    ) -> SampleResponseDecision {
        let expectedEnd = offset + sampleSize - 1
        switch info.status {
        case 206:
            guard let range = RangeResponseRules.parseContentRange(info.contentRange) else {
                return .dropSource(reason: "206 without a usable Content-Range", status: 206)
            }
            guard range.start == offset else {
                return .dropSource(
                    reason: "server returned range start \(range.start), expected \(offset)",
                    status: 206)
            }
            guard range.end == expectedEnd else {
                return .dropSource(
                    reason: "server returned range end \(range.end), expected \(expectedEnd)",
                    status: 206)
            }
            if let total = range.total, expectedSize > 0, total != expectedSize {
                return .dropSource(
                    reason: "artifact is \(total) bytes, expected \(expectedSize)",
                    status: 206)
            }
            if offset > 0 {
                if let storedETag {
                    guard info.etag == storedETag else {
                        return .dropSource(reason: "ETag changed", status: 206)
                    }
                } else if let storedLastModified {
                    guard info.lastModified == storedLastModified else {
                        return .dropSource(reason: "Last-Modified changed", status: 206)
                    }
                }
            }
            return .allowRange

        case 200:
            if expectedSize > 0, let length = info.contentLength, length != expectedSize {
                return .dropSource(
                    reason: "artifact is \(length) bytes, expected \(expectedSize)",
                    status: 200)
            }
            guard offset == 0 else {
                return .dropSource(
                    reason: "server returned 200 instead of 206 at offset \(offset)",
                    status: 200)
            }
            return .allowFullBodyFromStart

        default:
            if AssetDownloadError.isRetryableStatus(info.status) {
                return .retryable(status: info.status)
            }
            return .dropSource(reason: "HTTP \(info.status)", status: info.status)
        }
    }

    static func run(
        candidates: [ReleaseSourceAsset],
        offset: Int,
        expectedSize: Int,
        sampleSize: Int = defaultSampleSize,
        raceTimeout: TimeInterval = defaultRaceTimeout,
        validators: [UpdateSource: PartialDownloadStore.SourceValidators] = [:],
        log: UpdateLog? = nil,
        attemptID: String? = nil,
        fromVersion: VersionTuple? = nil,
        toVersion: VersionTuple? = nil,
        onBytes: @escaping @Sendable (_ totalBytesOnDisk: Int) -> Void = { _ in }
    ) async throws -> SourceRaceOutcome {
        try Task.checkCancellation()
        let remaining = expectedSize > 0 ? max(expectedSize - offset, 0) : sampleSize
        let targetSample = max(min(sampleSize, remaining), 1)
        let startedAt = ProcessInfo.processInfo.systemUptime
        let progressTracker = MonotonicProbeProgress(offset: offset, onBytes: onBytes)

        enum RaceEvent: Sendable {
            case probe(SourceProbeResult)
            case timedOut
            case timerCancelled
        }

        let (finished, completeWinner, timedOut) = await withTaskGroup(
            of: RaceEvent.self,
            returning: ([UpdateSource: SourceProbeResult], SourceProbeResult?, Bool).self
        ) { group in
            for candidate in candidates {
                let sourceValidators = validators[candidate.source]
                group.addTask {
                    let result = await SampleProbe.run(
                        candidate: candidate,
                        offset: offset,
                        sampleSize: targetSample,
                        expectedSize: expectedSize,
                        raceTimeout: raceTimeout,
                        validators: sourceValidators,
                        onBytes: { bytes in progressTracker.report(probeBytes: bytes) }
                    )
                    return .probe(result)
                }
            }
            group.addTask {
                do {
                    try await Task.sleep(for: .seconds(raceTimeout))
                    return .timedOut
                } catch {
                    return .timerCancelled
                }
            }

            var collected: [UpdateSource: SourceProbeResult] = [:]
            var firstComplete: SourceProbeResult?
            var hitTimeout = false

            while let event = await group.next() {
                switch event {
                case .probe(let result):
                    collected[result.source.source] = result
                    if case .complete = result.outcome, firstComplete == nil {
                        firstComplete = result
                        group.cancelAll()
                    } else if collected.count == candidates.count {
                        group.cancelAll()
                    }
                case .timedOut:
                    hitTimeout = true
                    group.cancelAll()
                case .timerCancelled:
                    break
                }
            }

            return (collected, firstComplete, hitTimeout)
        }

        try Task.checkCancellation()

        let durationMs = Int(((ProcessInfo.processInfo.systemUptime - startedAt) * 1000).rounded())
        let orderedProbes = candidates.compactMap { finished[$0.source] }

        var dropped: [DroppedSource] = []
        for probe in orderedProbes {
            if case .dropSource(let reason, let status) = probe.outcome {
                dropped.append(DroppedSource(source: probe.source.source, reason: reason, status: status))
            }
        }

        let winner: SourceProbeResult?
        let reason: String
        var timedOutWithNoBytes = false
        var lastError: (any Error)?

        if let completeWinner {
            winner = completeWinner
            reason = "sample-complete"
        } else {
            // Pick the non-dropped probe that delivered the most valid bytes.
            // `max(by: <)` keeps the earlier element on an exact tie, which
            // preserves candidate order (R2 before GitHub).
            let bestPartial = orderedProbes
                .filter { probe in
                    if case .dropSource = probe.outcome { return false }
                    return !probe.data.isEmpty
                }
                .max { lhs, rhs in
                    lhs.data.count < rhs.data.count
                }
            if let bestPartial {
                winner = bestPartial
                reason = timedOut ? "timeout-more-bytes" : "partial-progress"
            } else {
                winner = nil
                if dropped.count == candidates.count {
                    reason = "all-dropped"
                    if let firstDrop = dropped.first {
                        lastError = firstDrop.status.map { AssetDownloadError.httpStatus($0) }
                            ?? AssetDownloadError.unstableArtifact(firstDrop.reason)
                    }
                } else if timedOut {
                    reason = "timeout-no-bytes"
                    let anyNonStallError = orderedProbes.contains { probe in
                        if case .failed(let error) = probe.outcome {
                            return !AssetDownloadError.isStall(error)
                        }
                        return false
                    }
                    timedOutWithNoBytes = !anyNonStallError
                    lastError = AssetDownloadError.noDataReceived(seconds: Int(raceTimeout.rounded()))
                } else {
                    reason = "all-failed"
                    for probe in orderedProbes {
                        if case .failed(let error) = probe.outcome {
                            lastError = error
                            break
                        }
                    }
                }
            }
        }

        var detail: [String: String] = [
            "offset": String(offset),
            "sampleBytes": String(targetSample),
            "winner": winner?.source.source.rawValue ?? "none",
            "reason": reason,
            "durationMs": String(durationMs),
        ]
        for probe in orderedProbes {
            let prefix = probe.source.source.rawValue
            detail["\(prefix)Bytes"] = String(probe.data.count)
            detail["\(prefix)Outcome"] = probe.outcome.logLabel
        }
        if !dropped.isEmpty {
            detail["dropped"] = dropped.map(\.source.rawValue).joined(separator: ",")
        }

        let summary = orderedProbes
            .map { "\($0.source.source.rawValue)=\($0.data.count)B(\($0.outcome.logLabel))" }
            .joined(separator: " ")
        raceLog.info(
            "update download race: offset=\(offset, privacy: .public) sample=\(targetSample, privacy: .public)B winner=\(winner?.source.source.rawValue ?? "none", privacy: .public) reason=\(reason, privacy: .public) durationMs=\(durationMs, privacy: .public) \(summary, privacy: .public)"
        )
        log?.record(
            stage: "download",
            event: "race",
            level: winner == nil ? "warning" : "info",
            attempt: attemptID,
            from: fromVersion,
            to: toVersion,
            detail: detail
        )

        return SourceRaceOutcome(
            winner: winner,
            reason: reason,
            droppedSources: dropped,
            probes: orderedProbes,
            durationMs: durationMs,
            timedOutWithNoBytes: timedOutWithNoBytes,
            lastError: lastError
        )
    }
}

// MARK: - Monotonic race progress

private final class MonotonicProbeProgress: @unchecked Sendable {
    private let offset: Int
    private let onBytes: @Sendable (Int) -> Void
    private let lock = NSLock()
    private var maxBytes = 0

    init(offset: Int, onBytes: @escaping @Sendable (Int) -> Void) {
        self.offset = offset
        self.onBytes = onBytes
    }

    func report(probeBytes: Int) {
        lock.lock()
        guard probeBytes > maxBytes else {
            lock.unlock()
            return
        }
        maxBytes = probeBytes
        let total = offset + maxBytes
        lock.unlock()
        onBytes(total)
    }
}

// MARK: - Single-source sample probe

private enum SampleProbe {
    static func run(
        candidate: ReleaseSourceAsset,
        offset: Int,
        sampleSize: Int,
        expectedSize: Int,
        raceTimeout: TimeInterval,
        validators: PartialDownloadStore.SourceValidators?,
        onBytes: @escaping @Sendable (_ receivedBytes: Int) -> Void
    ) async -> SourceProbeResult {
        var request = URLRequest(url: candidate.assetURL)
        request.cachePolicy = .reloadIgnoringLocalCacheData
        request.setValue("identity", forHTTPHeaderField: "Accept-Encoding")
        let rangeEnd = offset + sampleSize - 1
        request.setValue("bytes=\(offset)-\(rangeEnd)", forHTTPHeaderField: "Range")
        if offset > 0, let validators,
           let ifRange = RangeResponseRules.ifRangeValidator(
               etag: validators.etag,
               lastModified: validators.lastModified
           )
        {
            request.setValue(ifRange, forHTTPHeaderField: "If-Range")
        }

        let delegate = SampleProbeDelegate(
            candidate: candidate,
            offset: offset,
            sampleSize: sampleSize,
            expectedSize: expectedSize,
            validators: validators,
            onBytes: onBytes
        )
        let configuration = URLSessionConfiguration.ephemeral
        // The race timer owns the 10 s deadline; URLSession's timeout is only a backstop.
        configuration.timeoutIntervalForRequest = max(raceTimeout * 2, 30)
        configuration.waitsForConnectivity = false
        let session = URLSession(configuration: configuration, delegate: delegate, delegateQueue: nil)
        let task = session.dataTask(with: request)
        return await withTaskCancellationHandler {
            await withCheckedContinuation { continuation in
                delegate.start(task: task, session: session, continuation: continuation)
            }
        } onCancel: {
            task.cancel()
        }
    }
}

private final class SampleProbeDelegate: NSObject, URLSessionDataDelegate, @unchecked Sendable {
    private let candidate: ReleaseSourceAsset
    private let offset: Int
    private let sampleSize: Int
    private let expectedSize: Int
    private let validators: PartialDownloadStore.SourceValidators?
    private let onBytes: @Sendable (Int) -> Void

    private let lock = NSLock()
    private var accepted = false
    private var responseETag: String?
    private var responseLastModified: String?
    private var buffer = Data()
    private var decidedOutcome: SourceProbeResult.Outcome?
    private var continuation: CheckedContinuation<SourceProbeResult, Never>?
    private var session: URLSession?

    init(
        candidate: ReleaseSourceAsset,
        offset: Int,
        sampleSize: Int,
        expectedSize: Int,
        validators: PartialDownloadStore.SourceValidators?,
        onBytes: @escaping @Sendable (Int) -> Void
    ) {
        self.candidate = candidate
        self.offset = offset
        self.sampleSize = sampleSize
        self.expectedSize = expectedSize
        self.validators = validators
        self.onBytes = onBytes
    }

    func start(
        task: URLSessionDataTask,
        session: URLSession,
        continuation: CheckedContinuation<SourceProbeResult, Never>
    ) {
        lock.lock()
        self.continuation = continuation
        self.session = session
        lock.unlock()
        task.resume()
    }

    func urlSession(
        _ session: URLSession,
        dataTask: URLSessionDataTask,
        didReceive response: URLResponse,
        completionHandler: @escaping @Sendable (URLSession.ResponseDisposition) -> Void
    ) {
        guard let http = response as? HTTPURLResponse else {
            decide(.failed(URLError(.badServerResponse)))
            completionHandler(.cancel)
            return
        }
        let headerLength = http.value(forHTTPHeaderField: "Content-Length").flatMap(Int.init)
        let expectedLength = http.expectedContentLength > 0 ? Int(http.expectedContentLength) : nil
        let info = RangeResponseInfo(
            status: http.statusCode,
            contentRange: http.value(forHTTPHeaderField: "Content-Range"),
            etag: http.value(forHTTPHeaderField: "ETag"),
            lastModified: http.value(forHTTPHeaderField: "Last-Modified"),
            contentLength: headerLength ?? expectedLength
        )
        let decision = SourceRace.validateResponse(
            info,
            offset: offset,
            sampleSize: sampleSize,
            expectedSize: expectedSize,
            storedETag: validators?.etag,
            storedLastModified: validators?.lastModified
        )
        switch decision {
        case .allowRange, .allowFullBodyFromStart:
            lock.lock()
            accepted = true
            responseETag = info.etag
            responseLastModified = info.lastModified
            buffer.reserveCapacity(min(sampleSize, 4 * 1024 * 1024))
            lock.unlock()
            completionHandler(.allow)
        case .dropSource(let reason, let status):
            decide(.dropSource(reason: reason, status: status))
            completionHandler(.cancel)
        case .retryable(let status):
            decide(.failed(AssetDownloadError.httpStatus(status)))
            completionHandler(.cancel)
        }
    }

    func urlSession(_ session: URLSession, dataTask: URLSessionDataTask, didReceive data: Data) {
        lock.lock()
        guard accepted, decidedOutcome == nil else {
            lock.unlock()
            return
        }
        let needed = sampleSize - buffer.count
        if needed > 0 {
            if data.count <= needed {
                buffer.append(data)
            } else {
                buffer.append(data.prefix(needed))
            }
        }
        let currentCount = buffer.count
        let completed = currentCount >= sampleSize
        if completed {
            decidedOutcome = .complete
        }
        lock.unlock()

        onBytes(currentCount)
        if completed {
            // Stop reading immediately (essential when a server answered 200 with the
            // full body, and avoids waiting for TCP close on an already-complete 206).
            dataTask.cancel()
        }
    }

    func urlSession(_ session: URLSession, task: URLSessionTask, didCompleteWithError error: (any Error)?) {
        lock.lock()
        let outcome: SourceProbeResult.Outcome
        if let decided = decidedOutcome {
            outcome = decided
        } else if accepted, buffer.count >= sampleSize {
            outcome = .complete
        } else if let error {
            let isCancelled = (error as? URLError)?.code == .cancelled
            if accepted, !buffer.isEmpty {
                outcome = .partial(error: isCancelled ? nil : error)
            } else if isCancelled {
                outcome = .cancelled
            } else {
                outcome = .failed(error)
            }
        } else if accepted {
            let incomplete = AssetDownloadError.incompleteBody(
                expected: offset + sampleSize,
                received: offset + buffer.count
            )
            outcome = buffer.isEmpty ? .failed(incomplete) : .partial(error: incomplete)
        } else {
            outcome = .failed(URLError(.badServerResponse))
        }

        let result = SourceProbeResult(
            source: candidate,
            outcome: outcome,
            data: buffer,
            etag: responseETag,
            lastModified: responseLastModified
        )
        let pending = continuation
        continuation = nil
        let toInvalidate = self.session
        self.session = nil
        lock.unlock()

        toInvalidate?.finishTasksAndInvalidate()
        pending?.resume(returning: result)
    }

    private func decide(_ outcome: SourceProbeResult.Outcome) {
        lock.lock()
        if decidedOutcome == nil {
            decidedOutcome = outcome
        }
        lock.unlock()
    }
}
