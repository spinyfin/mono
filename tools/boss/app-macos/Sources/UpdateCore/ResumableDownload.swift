import Foundation

// MARK: - Request / result

/// What `AssetDownloader` is asked to fetch. Beyond the URL it carries the identity
/// of the release artifact (`version` + `expectedSize`), which together with the URL
/// keys the on-disk partial download: a partial is only ever continued for the exact
/// artifact it was started for.
struct AssetDownloadRequest: Sendable, Equatable {
    let url: URL
    /// `"1.0.28"` — the `major.minor.patch` form, matching the staging directory name.
    let version: String
    /// The asset `size` the release API reported; the transfer is complete exactly
    /// when this many bytes are on disk.
    let expectedSize: Int
}

/// A finished transfer: the complete file plus how it was assembled.
struct AssetDownloadResult: Sendable, Equatable {
    /// The complete download. Owned by the caller, which moves it into staging.
    let fileURL: URL
    /// `true` when part of the file came from an earlier transfer (a `Range` resume
    /// within this run or a partial kept from an earlier run). A resumed file that
    /// fails verification is discarded and fetched again from zero.
    var wasResumed: Bool = false
}

// MARK: - Errors

/// Why an asset transfer ended without a complete file. `localizedDescription` is
/// shown to the user, so each case reads as a sentence.
enum AssetDownloadError: Error, LocalizedError, Equatable {
    /// The server answered with a status the transfer cannot continue past.
    case httpStatus(Int)
    /// The response ended before `expected` bytes arrived.
    case incompleteBody(expected: Int, received: Int)
    /// Bytes kept arriving too slowly for the inactivity timeout to detect a stall.
    case slowConnection(bytesPerSecond: Int)
    /// One request received no bytes at all for `seconds` (before or after the
    /// response headers). Retried on a fresh connection.
    case noDataReceived(seconds: Int)
    /// Requests kept stalling with no new bytes in between, so the download gave
    /// up. The bytes received so far stay on disk.
    case stalled(seconds: Int, attempts: Int, percentComplete: Int)
    /// The server kept contradicting the partial download (different artifact each
    /// time), so continuing it was abandoned.
    case unstableArtifact(String)
    /// Every allowed retry failed. The bytes received so far stay on disk.
    case retriesExhausted(retries: Int, percentComplete: Int, lastError: String)
    /// The partial download could not be read or written.
    case storage(String)

    var errorDescription: String? {
        switch self {
        case .httpStatus(let status):
            return "the server answered HTTP \(status)"
        case .incompleteBody(let expected, let received):
            return "the connection ended after \(received) of \(expected) bytes"
        case .slowConnection(let rate):
            return "the connection slowed to \(rate) bytes/s"
        case .noDataReceived(let seconds):
            return "no data arrived for \(seconds) seconds"
        case .stalled(let seconds, let attempts, let percent):
            return "the download stalled: no data arrived for \(seconds) seconds, \(attempts) "
                + "\(attempts == 1 ? "time" : "times") in a row. \(percent)% is saved and "
                + "retrying continues from there"
        case .unstableArtifact(let detail):
            return "the release file kept changing while it downloaded (\(detail))"
        case .retriesExhausted(let retries, let percent, let lastError):
            return "the connection kept dropping (\(lastError)) after \(retries) "
                + "\(retries == 1 ? "retry" : "retries"). \(percent)% is saved and "
                + "will resume the next time you check for updates"
        case .storage(let detail):
            return "could not save the partial download: \(detail)"
        }
    }

    /// HTTP statuses worth retrying: the server or an intermediary is struggling,
    /// not rejecting the request.
    static func isRetryableStatus(_ status: Int) -> Bool {
        [408, 425, 429, 500, 502, 503, 504].contains(status)
    }

    /// Whether `error` is a transient network condition the transfer should retry
    /// (resuming from the bytes already received).
    static func isRetryable(_ error: any Error) -> Bool {
        if let urlError = error as? URLError {
            switch urlError.code {
            case .timedOut, .networkConnectionLost, .notConnectedToInternet,
                .cannotConnectToHost, .cannotFindHost, .dnsLookupFailed,
                .internationalRoamingOff, .dataNotAllowed, .callIsActive,
                .resourceUnavailable, .cannotLoadFromNetwork:
                return true
            default:
                return false
            }
        }
        guard let downloadError = error as? AssetDownloadError else { return false }
        switch downloadError {
        case .httpStatus(let status): return isRetryableStatus(status)
        case .incompleteBody, .slowConnection, .noDataReceived: return true
        case .unstableArtifact, .retriesExhausted, .stalled, .storage: return false
        }
    }

    /// Whether `error` means a request went silent: our own no-data watchdog, or
    /// URLSession's request timeout (the backstop behind it).
    static func isStall(_ error: any Error) -> Bool {
        if case AssetDownloadError.noDataReceived = error { return true }
        return (error as? URLError)?.code == .timedOut
    }
}

// MARK: - Retry policy

/// Bounds and pacing for retrying a transfer that fails with a network error.
struct DownloadRetryPolicy: Sendable, Equatable {
    /// Failed attempts in a row, with no new bytes in between, before giving up. An
    /// attempt that makes progress resets the count: a flaky link that keeps
    /// delivering a little each time keeps going.
    var maxConsecutiveFailures = 6
    /// Absolute cap on retries in one run, whatever progress was made.
    var maxTotalRetries = 40
    /// How many times a run may throw the partial away and restart from zero
    /// because the server contradicted it (artifact changed under us).
    var maxRestarts = 2
    /// Retries after a request stalls (no bytes for the stall timeout) with no new
    /// bytes since the previous stall. One more stall ends the run with
    /// `AssetDownloadError.stalled`, so the user gets an error and Retry after
    /// roughly `(maxStallRetries + 1) × stallTimeout` instead of a frozen bar.
    var maxStallRetries = 3
    /// Fresh-connection recoveries from a connection that keeps delivering bytes
    /// below the minimum rate. GitHub's release CDN occasionally serves one
    /// connection at 10–45 KB/s while the next one to the same address runs at
    /// 25–45 MB/s, so a few reconnects almost always find a healthy connection.
    /// After this many, a slow connection is allowed to finish: a link that is
    /// slow on every connection is slow, not broken.
    var maxSlowConnectionRecoveries = 4
    var baseDelay: TimeInterval = 1
    var maxDelay: TimeInterval = 30
    /// Each delay is scaled by a random factor in `1 ± jitterFraction`.
    var jitterFraction = 0.2

    static let standard = DownloadRetryPolicy()

    /// Delay before retry number `retry` (1-based): exponential from `baseDelay`,
    /// capped at `maxDelay`, with jitter.
    func delay(forRetry retry: Int) -> TimeInterval {
        let exponential = baseDelay * pow(2, Double(max(retry, 1) - 1))
        let capped = min(exponential, maxDelay)
        guard jitterFraction > 0 else { return capped }
        return capped * Double.random(in: (1 - jitterFraction)...(1 + jitterFraction))
    }
}

// MARK: - Partial download store

/// The partial download kept between attempts under `Updates/partial/`.
///
/// Exactly one artifact is retained. `<version>.part` holds the bytes received so
/// far and `<version>.json` records which artifact they belong to (URL, expected
/// size) and the server's validators (`ETag` / `Last-Modified`) seen on the first
/// response. A partial is continued only when the key matches the request, so a
/// release that was re-uploaded, re-pointed, or resized starts clean.
struct PartialDownloadStore: Sendable {
    let directory: URL

    struct Metadata: Codable, Equatable, Sendable {
        var version: String
        var url: String
        var expectedSize: Int
        var etag: String?
        var lastModified: String?
    }

    /// A partial ready to be continued (`offset == 0` means start from scratch).
    struct Partial: Equatable, Sendable {
        let file: URL
        let offset: Int
        let etag: String?
        let lastModified: String?
    }

    func partFile(version: String) -> URL {
        directory.appendingPathComponent("\(version).part", isDirectory: false)
    }

    private func metadataFile(version: String) -> URL {
        directory.appendingPathComponent("\(version).json", isDirectory: false)
    }

    /// Return the partial for `request`, discarding anything that does not belong
    /// to this exact artifact (another version, a different URL or size, bytes
    /// with no metadata, or more bytes than the artifact has).
    func prepare(for request: AssetDownloadRequest) throws -> Partial {
        do {
            try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        } catch {
            throw AssetDownloadError.storage(error.localizedDescription)
        }
        prune { $0 == request.version }

        let file = partFile(version: request.version)
        if let metadata = readMetadata(version: request.version),
           metadata.url == request.url.absoluteString,
           metadata.expectedSize == request.expectedSize,
           let size = size(of: file),
           size <= request.expectedSize || request.expectedSize <= 0
        {
            return Partial(file: file, offset: size, etag: metadata.etag, lastModified: metadata.lastModified)
        }
        return try reset(request)
    }

    /// Start `request` over: empty part file, metadata with no validators yet.
    @discardableResult
    func reset(_ request: AssetDownloadRequest) throws -> Partial {
        let file = partFile(version: request.version)
        do {
            try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
            try? FileManager.default.removeItem(at: file)
            guard FileManager.default.createFile(atPath: file.path, contents: nil) else {
                throw AssetDownloadError.storage("could not create \(file.lastPathComponent)")
            }
            try writeMetadata(
                Metadata(version: request.version, url: request.url.absoluteString,
                         expectedSize: request.expectedSize, etag: nil, lastModified: nil))
        } catch let error as AssetDownloadError {
            throw error
        } catch {
            throw AssetDownloadError.storage(error.localizedDescription)
        }
        return Partial(file: file, offset: 0, etag: nil, lastModified: nil)
    }

    /// Persist the validators from the response that started (or restarted) the
    /// bytes now being written, so a later resume can check it is still the same file.
    func recordValidators(etag: String?, lastModified: String?, for request: AssetDownloadRequest) {
        try? writeMetadata(
            Metadata(version: request.version, url: request.url.absoluteString,
                     expectedSize: request.expectedSize, etag: etag, lastModified: lastModified))
    }

    /// The partial as it stands now, without validating it against the request
    /// (call `prepare(for:)` first).
    func current(for request: AssetDownloadRequest) -> Partial {
        let file = partFile(version: request.version)
        let metadata = readMetadata(version: request.version)
        return Partial(file: file, offset: size(of: file) ?? 0,
                       etag: metadata?.etag, lastModified: metadata?.lastModified)
    }

    /// Delete `version`'s partial and its metadata.
    func discard(version: String) {
        try? FileManager.default.removeItem(at: partFile(version: version))
        try? FileManager.default.removeItem(at: metadataFile(version: version))
    }

    /// Delete every partial whose version is not accepted by `isKept`.
    func prune(keeping isKept: (String) -> Bool) {
        guard let entries = try? FileManager.default.contentsOfDirectory(
            at: directory, includingPropertiesForKeys: nil, options: []) else { return }
        for entry in entries {
            let version = entry.deletingPathExtension().lastPathComponent
            if !isKept(version) { try? FileManager.default.removeItem(at: entry) }
        }
    }

    private func readMetadata(version: String) -> Metadata? {
        guard let data = try? Data(contentsOf: metadataFile(version: version)) else { return nil }
        return try? JSONDecoder().decode(Metadata.self, from: data)
    }

    private func writeMetadata(_ metadata: Metadata) throws {
        let data = try JSONEncoder().encode(metadata)
        try data.write(to: metadataFile(version: metadata.version), options: .atomic)
    }

    private func size(of file: URL) -> Int? {
        guard let attrs = try? FileManager.default.attributesOfItem(atPath: file.path),
              let size = attrs[.size] as? Int else { return nil }
        return size
    }
}

// MARK: - Response rules

/// The response headers the resume logic looks at.
struct RangeResponseInfo: Equatable, Sendable {
    let status: Int
    let contentRange: String?
    let etag: String?
    let lastModified: String?
}

/// What to do with a response to a (possibly ranged) request. Pure, so the whole
/// resume policy is unit-testable without a server.
enum RangeResponseDecision: Equatable, Sendable {
    /// `206` continuing exactly where the partial file ends, from the same artifact.
    case append
    /// `200`: the whole body follows (a fresh transfer, or the server ignored the
    /// `Range`/`If-Range`). Truncate the file and write from the start.
    case writeFromStart
    /// The server's answer contradicts the partial (different artifact, wrong
    /// offset, range not satisfiable). Throw the partial away and ask again from zero.
    case restartFromZero(reason: String)
    case retryable(status: Int)
    case fatal(status: Int)
}

enum RangeResponseRules {
    /// Decide how to handle `response` to a request for bytes from `offset`.
    ///
    /// Validators are checked here even though the request carries `If-Range`:
    /// GitHub's release-asset CDN ignores `If-Range` (observed: a deliberately wrong
    /// validator still got a `206` carrying the real, different `ETag`), so a
    /// server-side check alone would splice two different files together.
    static func decide(
        _ response: RangeResponseInfo, offset: Int, expectedSize: Int,
        storedETag: String?, storedLastModified: String?
    ) -> RangeResponseDecision {
        switch response.status {
        case 200:
            return .writeFromStart
        case 206:
            guard let range = parseContentRange(response.contentRange) else {
                return .restartFromZero(reason: "206 without a usable Content-Range")
            }
            guard range.start == offset else {
                return .restartFromZero(reason: "server resumed at \(range.start), expected \(offset)")
            }
            if let total = range.total, expectedSize > 0, total != expectedSize {
                return .restartFromZero(reason: "artifact is \(total) bytes, expected \(expectedSize)")
            }
            if offset > 0 {
                if let storedETag {
                    guard response.etag == storedETag else {
                        return .restartFromZero(reason: "ETag changed")
                    }
                } else if let storedLastModified {
                    guard response.lastModified == storedLastModified else {
                        return .restartFromZero(reason: "Last-Modified changed")
                    }
                }
            }
            return .append
        case 416:
            return offset > 0
                ? .restartFromZero(reason: "range not satisfiable at offset \(offset)")
                : .fatal(status: 416)
        default:
            return AssetDownloadError.isRetryableStatus(response.status)
                ? .retryable(status: response.status) : .fatal(status: response.status)
        }
    }

    /// Parse `bytes <start>-<end>/<total>` (total may be `*`).
    static func parseContentRange(_ value: String?) -> (start: Int, end: Int, total: Int?)? {
        guard let value else { return nil }
        let parts = value.split(separator: " ", maxSplits: 1)
        guard parts.count == 2, parts[0].lowercased() == "bytes" else { return nil }
        let spec = parts[1].split(separator: "/", maxSplits: 1)
        guard spec.count == 2 else { return nil }
        let bounds = spec[0].split(separator: "-")
        guard bounds.count == 2, let start = Int(bounds[0]), let end = Int(bounds[1]) else { return nil }
        return (start, end, Int(spec[1]))
    }

    /// The `If-Range` validator for a resume request: a strong `ETag`, else
    /// `Last-Modified`. Weak ETags are not allowed in `If-Range`.
    static func ifRangeValidator(etag: String?, lastModified: String?) -> String? {
        if let etag, !etag.hasPrefix("W/") { return etag }
        return lastModified
    }
}

// MARK: - Resumable transfer

/// Drives one asset download to completion: continues any partial on disk, and on a
/// network failure retries with backoff, resuming from the bytes already received.
struct ResumableTransfer: Sendable {
    let store: PartialDownloadStore
    let policy: DownloadRetryPolicy
    /// No-data (stall) timeout and throughput measurement window for one request.
    /// A request that receives nothing for this long is abandoned and retried; a
    /// slow one is moved to a fresh connection a bounded number of times.
    let stallTimeout: TimeInterval
    /// Waits between retries. Injectable so tests don't sleep.
    let sleep: @Sendable (TimeInterval) async throws -> Void
    var minimumBytesPerSecond: Double = 64 * 1024
    var log: UpdateLog? = nil

    func run(
        _ request: AssetDownloadRequest,
        onProgress: @escaping @Sendable (DownloadProgress) -> Void
    ) async throws -> AssetDownloadResult {
        try Task.checkCancellation()
        let initial = try store.prepare(for: request)
        var resumed = initial.offset > 0
        var consecutiveFailures = 0
        var consecutiveStalls = 0
        var totalRetries = 0
        var restarts = 0
        var slowRecoveries = 0

        while true {
            try Task.checkCancellation()
            let current = store.current(for: request)
            let partial = current.offset
            if request.expectedSize > 0, partial == request.expectedSize {
                onProgress(.determinate(1.0))
                return AssetDownloadResult(fileURL: current.file, wasResumed: resumed)
            }

            let reporter = ProgressReporter(
                expectedSize: request.expectedSize, onProgress: onProgress)
            let report = await RangeTransfer.attempt(
                url: request.url, partFile: current.file,
                offset: partial, expectedSize: request.expectedSize,
                etag: current.etag, lastModified: current.lastModified, stallTimeout: stallTimeout,
                minimumBytesPerSecond: slowRecoveries < policy.maxSlowConnectionRecoveries
                    ? minimumBytesPerSecond : nil,
                log: log,
                onValidators: { etag, lastModified in
                    store.recordValidators(etag: etag, lastModified: lastModified, for: request)
                },
                onBytes: { reporter.report(totalBytes: $0) })
            switch report.mode {
            case .append where partial > 0: resumed = true
            case .fromStart: resumed = false
            default: break
            }

            let failure: any Error
            switch report.end {
            case .streamEnded:
                let size = store.current(for: request).offset
                if request.expectedSize <= 0 || size == request.expectedSize {
                    onProgress(.determinate(1.0))
                    return AssetDownloadResult(
                        fileURL: store.partFile(version: request.version), wasResumed: resumed)
                }
                if size > request.expectedSize {
                    restarts += 1
                    guard restarts <= policy.maxRestarts else {
                        throw AssetDownloadError.unstableArtifact("received more than \(request.expectedSize) bytes")
                    }
                    try store.reset(request)
                    resumed = false
                    continue
                }
                failure = AssetDownloadError.incompleteBody(expected: request.expectedSize, received: size)
            case .restartFromZero(let reason):
                restarts += 1
                guard restarts <= policy.maxRestarts else {
                    throw AssetDownloadError.unstableArtifact(reason)
                }
                try store.reset(request)
                resumed = false
                continue
            case .failed(let error):
                failure = error
            }

            if Task.isCancelled || (failure as? URLError)?.code == .cancelled {
                throw CancellationError()
            }
            guard AssetDownloadError.isRetryable(failure) else {
                if case AssetDownloadError.httpStatus(let status) = failure, status == 404 || status == 410 {
                    store.discard(version: request.version)
                }
                throw failure
            }

            // A slow connection is replaced by a fresh one a bounded number of times
            // (see `maxSlowConnectionRecoveries`); after that the throughput check is
            // off so a link that is slow everywhere can still finish, including when
            // a server ignores Range and starts the file over. The no-data stall
            // check stays on for every request. Recoveries do not spend the budget
            // for network failures.
            if case AssetDownloadError.slowConnection = failure {
                slowRecoveries += 1
                consecutiveStalls = 0
                onProgress(.retrying(fraction: Self.fraction(store.current(for: request).offset,
                                                           of: request.expectedSize),
                                     attempt: slowRecoveries, maxAttempts: policy.maxSlowConnectionRecoveries))
                try await sleep(policy.delay(forRetry: 1))
                continue
            }
            let saved = store.current(for: request).offset
            let percentSaved = request.expectedSize > 0 ? saved * 100 / request.expectedSize : 0
            // A stall that delivered nothing since the previous one counts towards
            // giving up; a request that made progress before going silent does not.
            if AssetDownloadError.isStall(failure) {
                consecutiveStalls = report.bytesReceived > 0 ? 1 : consecutiveStalls + 1
                log?.record(stage: "download", event: "stall", level: "warning", attempt: nil,
                            detail: ["error": failure.localizedDescription,
                                     "stallSeconds": String(Int(stallTimeout)),
                                     "bytesThisRequest": String(report.bytesReceived),
                                     "bytesOnDisk": String(saved),
                                     "consecutiveStalls": String(consecutiveStalls)])
                guard consecutiveStalls <= policy.maxStallRetries else {
                    throw AssetDownloadError.stalled(
                        seconds: Int(stallTimeout.rounded()), attempts: consecutiveStalls,
                        percentComplete: percentSaved)
                }
            } else {
                consecutiveStalls = 0
            }
            if report.bytesReceived > 0 { consecutiveFailures = 0 }
            consecutiveFailures += 1
            totalRetries += 1
            let fraction = Self.fraction(saved, of: request.expectedSize)
            guard consecutiveFailures <= policy.maxConsecutiveFailures, totalRetries <= policy.maxTotalRetries else {
                throw AssetDownloadError.retriesExhausted(
                    retries: totalRetries - 1,
                    percentComplete: percentSaved,
                    lastError: failure.localizedDescription)
            }
            onProgress(.retrying(fraction: fraction, attempt: consecutiveFailures,
                                 maxAttempts: policy.maxConsecutiveFailures))
            try await sleep(policy.delay(forRetry: consecutiveFailures))
        }
    }

    private static func fraction(_ bytes: Int, of total: Int) -> Double {
        total > 0 ? min(Double(bytes) / Double(total), 1) : 0
    }
}

/// Turns the running byte total of one attempt into coalesced percent samples.
private final class ProgressReporter: @unchecked Sendable {
    private let expectedSize: Int
    private let onProgress: @Sendable (DownloadProgress) -> Void
    private let lock = NSLock()
    private var coalescer = DownloadProgressCoalescer()

    init(expectedSize: Int, onProgress: @escaping @Sendable (DownloadProgress) -> Void) {
        self.expectedSize = expectedSize
        self.onProgress = onProgress
    }

    func report(totalBytes: Int) {
        lock.lock()
        let sample = coalescer.sample(
            totalBytesWritten: Int64(totalBytes), totalBytesExpectedToWrite: Int64(expectedSize))
        lock.unlock()
        if let sample { onProgress(sample) }
    }
}
