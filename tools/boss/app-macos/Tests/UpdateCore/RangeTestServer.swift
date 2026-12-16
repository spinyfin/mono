import Darwin
import Foundation

/// A minimal loopback HTTP/1.1 server for download tests: one request per
/// connection, and the ability to cut a response off part-way through its body (the
/// failure a dropped Wi-Fi link produces) after promising the full `Content-Length`.
final class RangeTestServer: @unchecked Sendable {
    struct Request: Equatable, Sendable {
        let path: String
        /// Lower-cased header names.
        let headers: [String: String]
        var range: String? { headers["range"] }
        var ifRange: String? { headers["if-range"] }

        /// First byte of a `Range: bytes=N-` or `Range: bytes=N-M` request.
        var rangeStart: Int? {
            guard let range, range.hasPrefix("bytes=") else { return nil }
            return Int(range.dropFirst("bytes=".count).prefix { $0.isNumber })
        }

        /// End byte of a bounded `Range: bytes=N-M` request, or `nil` for `bytes=N-`.
        var rangeEnd: Int? {
            guard let range, range.hasPrefix("bytes=") else { return nil }
            let spec = range.dropFirst("bytes=".count)
            guard let dash = spec.firstIndex(of: "-") else { return nil }
            let tail = spec[spec.index(after: dash)...]
            guard !tail.isEmpty else { return nil }
            return Int(tail.prefix { $0.isNumber })
        }
    }

    struct Response: Sendable {
        var status = 200
        var headers: [String: String] = [:]
        var body = Data()
        /// Send only this many body bytes, then close the connection.
        var dropAfter: Int?
        var chunkSize = 8 * 1024
        var chunkDelayMicroseconds: UInt32 = 300
        /// Send this prefix at full speed before applying the per-chunk delay.
        var unpacedPrefix = 0
        /// Send only this many body bytes, then go silent with the connection held
        /// open until the client gives up on it: the stall a wedged CDN connection
        /// produces.
        var stallAfter: Int?
        /// Accept the request and never send a response at all.
        var stallBeforeResponse = false
    }

    /// Called once per request with the request's 0-based index.
    typealias Handler = @Sendable (Request, Int) -> Response

    private let handler: Handler
    private let listenFD: Int32
    private let lock = NSLock()
    private var seen: [Request] = []
    private var stopped = false
    let port: UInt16

    var requests: [Request] {
        lock.lock(); defer { lock.unlock() }
        return seen
    }

    func url(path: String = "/boss-v1.0.28/Boss-1.0.28.zip") -> URL {
        URL(string: "http://127.0.0.1:\(port)\(path)")!
    }

    init(handler: @escaping Handler) throws {
        self.handler = handler
        let fd = socket(AF_INET, SOCK_STREAM, 0)
        guard fd >= 0 else { throw POSIXError(.EIO) }
        var yes: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &yes, socklen_t(MemoryLayout<Int32>.size))
        var address = sockaddr_in()
        address.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
        address.sin_family = sa_family_t(AF_INET)
        address.sin_port = 0
        address.sin_addr = in_addr(s_addr: UInt32(INADDR_LOOPBACK).bigEndian)
        let bound = withUnsafePointer(to: &address) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                bind(fd, $0, socklen_t(MemoryLayout<sockaddr_in>.size))
            }
        }
        guard bound == 0, listen(fd, 16) == 0 else {
            close(fd)
            throw POSIXError(.EADDRNOTAVAIL)
        }
        var assigned = sockaddr_in()
        var length = socklen_t(MemoryLayout<sockaddr_in>.size)
        _ = withUnsafeMutablePointer(to: &assigned) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { getsockname(fd, $0, &length) }
        }
        self.listenFD = fd
        self.port = UInt16(bigEndian: assigned.sin_port)
        Thread.detachNewThread { [self] in acceptLoop() }
    }

    func stop() {
        lock.lock()
        let alreadyStopped = stopped
        stopped = true
        lock.unlock()
        guard !alreadyStopped else { return }
        shutdown(listenFD, SHUT_RDWR)
        close(listenFD)
    }

    deinit { stop() }

    // MARK: Serving

    private func acceptLoop() {
        while true {
            let client = accept(listenFD, nil, nil)
            if client < 0 { return }
            var yes: Int32 = 1
            setsockopt(client, SOL_SOCKET, SO_NOSIGPIPE, &yes, socklen_t(MemoryLayout<Int32>.size))
            DispatchQueue.global().async { [self] in serve(client) }
        }
    }

    private func serve(_ client: Int32) {
        defer { close(client) }
        guard let request = readRequest(from: client) else { return }
        lock.lock()
        let index = seen.count
        seen.append(request)
        lock.unlock()

        let response = handler(request, index)
        if response.stallBeforeResponse {
            holdOpenUntilClientCloses(client)
            return
        }
        var head = "HTTP/1.1 \(response.status) \(Self.reason(response.status))\r\n"
        var headers = response.headers
        if headers["Content-Length"] == nil { headers["Content-Length"] = String(response.body.count) }
        headers["Connection"] = "close"
        for (name, value) in headers { head += "\(name): \(value)\r\n" }
        head += "\r\n"
        guard send(head.data(using: .utf8)!, to: client) else { return }
        let limit = response.dropAfter ?? response.stallAfter
        let sendable = Data(limit.map { response.body.prefix($0) } ?? response.body[...])
        // Paced like a real link rather than one burst: URLSession hands the delegate
        // what it has read so far, so a drop only loses the bytes still in flight.
        var offset = 0
        while offset < sendable.count {
            let end = min(offset + response.chunkSize, sendable.count)
            guard send(sendable.subdata(in: offset..<end), to: client) else { return }
            offset = end
            if offset >= response.unpacedPrefix, response.chunkDelayMicroseconds > 0 {
                usleep(response.chunkDelayMicroseconds)
            }
        }
        // Hold the connection open briefly before cutting it, so URLSession has time to
        // hand the delegate everything already on the wire (it can otherwise discard
        // the unread tail of a body when the connection is reset under it).
        if response.dropAfter != nil { usleep(250_000) }
        if response.stallAfter != nil { holdOpenUntilClientCloses(client) }
        shutdown(client, SHUT_RDWR)
    }

    /// Block without sending anything until the client closes the connection (or a
    /// 60 s safety limit passes, so a broken test cannot pin a thread forever).
    private func holdOpenUntilClientCloses(_ client: Int32) {
        var limit = timeval(tv_sec: 60, tv_usec: 0)
        setsockopt(client, SOL_SOCKET, SO_RCVTIMEO, &limit, socklen_t(MemoryLayout<timeval>.size))
        var scratch = [UInt8](repeating: 0, count: 1024)
        while recv(client, &scratch, scratch.count, 0) > 0 {}
    }

    private func readRequest(from client: Int32) -> Request? {
        var buffer = Data()
        var chunk = [UInt8](repeating: 0, count: 4096)
        while buffer.range(of: Data("\r\n\r\n".utf8)) == nil {
            let count = recv(client, &chunk, chunk.count, 0)
            if count <= 0 { return nil }
            buffer.append(chunk, count: count)
            if buffer.count > 64 * 1024 { return nil }
        }
        guard let text = String(data: buffer, encoding: .utf8) else { return nil }
        let lines = text.components(separatedBy: "\r\n")
        let requestLine = lines[0].split(separator: " ")
        guard requestLine.count >= 2 else { return nil }
        var headers: [String: String] = [:]
        for line in lines.dropFirst() {
            guard let colon = line.firstIndex(of: ":") else { continue }
            let name = line[..<colon].lowercased()
            headers[name] = line[line.index(after: colon)...].trimmingCharacters(in: .whitespaces)
        }
        return Request(path: String(requestLine[1]), headers: headers)
    }

    private func send(_ data: Data, to client: Int32) -> Bool {
        var sent = 0
        return data.withUnsafeBytes { raw -> Bool in
            while sent < data.count {
                let written = Darwin.send(client, raw.baseAddress! + sent, data.count - sent, 0)
                if written <= 0 { return false }
                sent += written
            }
            return true
        }
    }

    private static func reason(_ status: Int) -> String {
        switch status {
        case 200: return "OK"
        case 206: return "Partial Content"
        case 403: return "Forbidden"
        case 404: return "Not Found"
        case 416: return "Range Not Satisfiable"
        case 503: return "Service Unavailable"
        default: return "Status"
        }
    }
}

/// A fake release host: serves `payload` with a strong `ETag` and byte-range
/// support, modelled on GitHub's release-asset CDN. Knobs let a test make the host
/// drop connections, change the artifact, ignore `If-Range` (as the real CDN does),
/// or corrupt the bytes it sends.
final class FakeReleaseHost: @unchecked Sendable {
    private let lock = NSLock()
    private var currentPayload: Data
    private var currentETag: String
    private var currentHonorsIfRange: Bool
    private var drops: [Int?]
    private var currentCorruptsFromOffset: Int?
    private var rangedCorruptsFromOffset: Int?
    private var notSatisfiableRemaining = 0
    private var statusOverride: (status: Int, remaining: Int)?
    private var defaultChunkSize = 8 * 1024
    private var defaultChunkDelayMicroseconds: UInt32 = 300
    private var perRequestChunkDelays: [UInt32?] = []
    private var defaultUnpacedPrefix = 0
    private var perRequestStallAfter: [Int?] = []
    private var perRequestStallBeforeResponse: [Bool] = []
    private var currentLastModified: String?
    private var advertisedTotalOverride: Int?
    private var rangeStartBias = 0
    private var currentIgnoresRange = false
    private(set) var server: RangeTestServer!

    init(
        payload: Data,
        etag: String = "\"v1\"",
        lastModified: String? = nil,
        honorsIfRange: Bool = true,
        drops: [Int?] = [],
        chunkSize: Int = 8 * 1024,
        chunkDelayMicroseconds: UInt32 = 300
    ) throws {
        currentPayload = payload
        currentETag = etag
        currentLastModified = lastModified
        currentHonorsIfRange = honorsIfRange
        self.drops = drops
        self.defaultChunkSize = chunkSize
        self.defaultChunkDelayMicroseconds = chunkDelayMicroseconds
        server = try RangeTestServer { [unowned self] request, index in respond(to: request, index: index) }
    }

    var url: URL { server.url() }
    func url(path: String) -> URL { server.url(path: path) }
    var requests: [RangeTestServer.Request] { server.requests }

    /// Serve a different artifact from now on.
    func publish(payload: Data, etag: String) {
        lock.lock(); defer { lock.unlock() }
        currentPayload = payload
        currentETag = etag
    }

    /// Per-request chunk delay overrides by 0-based request index (`nil` = use default).
    func setChunkDelays(_ delays: [UInt32?], defaultDelay: UInt32? = nil, unpacedPrefix: Int = 0) {
        lock.lock(); defer { lock.unlock() }
        perRequestChunkDelays = delays
        if let defaultDelay { defaultChunkDelayMicroseconds = defaultDelay }
        defaultUnpacedPrefix = unpacedPrefix
    }

    /// Per-request mid-body stall overrides by 0-based request index.
    func setStallsAfter(_ stalls: [Int?]) {
        lock.lock(); defer { lock.unlock() }
        perRequestStallAfter = stalls
    }

    /// Per-request stall-before-response overrides by 0-based request index.
    func setStallBeforeResponse(_ flags: [Bool]) {
        lock.lock(); defer { lock.unlock() }
        perRequestStallBeforeResponse = flags
    }

    /// Report a wrong total size in `Content-Range` / `Content-Length`.
    func setAdvertisedTotalOverride(_ total: Int?) {
        lock.lock(); defer { lock.unlock() }
        advertisedTotalOverride = total
    }

    /// Shift the reported `Content-Range` start byte to simulate a wrong-range response.
    func setRangeStartBias(_ bias: Int) {
        lock.lock(); defer { lock.unlock() }
        rangeStartBias = bias
    }

    /// Ignore `Range` headers and always respond `200 OK`.
    func setIgnoresRange(_ ignore: Bool) {
        lock.lock(); defer { lock.unlock() }
        currentIgnoresRange = ignore
    }

    /// Per-request body caps by request index (`nil` = serve it all); requests past
    /// the end of the list are served in full.
    func setDrops(_ drops: [Int?]) {
        lock.lock(); defer { lock.unlock() }
        self.drops = drops
    }

    /// Cap the body of every request from now on.
    func setDropsForever(after bytes: Int) {
        lock.lock(); defer { lock.unlock() }
        drops = Array(repeating: bytes, count: 1000)
    }

    /// Overwrite the bytes at and after `offset` in every response with garbage.
    func corrupt(fromOffset offset: Int?) {
        lock.lock(); defer { lock.unlock() }
        currentCorruptsFromOffset = offset
    }

    /// Like `corrupt(fromOffset:)`, but only for ranged (resume) responses.
    func corruptWhenRanged(fromOffset offset: Int?) {
        lock.lock(); defer { lock.unlock() }
        rangedCorruptsFromOffset = offset
    }

    /// Answer the next `times` ranged requests with `416`.
    func rejectNextRangeRequests(times: Int) {
        lock.lock(); defer { lock.unlock() }
        notSatisfiableRemaining = times
    }

    /// Answer the next `times` requests (all of them when `nil`) with a bare `status`.
    func failRequests(withStatus status: Int, times: Int? = nil) {
        lock.lock(); defer { lock.unlock() }
        statusOverride = (status, times ?? Int.max)
    }

    private func respond(to request: RangeTestServer.Request, index: Int) -> RangeTestServer.Response {
        lock.lock(); defer { lock.unlock() }
        if index < perRequestStallBeforeResponse.count, perRequestStallBeforeResponse[index] {
            return .init(stallBeforeResponse: true)
        }
        if let override = statusOverride, override.remaining > 0 {
            statusOverride = (override.status, override.remaining - 1)
            return .init(status: override.status, body: Data("nope".utf8))
        }
        var payload = currentPayload
        let total = payload.count
        let advertisedTotal = advertisedTotalOverride ?? total
        let drop = index < drops.count ? drops[index] : nil
        let stallAfter = index < perRequestStallAfter.count ? perRequestStallAfter[index] : nil
        let delay = (index < perRequestChunkDelays.count ? perRequestChunkDelays[index] : nil)
            ?? defaultChunkDelayMicroseconds
        let validatorMatches = request.ifRange.map { $0 == currentETag || $0 == currentLastModified } ?? true
        let wantsRange = !currentIgnoresRange && request.rangeStart != nil && (currentHonorsIfRange ? validatorMatches : true)

        if request.rangeStart != nil, notSatisfiableRemaining > 0 {
            notSatisfiableRemaining -= 1
            return .init(status: 416, headers: ["Content-Range": "bytes */\(advertisedTotal)"])
        }
        var headers = ["ETag": currentETag, "Accept-Ranges": "bytes"]
        if let lastModified = currentLastModified {
            headers["Last-Modified"] = lastModified
        }
        var start = 0
        var end = total - 1
        var status = 200
        if wantsRange, let requested = request.rangeStart {
            guard requested < total else {
                return .init(status: 416, headers: ["Content-Range": "bytes */\(advertisedTotal)"])
            }
            start = requested
            end = request.rangeEnd.map { min($0, total - 1) } ?? (total - 1)
            guard start <= end else {
                return .init(status: 416, headers: ["Content-Range": "bytes */\(advertisedTotal)"])
            }
            status = 206
            let reportedStart = max(0, start + rangeStartBias)
            headers["Content-Range"] = "bytes \(reportedStart)-\(end)/\(advertisedTotal)"
        } else if advertisedTotalOverride != nil {
            headers["Content-Length"] = String(advertisedTotal)
        }
        let corruptFromOffset = status == 206 ? (rangedCorruptsFromOffset ?? currentCorruptsFromOffset) : currentCorruptsFromOffset
        if let corruptFrom = corruptFromOffset {
            for position in max(corruptFrom, start)..<total { payload[position] = ~payload[position] }
        }
        let body = status == 206 && total > 0
            ? Data(payload[start...end])
            : Data(payload.suffix(from: start))
        return .init(
            status: status,
            headers: headers,
            body: body,
            dropAfter: drop,
            chunkSize: defaultChunkSize,
            chunkDelayMicroseconds: delay,
            unpacedPrefix: defaultUnpacedPrefix,
            stallAfter: stallAfter
        )
    }
}
