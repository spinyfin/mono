import Darwin
import Foundation

/// Payload written to `<pidPath>.handoff` while `EngineProcessController` stops
/// an existing engine and launches its replacement.
///
/// Mirrors Rust's `boss_client::EngineHandoffMarker` schema one-for-one.
struct EngineHandoffPayload: Codable, Equatable, Sendable {
    let appPID: UInt32
    let replacingPID: UInt32?
    let handoffToken: String
    let socketPath: String
    let expiresAtEpochMs: Int64

    enum CodingKeys: String, CodingKey {
        case appPID = "app_pid"
        case replacingPID = "replacing_pid"
        case handoffToken = "handoff_token"
        case socketPath = "socket_path"
        case expiresAtEpochMs = "expires_at_epoch_ms"
    }
}

/// Exclusive-locked, bounded-lifetime marker coordinating an app-driven engine
/// upgrade or restart handoff with `boss` / `bossctl` CLI auto-start.
///
/// The marker is created in a sibling temp file with `O_CLOEXEC`, locked with
/// `flock(LOCK_EX | LOCK_NB)`, populated with JSON, synced, and atomically
/// renamed onto `<pidPath>.handoff`. Readers verify both `LOCK_EX` contention
/// (so a crashed app releases the marker immediately on fd teardown) and
/// `expires_at_epoch_ms` (so a hung-but-alive app cannot stall CLI auto-start
/// indefinitely).
final class EngineHandoffGuard {
    static let featureFlagName = "engine_upgrade_handoff_gate"
    static let tokenEnvironmentKey = "BOSS_ENGINE_HANDOFF_TOKEN"
    static let defaultTTL: TimeInterval = 60
    static let bazelRunTTL: TimeInterval = 150

    let path: String
    let payload: EngineHandoffPayload
    private var fd: Int32
    private let dev: dev_t
    private let ino: ino_t

    private init(path: String, payload: EngineHandoffPayload, fd: Int32, dev: dev_t, ino: ino_t) {
        self.path = path
        self.payload = payload
        self.fd = fd
        self.dev = dev
        self.ino = ino
    }

    deinit {
        release()
    }

    /// Read `engine_upgrade_handoff_gate` from `<stateRoot>/feature-flags.toml`.
    /// Missing or unreadable files fall back to the registry default (`true`).
    static func isGateEnabled(featureFlagsPath: String) -> Bool {
        guard let contents = try? String(contentsOfFile: featureFlagsPath, encoding: .utf8) else {
            return true
        }
        return parseBoolFlag(contents: contents, flagName: featureFlagName) ?? true
    }

    static func parseBoolFlag(contents: String, flagName: String) -> Bool? {
        for rawLine in contents.split(omittingEmptySubsequences: false, whereSeparator: \.isNewline) {
            let uncommented = rawLine.split(separator: "#", maxSplits: 1, omittingEmptySubsequences: false).first ?? ""
            let line = uncommented.trimmingCharacters(in: .whitespaces)
            guard !line.isEmpty, let eqIndex = line.firstIndex(of: "=") else {
                continue
            }
            let rawKey = line[..<eqIndex]
                .trimmingCharacters(in: .whitespaces)
                .trimmingCharacters(in: CharacterSet(charactersIn: "\"'"))
            guard rawKey == flagName else {
                continue
            }
            let rawValue = line[line.index(after: eqIndex)...]
                .trimmingCharacters(in: .whitespaces)
                .lowercased()
            if rawValue == "false" {
                return false
            }
            if rawValue == "true" {
                return true
            }
        }
        return nil
    }

    static func acquire(
        handoffPath: String,
        socketPath: String,
        replacingPID: pid_t?,
        ttl: TimeInterval
    ) throws -> EngineHandoffGuard {
        let directory = URL(fileURLWithPath: handoffPath).deletingLastPathComponent()
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)

        // Stable inode shared with engine startup. Hold only through publication,
        // never while waiting for the replacement child to start.
        let publicationFD = Darwin.open("\(handoffPath).lock", O_CREAT | O_RDWR | O_CLOEXEC, 0o600)
        guard publicationFD >= 0 else {
            throw posixError("failed to open handoff publication lock")
        }
        defer { _ = Darwin.close(publicationFD) }
        guard flock(publicationFD, LOCK_EX) == 0 else {
            throw posixError("failed to acquire handoff publication lock")
        }

        let nowMs = Int64((Date().timeIntervalSince1970 * 1000.0).rounded())
        let ttlMs = Int64((max(0.05, ttl) * 1000.0).rounded())
        let replacing: UInt32? = replacingPID.flatMap { $0 > 1 ? UInt32($0) : nil }
        let payload = EngineHandoffPayload(
            appPID: UInt32(getpid()),
            replacingPID: replacing,
            handoffToken: UUID().uuidString,
            socketPath: socketPath,
            expiresAtEpochMs: nowMs + ttlMs
        )
        let data = try JSONEncoder().encode(payload)

        let tempPath = "\(handoffPath).tmp.\(getpid()).\(UUID().uuidString)"
        let fd = Darwin.open(tempPath, O_CREAT | O_EXCL | O_RDWR | O_CLOEXEC, 0o600)
        guard fd >= 0 else {
            throw posixError("failed to create temp handoff marker \(tempPath)")
        }

        do {
            guard flock(fd, LOCK_EX | LOCK_NB) == 0 else {
                throw posixError("failed to lock temp handoff marker \(tempPath)")
            }
            try writeAll(fd: fd, data: data)
            guard Darwin.fsync(fd) == 0 else {
                throw posixError("failed to sync temp handoff marker \(tempPath)")
            }

            var heldStat = Darwin.stat()
            guard Darwin.fstat(fd, &heldStat) == 0 else {
                throw posixError("failed to stat temp handoff marker \(tempPath)")
            }
            guard Darwin.rename(tempPath, handoffPath) == 0 else {
                throw posixError("failed to publish handoff marker \(handoffPath)")
            }
            return EngineHandoffGuard(
                path: handoffPath,
                payload: payload,
                fd: fd,
                dev: heldStat.st_dev,
                ino: heldStat.st_ino
            )
        } catch {
            _ = Darwin.unlink(tempPath)
            _ = flock(fd, LOCK_UN)
            _ = Darwin.close(fd)
            throw error
        }
    }

    func release() {
        guard fd >= 0 else { return }
        let heldFD = fd
        fd = -1

        var pathStat = Darwin.stat()
        if Darwin.lstat(path, &pathStat) == 0,
           pathStat.st_dev == dev,
           pathStat.st_ino == ino
        {
            _ = Darwin.unlink(path)
        }
        _ = flock(heldFD, LOCK_UN)
        _ = Darwin.close(heldFD)
    }

    private static func writeAll(fd: Int32, data: Data) throws {
        try data.withUnsafeBytes { rawBuffer in
            guard let base = rawBuffer.baseAddress else { return }
            var written = 0
            while written < rawBuffer.count {
                let rc = Darwin.write(fd, base.advanced(by: written), rawBuffer.count - written)
                if rc < 0 {
                    if errno == EINTR { continue }
                    throw posixError("failed to write handoff marker")
                }
                if rc == 0 {
                    throw NSError(
                        domain: "Boss.EngineHandoffGuard",
                        code: Int(EIO),
                        userInfo: [NSLocalizedDescriptionKey: "short write to handoff marker"]
                    )
                }
                written += rc
            }
        }
    }

    private static func posixError(_ context: String) -> NSError {
        let code = errno
        let detail = String(cString: strerror(code))
        return NSError(
            domain: "Boss.EngineHandoffGuard",
            code: Int(code),
            userInfo: [NSLocalizedDescriptionKey: "\(context): \(detail)"]
        )
    }
}
