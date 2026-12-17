import Foundation
import os.log

private let transferLog = Logger(subsystem: "dev.spinyfin.bossmacapp", category: "updater")

// MARK: - Request / result

/// What `AssetDownloader` is asked to fetch.
///
/// When `expectedSHA256` is non-nil (R2-only or matched dual-source updates), the
/// on-disk partial download is identified by `(version, expectedSize, expectedSHA256)`
/// so a partial can resume across sources that independently agreed on those three
/// values. When `expectedSHA256` is `nil` (GitHub-only), the partial stays tied to
/// `(version, url, expectedSize)`.
struct AssetDownloadRequest: Sendable, Equatable {
    let url: URL
    /// `"1.0.28"` — the `major.minor.patch` form, matching the staging directory name.
    let version: String
    /// The asset `size` the release metadata reported; the transfer is complete
    /// exactly when this many bytes are on disk.
    let expectedSize: Int
    /// Authorised download sources for this release. Multiple sources are only raced
    /// and combined when `expectedSHA256` is non-nil and every source reports that
    /// same `sha256`.
    let sources: [ReleaseSourceAsset]
    /// Expected lowercase 64-hex SHA-256 when known at discovery time.
    let expectedSHA256: String?
    /// Per-update attempt id for structured log records.
    let attemptID: String?
    /// Running version being replaced, for structured log records.
    let fromVersion: VersionTuple?

    init(
        url: URL,
        version: String,
        expectedSize: Int,
        sources: [ReleaseSourceAsset]? = nil,
        expectedSHA256: String? = nil,
        attemptID: String? = nil,
        fromVersion: VersionTuple? = nil
    ) {
        self.url = url
        self.version = version
        self.expectedSize = expectedSize
        if let sources, !sources.isEmpty {
            self.sources = sources
        } else {
            self.sources = [
                ReleaseSourceAsset(source: .github, assetURL: url, sha256: expectedSHA256),
            ]
        }
        self.expectedSHA256 = expectedSHA256
        self.attemptID = attemptID
        self.fromVersion = fromVersion
    }
}

/// A finished transfer: the complete file plus how it was assembled.
struct AssetDownloadResult: Sendable, Equatable {
    /// The complete download. Owned by the caller, which moves it into staging.
    let fileURL: URL
    /// `true` when part of the file came from an earlier transfer (a `Range` resume
    /// within this run or a partial kept from an earlier run). A resumed file that
    /// fails verification is discarded and fetched again from zero.
    var wasResumed: Bool = false
    /// Sources that contributed bytes to the downloaded file, in order of first use.
    var sourcesUsed: [UpdateSource] = []
    /// URL of the source that completed the transfer.
    var finalSourceURL: URL? = nil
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
/// far and `<version>.json` records which artifact they belong to plus per-source
/// validators (`ETag` / `Last-Modified`).
///
/// Identity rules:
/// - When `sha256` is known, partials are keyed by `(version, expectedSize, sha256)`,
///   allowing cross-source resume across R2 and GitHub when both agree on all three.
/// - When `sha256` is `nil`, partials keep the URL-bound `(version, url, expectedSize)` rule.
/// - Validators (`ETag` / `Last-Modified`) are stored per source and compared only
///   with the source that issued them.
final class PartialDownloadStore: @unchecked Sendable {
    let directory: URL
    private let lock = NSLock()

    struct SourceValidators: Codable, Equatable, Sendable {
        var etag: String?
        var lastModified: String?
    }

    struct Metadata: Codable, Equatable, Sendable {
        var version: String
        var url: String
        var expectedSize: Int
        var etag: String?
        var lastModified: String?
        var sha256: String?
        var validators: [String: SourceValidators]?
    }

    /// A partial ready to be continued (`offset == 0` means start from scratch).
    struct Partial: Equatable, Sendable {
        let file: URL
        let offset: Int
        let etag: String?
        let lastModified: String?
        let validatorsBySource: [UpdateSource: SourceValidators]

        init(
            file: URL,
            offset: Int,
            etag: String? = nil,
            lastModified: String? = nil,
            validatorsBySource: [UpdateSource: SourceValidators] = [:]
        ) {
            self.file = file
            self.offset = offset
            self.etag = etag
            self.lastModified = lastModified
            self.validatorsBySource = validatorsBySource
        }

        func validators(for source: UpdateSource) -> SourceValidators? {
            validatorsBySource[source]
        }
    }

    init(directory: URL) {
        self.directory = directory
    }

    func partFile(version: String) -> URL {
        directory.appendingPathComponent("\(version).part", isDirectory: false)
    }

    private func metadataFile(version: String) -> URL {
        directory.appendingPathComponent("\(version).json", isDirectory: false)
    }

    /// Return the partial for `request`, discarding anything that does not belong
    /// to this exact artifact.
    func prepare(for request: AssetDownloadRequest) throws -> Partial {
        lock.lock()
        defer { lock.unlock() }
        do {
            try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        } catch {
            throw AssetDownloadError.storage(error.localizedDescription)
        }
        pruneLocked { $0 == request.version }

        let file = partFile(version: request.version)
        if let metadata = readMetadataLocked(version: request.version),
           Self.matches(metadata, request: request),
           let size = sizeLocked(of: file),
           size <= request.expectedSize || request.expectedSize <= 0
        {
            return makePartial(file: file, offset: size, metadata: metadata, request: request)
        }
        return try resetLocked(request)
    }

    /// Start `request` over: empty part file, metadata with no validators yet.
    @discardableResult
    func reset(_ request: AssetDownloadRequest) throws -> Partial {
        lock.lock()
        defer { lock.unlock() }
        return try resetLocked(request)
    }

    /// Persist the validators from the response that started (or joined) `source`
    /// for `request`, leaving other sources' validators untouched.
    func recordValidators(
        etag: String?,
        lastModified: String?,
        for request: AssetDownloadRequest,
        source: UpdateSource? = nil
    ) {
        lock.lock()
        defer { lock.unlock() }
        let effectiveSource = source ?? request.sources.first?.source ?? .github
        var metadata = readMetadataLocked(version: request.version)
            ?? Metadata(
                version: request.version,
                url: request.url.absoluteString,
                expectedSize: request.expectedSize,
                etag: nil,
                lastModified: nil,
                sha256: request.expectedSHA256,
                validators: [:]
            )
        var map = metadata.validators ?? [:]
        map[effectiveSource.rawValue] = SourceValidators(etag: etag, lastModified: lastModified)
        metadata.validators = map
        if request.expectedSHA256 == nil && request.sources.count == 1 {
            metadata.etag = etag
            metadata.lastModified = lastModified
        }
        try? writeMetadataLocked(metadata)
    }

    /// Write a validated race sample at `offset`, truncating any trailing bytes past
    /// `offset + data.count`.
    func appendSample(_ data: Data, at offset: Int, for request: AssetDownloadRequest) throws {
        lock.lock()
        defer { lock.unlock() }
        let file = partFile(version: request.version)
        do {
            let handle = try FileHandle(forWritingTo: file)
            defer { try? handle.close() }
            try handle.truncate(atOffset: UInt64(offset))
            try handle.seek(toOffset: UInt64(offset))
            try handle.write(contentsOf: data)
        } catch {
            throw AssetDownloadError.storage(error.localizedDescription)
        }
    }

    /// The partial as it stands now, without validating it against the request
    /// (call `prepare(for:)` first).
    func current(for request: AssetDownloadRequest) -> Partial {
        lock.lock()
        defer { lock.unlock() }
        let file = partFile(version: request.version)
        let metadata = readMetadataLocked(version: request.version)
        return makePartial(file: file, offset: sizeLocked(of: file) ?? 0, metadata: metadata, request: request)
    }

    /// Delete `version`'s partial and its metadata.
    func discard(version: String) {
        lock.lock()
        defer { lock.unlock() }
        try? FileManager.default.removeItem(at: partFile(version: version))
        try? FileManager.default.removeItem(at: metadataFile(version: version))
    }

    /// Delete every partial whose version is not accepted by `isKept`.
    func prune(keeping isKept: (String) -> Bool) {
        lock.lock()
        defer { lock.unlock() }
        pruneLocked(keeping: isKept)
    }

    // MARK: Private helpers (caller holds `lock`)

    private static func matches(_ metadata: Metadata, request: AssetDownloadRequest) -> Bool {
        guard metadata.version == request.version,
              metadata.expectedSize == request.expectedSize else {
            return false
        }
        if let expectedSHA256 = request.expectedSHA256 {
            return metadata.sha256 == expectedSHA256
        }
        return metadata.sha256 == nil && metadata.url == request.url.absoluteString
    }

    private func resetLocked(_ request: AssetDownloadRequest) throws -> Partial {
        let file = partFile(version: request.version)
        do {
            try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
            try? FileManager.default.removeItem(at: file)
            guard FileManager.default.createFile(atPath: file.path, contents: nil) else {
                throw AssetDownloadError.storage("could not create \(file.lastPathComponent)")
            }
            try writeMetadataLocked(
                Metadata(
                    version: request.version,
                    url: request.url.absoluteString,
                    expectedSize: request.expectedSize,
                    etag: nil,
                    lastModified: nil,
                    sha256: request.expectedSHA256,
                    validators: [:]
                )
            )
        } catch let error as AssetDownloadError {
            throw error
        } catch {
            throw AssetDownloadError.storage(error.localizedDescription)
        }
        return Partial(file: file, offset: 0)
    }

    private func makePartial(
        file: URL,
        offset: Int,
        metadata: Metadata?,
        request: AssetDownloadRequest
    ) -> Partial {
        var bySource: [UpdateSource: SourceValidators] = [:]
        if let rawValidators = metadata?.validators {
            for (key, value) in rawValidators {
                if let source = UpdateSource(rawValue: key) {
                    bySource[source] = value
                }
            }
        } else if metadata?.etag != nil || metadata?.lastModified != nil {
            // Legacy metadata written before per-source validator storage.
            let primarySource = request.sources.first?.source ?? .github
            bySource[primarySource] = SourceValidators(
                etag: metadata?.etag,
                lastModified: metadata?.lastModified
            )
        }
        let primarySource = request.sources.first?.source ?? .github
        let primary = bySource[primarySource]
        return Partial(
            file: file,
            offset: offset,
            etag: primary?.etag,
            lastModified: primary?.lastModified,
            validatorsBySource: bySource
        )
    }

    private func pruneLocked(keeping isKept: (String) -> Bool) {
        guard let entries = try? FileManager.default.contentsOfDirectory(
            at: directory, includingPropertiesForKeys: nil, options: []) else { return }
        for entry in entries {
            let version = entry.deletingPathExtension().lastPathComponent
            if !isKept(version) { try? FileManager.default.removeItem(at: entry) }
        }
    }

    private func readMetadataLocked(version: String) -> Metadata? {
        guard let data = try? Data(contentsOf: metadataFile(version: version)) else { return nil }
        return try? JSONDecoder().decode(Metadata.self, from: data)
    }

    private func writeMetadataLocked(_ metadata: Metadata) throws {
        let data = try JSONEncoder().encode(metadata)
        try data.write(to: metadataFile(version: metadata.version), options: .atomic)
    }

    private func sizeLocked(of file: URL) -> Int? {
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
    let contentLength: Int?

    init(
        status: Int,
        contentRange: String? = nil,
        etag: String? = nil,
        lastModified: String? = nil,
        contentLength: Int? = nil
    ) {
        self.status = status
        self.contentRange = contentRange
        self.etag = etag
        self.lastModified = lastModified
        self.contentLength = contentLength
    }

    /// The headers of `http`. Both the race probe and the transfer build their
    /// input here, so they judge the same fields.
    init(http: HTTPURLResponse) {
        let headerLength = http.value(forHTTPHeaderField: "Content-Length").flatMap(Int.init)
        let expectedLength = http.expectedContentLength > 0 ? Int(http.expectedContentLength) : nil
        self.init(
            status: http.statusCode,
            contentRange: http.value(forHTTPHeaderField: "Content-Range"),
            etag: http.value(forHTTPHeaderField: "ETag"),
            lastModified: http.value(forHTTPHeaderField: "Last-Modified"),
            contentLength: headerLength ?? expectedLength
        )
    }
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
            if expectedSize > 0, let length = response.contentLength, length != expectedSize {
                return .restartFromZero(reason: "artifact is \(length) bytes, expected \(expectedSize)")
            }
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

/// Drives one asset download to completion across one or two authorised sources.
///
/// - When only one source is usable, downloads directly without racing.
/// - When two sources are usable (same version, size, and SHA-256), races a 4 MiB
///   sample from the current offset, commits to the winner, and races again from the
///   same offset on stalls, slow spells (< 1 MiB/s for 30 s, at most twice per
///   download, then 64 KiB/s), or retryable errors.
/// - Drops a source for the remainder of the attempt on 404, 403, wrong size, wrong
///   range, a changed validator, or any other non-retryable transfer error while
///   preserving the partial on disk. If a race drops every source and the answers
///   contradict the partial, it restarts from zero with all sources.
struct ResumableTransfer: Sendable {
    static let defaultDualSourceMinimumBytesPerSecond: Double = 1024 * 1024
    static let defaultMaxDualSourceSlowSwitches = 2

    let store: PartialDownloadStore
    let policy: DownloadRetryPolicy
    /// No-data (stall) timeout and throughput measurement window for one request.
    let stallTimeout: TimeInterval
    /// Waits between retries. Injectable so tests don't sleep.
    let sleep: @Sendable (TimeInterval) async throws -> Void
    /// Single-source (and post-slow-switch) throughput floor (default 64 KiB/s).
    var minimumBytesPerSecond: Double = 64 * 1024
    /// Dual-source slow-spell threshold (default 1 MiB/s).
    var dualSourceMinimumBytesPerSecond: Double = ResumableTransfer.defaultDualSourceMinimumBytesPerSecond
    /// Maximum slow-spell re-races per download when two sources are active (default 2).
    var maxDualSourceSlowSwitches: Int = ResumableTransfer.defaultMaxDualSourceSlowSwitches
    /// Race sample size in bytes (default 4 MiB).
    var sampleSize: Int = SourceRace.defaultSampleSize
    /// Race duration limit in seconds (default 10 s).
    var raceTimeout: TimeInterval = SourceRace.defaultRaceTimeout
    var log: UpdateLog? = nil

    func run(
        _ request: AssetDownloadRequest,
        onProgress: @escaping @Sendable (DownloadProgress) -> Void
    ) async throws -> AssetDownloadResult {
        try Task.checkCancellation()
        var usableSources = Self.authorizedSources(for: request)
        let initial = try store.prepare(for: request)
        var resumed = initial.offset > 0
        var sourcesUsed: [UpdateSource] = []
        var lastSourceURL: URL?

        func recordSourceUsed(_ source: ReleaseSourceAsset) {
            if !sourcesUsed.contains(source.source) {
                sourcesUsed.append(source.source)
            }
            lastSourceURL = source.assetURL
        }

        let toVersion = VersionTuple.parse(request.version)
        var consecutiveFailures = 0
        var consecutiveStalls = 0
        var totalRetries = 0
        var restarts = 0
        var slowRecoveries = 0
        var dualSourceSlowSwitches = 0

        while true {
            try Task.checkCancellation()
            let current = store.current(for: request)
            let partial = current.offset
            if request.expectedSize > 0, partial == request.expectedSize {
                onProgress(.determinate(1.0))
                return AssetDownloadResult(
                    fileURL: current.file,
                    wasResumed: resumed,
                    sourcesUsed: sourcesUsed,
                    finalSourceURL: lastSourceURL ?? usableSources.first?.assetURL ?? request.url
                )
            }

            let activeSource: ReleaseSourceAsset
            var raceBytesThisCycle = 0

            if usableSources.count > 1 {
                let raceReporter = ProgressReporter(
                    expectedSize: request.expectedSize,
                    onProgress: onProgress
                )
                let race = try await SourceRace.run(
                    candidates: usableSources,
                    offset: partial,
                    expectedSize: request.expectedSize,
                    sampleSize: sampleSize,
                    raceTimeout: raceTimeout,
                    validators: current.validatorsBySource,
                    log: log,
                    attemptID: request.attemptID,
                    fromVersion: request.fromVersion,
                    toVersion: toVersion,
                    onBytes: { raceReporter.report(totalBytes: $0) }
                )

                for dropped in race.droppedSources {
                    dropSource(
                        dropped.source,
                        reason: dropped.reason,
                        offset: partial,
                        from: &usableSources,
                        request: request,
                        toVersion: toVersion
                    )
                }

                if let winner = race.winner {
                    try store.appendSample(winner.data, at: partial, for: request)
                    recordSourceUsed(winner.source)
                    if partial > 0 { resumed = true }
                    if current.validators(for: winner.source.source) == nil || partial == 0,
                       winner.etag != nil || winner.lastModified != nil
                    {
                        store.recordValidators(
                            etag: winner.etag,
                            lastModified: winner.lastModified,
                            for: request,
                            source: winner.source.source
                        )
                    }
                    raceBytesThisCycle = winner.data.count
                    let updatedOffset = partial + winner.data.count
                    if request.expectedSize > 0, updatedOffset >= request.expectedSize {
                        onProgress(.determinate(1.0))
                        return AssetDownloadResult(
                            fileURL: current.file,
                            wasResumed: resumed,
                            sourcesUsed: sourcesUsed,
                            finalSourceURL: winner.source.assetURL
                        )
                    }
                    // Progress resets consecutive-error streaks.
                    consecutiveFailures = 0
                    consecutiveStalls = 0
                    activeSource = winner.source
                } else {
                    if usableSources.isEmpty {
                        // A changed validator, an ignored or wrong range or a wrong
                        // size at a non-zero offset contradicts the saved bytes, not
                        // necessarily the source. Keeping them would fail the same way
                        // on every later attempt, so start over with every source.
                        if partial > 0,
                           let contradiction = race.droppedSources.first(where: \.contradictsPartial)
                        {
                            restarts += 1
                            try store.reset(request)
                            resumed = false
                            sourcesUsed = []
                            lastSourceURL = nil
                            guard restarts <= policy.maxRestarts else {
                                throw AssetDownloadError.unstableArtifact(contradiction.reason)
                            }
                            usableSources = Self.authorizedSources(for: request)
                            continue
                        }
                        if race.droppedSources.contains(where: { $0.status == 404 || $0.status == 410 }) {
                            store.discard(version: request.version)
                        }
                        throw race.lastError ?? AssetDownloadError.unstableArtifact("all update sources failed")
                    }
                    let failure = race.lastError
                        ?? AssetDownloadError.noDataReceived(seconds: Int(raceTimeout.rounded()))
                    let percentSaved = request.expectedSize > 0 ? partial * 100 / request.expectedSize : 0
                    if race.timedOutWithNoBytes {
                        consecutiveStalls += 1
                        log?.record(
                            stage: "download", event: "stall", level: "warning",
                            attempt: request.attemptID, from: request.fromVersion, to: toVersion,
                            detail: [
                                "error": failure.localizedDescription,
                                "stallSeconds": String(Int(raceTimeout.rounded())),
                                "bytesThisRequest": "0",
                                "bytesOnDisk": String(partial),
                                "consecutiveStalls": String(consecutiveStalls),
                                "phase": "race",
                            ]
                        )
                        guard consecutiveStalls <= policy.maxStallRetries else {
                            throw AssetDownloadError.stalled(
                                seconds: Int(raceTimeout.rounded()),
                                attempts: consecutiveStalls,
                                percentComplete: percentSaved
                            )
                        }
                    } else {
                        consecutiveStalls = 0
                    }
                    consecutiveFailures += 1
                    totalRetries += 1
                    guard consecutiveFailures <= policy.maxConsecutiveFailures,
                          totalRetries <= policy.maxTotalRetries else {
                        throw AssetDownloadError.retriesExhausted(
                            retries: totalRetries - 1,
                            percentComplete: percentSaved,
                            lastError: failure.localizedDescription
                        )
                    }
                    onProgress(.retrying(
                        fraction: Self.fraction(partial, of: request.expectedSize),
                        attempt: consecutiveFailures,
                        maxAttempts: policy.maxConsecutiveFailures
                    ))
                    try await sleep(policy.delay(forRetry: consecutiveFailures))
                    continue
                }
            } else {
                guard let only = usableSources.first else {
                    throw AssetDownloadError.unstableArtifact("no usable update sources remain")
                }
                activeSource = only
            }

            // Download phase from `activeSource`.
            let afterRace = store.current(for: request)
            let downloadOffset = afterRace.offset
            let sourceValidators = afterRace.validators(for: activeSource.source)
            let isDualActive = usableSources.count > 1

            let activeMinimumBytesPerSecond: Double?
            if isDualActive && dualSourceSlowSwitches < maxDualSourceSlowSwitches {
                activeMinimumBytesPerSecond = dualSourceMinimumBytesPerSecond
            } else if slowRecoveries < policy.maxSlowConnectionRecoveries {
                activeMinimumBytesPerSecond = minimumBytesPerSecond
            } else {
                activeMinimumBytesPerSecond = nil
            }

            let reporter = ProgressReporter(
                expectedSize: request.expectedSize, onProgress: onProgress)
            let report = await RangeTransfer.attempt(
                url: activeSource.assetURL,
                partFile: afterRace.file,
                offset: downloadOffset,
                expectedSize: request.expectedSize,
                etag: sourceValidators?.etag,
                lastModified: sourceValidators?.lastModified,
                stallTimeout: stallTimeout,
                minimumBytesPerSecond: activeMinimumBytesPerSecond,
                log: log,
                source: activeSource.source,
                attemptID: request.attemptID,
                fromVersion: request.fromVersion,
                toVersion: toVersion,
                rejectFullBodyWhenResuming: isDualActive,
                onValidators: { etag, lastModified in
                    store.recordValidators(
                        etag: etag,
                        lastModified: lastModified,
                        for: request,
                        source: activeSource.source
                    )
                },
                onBytes: { reporter.report(totalBytes: $0) }
            )

            if report.bytesReceived > 0 {
                recordSourceUsed(activeSource)
            }
            switch report.mode {
            case .append where downloadOffset > 0:
                resumed = true
            case .fromStart:
                resumed = false
                sourcesUsed = [activeSource.source]
                lastSourceURL = activeSource.assetURL
            default:
                break
            }

            let totalBytesThisCycle = raceBytesThisCycle + report.bytesReceived
            let failure: any Error
            switch report.end {
            case .streamEnded:
                let size = store.current(for: request).offset
                if request.expectedSize <= 0 || size == request.expectedSize {
                    onProgress(.determinate(1.0))
                    return AssetDownloadResult(
                        fileURL: store.partFile(version: request.version),
                        wasResumed: resumed,
                        sourcesUsed: sourcesUsed,
                        finalSourceURL: lastSourceURL ?? activeSource.assetURL
                    )
                }
                if size > request.expectedSize {
                    if usableSources.count > 1 {
                        dropSource(
                            activeSource.source,
                            reason: "received more than \(request.expectedSize) bytes",
                            offset: downloadOffset,
                            from: &usableSources,
                            request: request,
                            toVersion: toVersion
                        )
                    }
                    restarts += 1
                    guard restarts <= policy.maxRestarts else {
                        throw AssetDownloadError.unstableArtifact(
                            "received more than \(request.expectedSize) bytes")
                    }
                    try store.reset(request)
                    resumed = false
                    sourcesUsed = []
                    continue
                }
                failure = AssetDownloadError.incompleteBody(expected: request.expectedSize, received: size)

            case .restartFromZero(let reason):
                if usableSources.count > 1 {
                    // Response headers failed validation before modifying the part file;
                    // drop the offending source and continue from the same offset on the other.
                    dropSource(
                        activeSource.source,
                        reason: reason,
                        offset: downloadOffset,
                        from: &usableSources,
                        request: request,
                        toVersion: toVersion
                    )
                    continue
                }
                restarts += 1
                guard restarts <= policy.maxRestarts else {
                    throw AssetDownloadError.unstableArtifact(reason)
                }
                try store.reset(request)
                resumed = false
                sourcesUsed = []
                continue

            case .failed(let error):
                failure = error
            }

            if Task.isCancelled || (failure as? URLError)?.code == .cancelled {
                throw CancellationError()
            }
            guard AssetDownloadError.isRetryable(failure) else {
                // A rejection (bad certificate, unparseable response, HTTP error)
                // belongs to this source; the other one may be healthy. A storage
                // failure would follow us to any source.
                var isStorageFailure = false
                if case AssetDownloadError.storage = failure { isStorageFailure = true }
                if usableSources.count > 1, !isStorageFailure {
                    var reason = failure.localizedDescription
                    if case AssetDownloadError.httpStatus(let status) = failure { reason = "HTTP \(status)" }
                    dropSource(
                        activeSource.source,
                        reason: reason,
                        offset: store.current(for: request).offset,
                        from: &usableSources,
                        request: request,
                        toVersion: toVersion
                    )
                    continue
                }
                if case AssetDownloadError.httpStatus(let status) = failure, status == 404 || status == 410 {
                    store.discard(version: request.version)
                }
                throw failure
            }

            if case AssetDownloadError.slowConnection(let rate) = failure {
                consecutiveStalls = 0
                if totalBytesThisCycle > 0 { consecutiveFailures = 0 }
                let saved = store.current(for: request).offset
                if isDualActive && dualSourceSlowSwitches < maxDualSourceSlowSwitches {
                    dualSourceSlowSwitches += 1
                    logSourceSwitch(
                        from: activeSource.source,
                        reason: "slow-connection",
                        offset: saved,
                        extra: [
                            "bytesPerSecond": String(rate),
                            "slowSwitchCount": String(dualSourceSlowSwitches),
                        ],
                        request: request,
                        toVersion: toVersion
                    )
                    onProgress(.retrying(
                        fraction: Self.fraction(saved, of: request.expectedSize),
                        attempt: dualSourceSlowSwitches,
                        maxAttempts: maxDualSourceSlowSwitches
                    ))
                    continue
                }
                slowRecoveries += 1
                if isDualActive {
                    logSourceSwitch(
                        from: activeSource.source,
                        reason: "slow-connection-floor",
                        offset: saved,
                        extra: [
                            "bytesPerSecond": String(rate),
                            "slowRecoveryCount": String(slowRecoveries),
                        ],
                        request: request,
                        toVersion: toVersion
                    )
                }
                onProgress(.retrying(
                    fraction: Self.fraction(saved, of: request.expectedSize),
                    attempt: slowRecoveries,
                    maxAttempts: policy.maxSlowConnectionRecoveries
                ))
                if !isDualActive {
                    try await sleep(policy.delay(forRetry: 1))
                }
                continue
            }

            let saved = store.current(for: request).offset
            let percentSaved = request.expectedSize > 0 ? saved * 100 / request.expectedSize : 0
            if AssetDownloadError.isStall(failure) {
                consecutiveStalls = totalBytesThisCycle > 0 ? 1 : consecutiveStalls + 1
                log?.record(
                    stage: "download", event: "stall", level: "warning",
                    attempt: request.attemptID, from: request.fromVersion, to: toVersion,
                    detail: [
                        "source": activeSource.source.rawValue,
                        "error": failure.localizedDescription,
                        "stallSeconds": String(Int(stallTimeout)),
                        "bytesThisRequest": String(report.bytesReceived),
                        "bytesOnDisk": String(saved),
                        "consecutiveStalls": String(consecutiveStalls),
                    ]
                )
                guard consecutiveStalls <= policy.maxStallRetries else {
                    throw AssetDownloadError.stalled(
                        seconds: Int(stallTimeout.rounded()), attempts: consecutiveStalls,
                        percentComplete: percentSaved)
                }
            } else {
                consecutiveStalls = 0
            }
            if totalBytesThisCycle > 0 { consecutiveFailures = 0 }
            consecutiveFailures += 1
            totalRetries += 1
            let fraction = Self.fraction(saved, of: request.expectedSize)
            guard consecutiveFailures <= policy.maxConsecutiveFailures, totalRetries <= policy.maxTotalRetries else {
                throw AssetDownloadError.retriesExhausted(
                    retries: totalRetries - 1,
                    percentComplete: percentSaved,
                    lastError: failure.localizedDescription)
            }
            if isDualActive {
                logSourceSwitch(
                    from: activeSource.source,
                    reason: failure.localizedDescription,
                    offset: saved,
                    extra: [:],
                    request: request,
                    toVersion: toVersion
                )
            }
            onProgress(.retrying(fraction: fraction, attempt: consecutiveFailures,
                                 maxAttempts: policy.maxConsecutiveFailures))
            if !isDualActive {
                try await sleep(policy.delay(forRetry: consecutiveFailures))
            }
        }
    }

    // MARK: Helpers

    /// Two sources may be combined only when `expectedSHA256` is known and every
    /// source independently reported that exact SHA-256.
    private static func authorizedSources(for request: AssetDownloadRequest) -> [ReleaseSourceAsset] {
        var unique: [ReleaseSourceAsset] = []
        var seen: Set<UpdateSource> = []
        for candidate in request.sources {
            if seen.insert(candidate.source).inserted {
                unique.append(candidate)
            }
        }
        guard unique.count > 1 else { return unique }
        guard let expectedSHA256 = request.expectedSHA256,
              unique.allSatisfy({ $0.sha256 == expectedSHA256 }) else {
            return [unique[0]]
        }
        return unique
    }

    private func dropSource(
        _ source: UpdateSource,
        reason: String,
        offset: Int,
        from usableSources: inout [ReleaseSourceAsset],
        request: AssetDownloadRequest,
        toVersion: VersionTuple?
    ) {
        usableSources.removeAll { $0.source == source }
        let remaining = usableSources.map(\.source.rawValue).joined(separator: ",")
        transferLog.warning(
            "update download: dropping source=\(source.rawValue, privacy: .public) offset=\(offset, privacy: .public) reason=\(reason, privacy: .public) remaining=\(remaining, privacy: .public)"
        )
        log?.record(
            stage: "download",
            event: "source-dropped",
            level: "warning",
            attempt: request.attemptID,
            from: request.fromVersion,
            to: toVersion,
            detail: [
                "source": source.rawValue,
                "reason": reason,
                "offset": String(offset),
                "remainingSources": remaining.isEmpty ? "none" : remaining,
            ]
        )
    }

    private func logSourceSwitch(
        from source: UpdateSource,
        reason: String,
        offset: Int,
        extra: [String: String],
        request: AssetDownloadRequest,
        toVersion: VersionTuple?
    ) {
        var detail = extra
        detail["fromSource"] = source.rawValue
        detail["reason"] = reason
        detail["offset"] = String(offset)
        transferLog.warning(
            "update download: re-racing from offset=\(offset, privacy: .public) after \(source.rawValue, privacy: .public) \(reason, privacy: .public)"
        )
        log?.record(
            stage: "download",
            event: "source-switch",
            level: "warning",
            attempt: request.attemptID,
            from: request.fromVersion,
            to: toVersion,
            detail: detail
        )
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
