import Foundation

/// How one HTTP attempt ended.
struct RangeAttemptReport: Sendable {
    /// What the attempt did to the part file.
    enum Mode: Sendable {
        /// Failed before a usable response; the file is untouched.
        case none
        /// Appended after the bytes already on disk (a `206`).
        case append
        /// Truncated and rewrote from the start (a `200`).
        case fromStart
    }

    enum End: Sendable {
        /// The response body ended normally. The file may still be short.
        case streamEnded
        /// The server contradicted the partial; discard it and ask again from zero.
        case restartFromZero(String)
        case failed(any Error)
    }

    var end: End
    var mode: Mode
    /// Bytes written to the part file by this attempt.
    var bytesReceived: Int
}

/// One `URLSession` request for an asset (the whole file, or `Range: bytes=N-`),
/// streamed straight into the part file so every received byte survives a drop.
enum RangeTransfer {
    static func attempt(
        url: URL,
        partFile: URL,
        offset: Int,
        expectedSize: Int,
        etag: String?,
        lastModified: String?,
        stallTimeout: TimeInterval,
        minimumBytesPerSecond: Double?,
        log: UpdateLog?,
        source: UpdateSource? = nil,
        attemptID: String? = nil,
        fromVersion: VersionTuple? = nil,
        toVersion: VersionTuple? = nil,
        rejectFullBodyWhenResuming: Bool = false,
        onValidators: @escaping @Sendable (_ etag: String?, _ lastModified: String?) -> Void,
        onBytes: @escaping @Sendable (_ totalBytesOnDisk: Int) -> Void
    ) async -> RangeAttemptReport {
        var request = URLRequest(url: url)
        request.cachePolicy = .reloadIgnoringLocalCacheData
        // Byte ranges address the stored representation; a content-encoded transfer
        // would make offsets meaningless.
        request.setValue("identity", forHTTPHeaderField: "Accept-Encoding")
        if offset > 0 {
            request.setValue("bytes=\(offset)-", forHTTPHeaderField: "Range")
            if let validator = RangeResponseRules.ifRangeValidator(etag: etag, lastModified: lastModified) {
                request.setValue(validator, forHTTPHeaderField: "If-Range")
            }
        }

        let delegate = RangeAttemptDelegate(
            partFile: partFile, offset: offset, expectedSize: expectedSize,
            etag: etag, lastModified: lastModified, stallTimeout: stallTimeout,
            minimumBytesPerSecond: minimumBytesPerSecond, log: log,
            source: source, attemptID: attemptID, fromVersion: fromVersion, toVersion: toVersion,
            rejectFullBodyWhenResuming: rejectFullBodyWhenResuming,
            onValidators: onValidators, onBytes: onBytes)
        let configuration = URLSessionConfiguration.ephemeral
        // The delegate's own no-data watchdog fires at `stallTimeout` and reports the
        // stall by name; URLSession's idle timeout is only a backstop behind it.
        configuration.timeoutIntervalForRequest = stallTimeout * 2
        configuration.waitsForConnectivity = false
        // Each attempt owns its session; cancelling a degraded connection must not
        // return it to a shared pool for the Range retry to reuse.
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

private final class RangeAttemptDelegate: NSObject, URLSessionDataDelegate, @unchecked Sendable {
    private let partFile: URL
    private let offset: Int
    private let expectedSize: Int
    private let storedETag: String?
    private let storedLastModified: String?
    private let onValidators: @Sendable (String?, String?) -> Void
    private let onBytes: @Sendable (Int) -> Void
    private let stallTimeout: TimeInterval
    private let minimumBytesPerSecond: Double?
    private let log: UpdateLog?
    private let source: UpdateSource?
    private let attemptID: String?
    private let fromVersion: VersionTuple?
    private let toVersion: VersionTuple?
    private let rejectFullBodyWhenResuming: Bool
    private var slowRate: Int?
    private var writeSeconds: TimeInterval = 0
    private var progressSeconds: TimeInterval = 0

    private let lock = NSLock()
    private var handle: FileHandle?
    private var mode = RangeAttemptReport.Mode.none
    private var decidedEnd: RangeAttemptReport.End?
    private var received = 0
    private var base = 0
    private var continuation: CheckedContinuation<RangeAttemptReport, Never>?
    private var session: URLSession?
    private var watchdog: DispatchSourceTimer?
    /// When this request last made progress: started, got its response, or
    /// received bytes. Monotonic (`systemUptime`).
    private var lastActivity: TimeInterval = 0
    /// Throughput is measured only once the response is in, so connection setup
    /// and redirects never count as a slow body.
    private var responseStarted = false
    private var windowStarted: TimeInterval = 0
    private var windowBytes = 0

    init(
        partFile: URL, offset: Int, expectedSize: Int, etag: String?, lastModified: String?,
        stallTimeout: TimeInterval,
        minimumBytesPerSecond: Double?, log: UpdateLog?,
        source: UpdateSource?, attemptID: String?, fromVersion: VersionTuple?, toVersion: VersionTuple?,
        rejectFullBodyWhenResuming: Bool,
        onValidators: @escaping @Sendable (String?, String?) -> Void,
        onBytes: @escaping @Sendable (Int) -> Void
    ) {
        self.partFile = partFile
        self.offset = offset
        self.expectedSize = expectedSize
        self.storedETag = etag
        self.storedLastModified = lastModified
        self.onValidators = onValidators
        self.onBytes = onBytes
        self.stallTimeout = stallTimeout
        self.minimumBytesPerSecond = minimumBytesPerSecond
        self.log = log
        self.source = source
        self.attemptID = attemptID
        self.fromVersion = fromVersion
        self.toVersion = toVersion
        self.rejectFullBodyWhenResuming = rejectFullBodyWhenResuming
    }

    func start(
        task: URLSessionDataTask, session: URLSession,
        continuation: CheckedContinuation<RangeAttemptReport, Never>
    ) {
        lock.lock()
        self.continuation = continuation
        self.session = session
        lastActivity = ProcessInfo.processInfo.systemUptime
        lock.unlock()
        startWatchdog(task: task)
        task.resume()
    }

    // MARK: URLSessionDataDelegate

    func urlSession(
        _ session: URLSession, dataTask: URLSessionDataTask, didReceive response: URLResponse,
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
            contentLength: headerLength ?? expectedLength)
        let decision = RangeResponseRules.decide(
            info, offset: offset, expectedSize: expectedSize,
            storedETag: storedETag, storedLastModified: storedLastModified)
        do {
            switch decision {
            case .append:
                try open(truncatingTo: offset)
                setMode(.append, base: offset)
                // Capture this source's validators the first time it contributes
                // via a 206 (for example after a cross-source switch).
                if storedETag == nil && storedLastModified == nil && (info.etag != nil || info.lastModified != nil) {
                    onValidators(info.etag, info.lastModified)
                }
            case .writeFromStart:
                if rejectFullBodyWhenResuming && offset > 0 {
                    decide(.restartFromZero("server returned 200 instead of 206 at offset \(offset)"))
                    completionHandler(.cancel)
                    return
                }
                try open(truncatingTo: 0)
                setMode(.fromStart, base: 0)
                onValidators(info.etag, info.lastModified)
            case .restartFromZero(let reason):
                decide(.restartFromZero(reason))
                completionHandler(.cancel)
                return
            case .retryable(let status), .fatal(let status):
                decide(.failed(AssetDownloadError.httpStatus(status)))
                completionHandler(.cancel)
                return
            }
        } catch {
            decide(.failed(AssetDownloadError.storage(error.localizedDescription)))
            completionHandler(.cancel)
            return
        }
        beginThroughputWindow()
        completionHandler(.allow)
    }

    func urlSession(_ session: URLSession, dataTask: URLSessionDataTask, didReceive data: Data) {
        lock.lock()
        guard decidedEnd == nil, let handle else {
            lock.unlock()
            return
        }
        do {
            let writeStart = ProcessInfo.processInfo.systemUptime
            try handle.write(contentsOf: data)
            writeSeconds += ProcessInfo.processInfo.systemUptime - writeStart
            lastActivity = ProcessInfo.processInfo.systemUptime
            received += data.count
            let total = base + received
            lock.unlock()
            let progressStart = ProcessInfo.processInfo.systemUptime
            onBytes(total)
            lock.lock()
            progressSeconds += ProcessInfo.processInfo.systemUptime - progressStart
            lock.unlock()
        } catch {
            decidedEnd = .failed(AssetDownloadError.storage(error.localizedDescription))
            lock.unlock()
            dataTask.cancel()
        }
    }

    func urlSession(_ session: URLSession, task: URLSessionTask, didCompleteWithError error: (any Error)?) {
        lock.lock()
        try? handle?.close()
        handle = nil
        let end = decidedEnd ?? (error.map { .failed($0) } ?? .streamEnded)
        let report = RangeAttemptReport(end: end, mode: mode, bytesReceived: received)
        let pending = continuation
        continuation = nil
        watchdog?.cancel()
        watchdog = nil
        let toInvalidate = self.session
        self.session = nil
        lock.unlock()
        toInvalidate?.finishTasksAndInvalidate()
        pending?.resume(returning: report)
    }

    // Metrics arrive after cancellation, when the negotiated protocol is available.
    func urlSession(_ session: URLSession, task: URLSessionTask, didFinishCollecting metrics: URLSessionTaskMetrics) {
        lock.lock()
        let rate = slowRate
        let writes = writeSeconds
        let progress = progressSeconds
        lock.unlock()
        guard let rate else { return }
        for (index, transaction) in metrics.transactionMetrics.enumerated() {
            func duration(_ start: Date?, _ end: Date?) -> String {
                guard let start, let end else { return "unavailable" }
                return String(end.timeIntervalSince(start))
            }
            var detail = [
                "bytesPerSecond": String(rate),
                "protocol": transaction.networkProtocolName ?? "unavailable",
                "reusedConnection": String(transaction.isReusedConnection),
                "transaction": String(index), "redirects": String(metrics.redirectCount),
                "host": transaction.request.url?.host ?? "unavailable",
                "connectSeconds": duration(transaction.connectStartDate, transaction.connectEndDate),
                "tlsSeconds": duration(transaction.secureConnectionStartDate,
                                       transaction.secureConnectionEndDate),
                "responseWaitSeconds": duration(transaction.requestEndDate,
                                                transaction.responseStartDate),
                "writeSeconds": String(writes), "progressSeconds": String(progress),
            ]
            if let source { detail["source"] = source.rawValue }
            log?.record(stage: "download", event: "slow-connection", level: "warning",
                        attempt: attemptID, from: fromVersion, to: toVersion, detail: detail)
        }
    }

    // MARK: Helpers

    /// One timer per request watches two things:
    ///
    /// - **Stall:** no bytes (and no response) for `stallTimeout`, from the moment
    ///   the request starts. Healthy transfers of the release asset deliver a chunk
    ///   every few milliseconds (worst gap measured: 0.31 s), and even a degraded
    ///   CDN connection trickling at 10–45 KB/s never went more than about 7 s
    ///   without a byte, so 30 s of silence in production is never a slow-but-alive
    ///   download.
    /// - **Slow body:** URLSession's idle timeout resets whenever bytes arrive, so a
    ///   connection trickling below `minimumBytesPerSecond` needs a monotonic
    ///   measurement window (`stallTimeout` long) to trigger a Range retry on a new
    ///   session. Skipped when `minimumBytesPerSecond` is `nil`.
    private func startWatchdog(task: URLSessionDataTask) {
        let timer = DispatchSource.makeTimerSource(queue: .global(qos: .utility))
        let tick = min(max(stallTimeout / 4, 0.05), 1)
        timer.schedule(deadline: .now() + tick, repeating: tick)
        timer.setEventHandler { [weak self, weak task] in
            guard let self, let task else { return }
            self.checkWatchdog(task: task)
        }
        lock.lock()
        watchdog = timer
        timer.resume()
        lock.unlock()
    }

    private func beginThroughputWindow() {
        lock.lock()
        let now = ProcessInfo.processInfo.systemUptime
        lastActivity = now
        responseStarted = true
        windowStarted = now
        windowBytes = received
        lock.unlock()
    }

    private func checkWatchdog(task: URLSessionDataTask) {
        lock.lock()
        guard continuation != nil, decidedEnd == nil else { lock.unlock(); return }
        let now = ProcessInfo.processInfo.systemUptime
        var abandon = false
        if now - lastActivity >= stallTimeout {
            // Record the cause before cancelling: URLSession reports .cancelled, but
            // the retry loop must tell a stall from user cancellation.
            decidedEnd = .failed(AssetDownloadError.noDataReceived(seconds: Int(stallTimeout.rounded())))
            abandon = true
        } else if let minimum = minimumBytesPerSecond, responseStarted, now - windowStarted >= stallTimeout {
            let elapsed = now - windowStarted
            let rate = Double(received - windowBytes) / max(elapsed, 0.001)
            let complete = expectedSize > 0 && base + received >= expectedSize
            if rate < minimum && !complete {
                slowRate = Int(rate)
                decidedEnd = .failed(AssetDownloadError.slowConnection(bytesPerSecond: Int(rate)))
                abandon = true
            }
            windowStarted = now
            windowBytes = received
        }
        lock.unlock()
        if abandon { task.cancel() }
    }

    private func decide(_ end: RangeAttemptReport.End) {
        lock.lock()
        if decidedEnd == nil { decidedEnd = end }
        lock.unlock()
    }

    private func setMode(_ mode: RangeAttemptReport.Mode, base: Int) {
        lock.lock()
        self.mode = mode
        self.base = base
        lock.unlock()
    }

    /// Open the part file for writing, positioned at `length` with anything after it
    /// cut off (the file is the source of truth for how many bytes we hold).
    private func open(truncatingTo length: Int) throws {
        let handle = try FileHandle(forWritingTo: partFile)
        try handle.truncate(atOffset: UInt64(length))
        try handle.seek(toOffset: UInt64(length))
        lock.lock()
        self.handle = handle
        lock.unlock()
    }
}
