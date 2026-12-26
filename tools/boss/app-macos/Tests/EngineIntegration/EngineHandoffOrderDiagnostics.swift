import Darwin
import Foundation

/// Collects the order of events across the upgrade-handoff gap and renders it as
/// one `ENGINE_HANDOFF_ORDER_DIAG` line, printed only when the test fails.
final class EngineHandoffOrderDiagnostics: @unchecked Sendable {
    private let lock = NSLock()
    private let auditPath: String
    private let pidPath: String
    private var cliExitedAt: Date?
    private var appStartAt: Date?
    private var appStartFound = "not-attempted"
    private var appStartResult = "not-attempted"

    init(auditPath: String, pidPath: String) {
        self.auditPath = auditPath
        self.pidPath = pidPath
    }

    func cliExited() {
        lock.withLock { cliExitedAt = Date() }
    }

    /// Call immediately before launching the app's engine.
    func appEngineStarting() {
        let pid = cliEngineStart().flatMap(Self.pid(of:))
        let alive = pid.map { String(Darwin.kill($0, 0) == 0) } ?? "unknown"
        let pidFile = (try? String(contentsOfFile: pidPath, encoding: .utf8))?
            .trimmingCharacters(in: .whitespacesAndNewlines) ?? "absent"
        lock.withLock {
            appStartAt = Date()
            appStartFound = "cli_engine_alive=\(alive),pid_file=\(pidFile)"
            appStartResult = "pending"
        }
    }

    func appEngineStartFinished(_ result: Result<pid_t, any Error>) {
        let text: String
        switch result {
        case let .success(pid):
            text = "listening pid=\(pid)"
        case let .failure(error):
            let message = error.localizedDescription.split(whereSeparator: \.isNewline).joined(separator: " ")
            text = "failed: \(message.suffix(300))"
        }
        lock.withLock { appStartResult = text }
    }

    func line() -> String {
        let records = auditRecords()
        let pid = cliEngineStart().flatMap(Self.pid(of:))
        var exitedAt = "never-started"
        var exitReason = "never-started"
        if let pid {
            if let shutdown = records.last(where: { $0["event"] as? String == "shutdown" && Self.pid(of: $0) == pid }) {
                let epoch = (shutdown["ts_epoch_s"] as? NSNumber)?.doubleValue
                exitedAt = Self.format(epoch.map { Date(timeIntervalSince1970: $0) })
                exitReason = shutdown["reason"] as? String ?? "unknown"
            } else {
                exitedAt = "none"
                exitReason = Darwin.kill(pid, 0) == 0 ? "still-running" : "gone-without-shutdown-record"
            }
        }
        return lock.withLock {
            "ENGINE_HANDOFF_ORDER_DIAG cli_exited_at=\(Self.format(cliExitedAt))"
                + " cli_engine_pid=\(pid.map { String($0) } ?? "none")"
                + " cli_engine_exited_at=\(exitedAt) cli_engine_exit_reason=\(exitReason)"
                + " app_engine_start_at=\(Self.format(appStartAt))"
                + " app_engine_found=[\(appStartFound)] app_engine_result=[\(appStartResult)]"
        }
    }

    private func cliEngineStart() -> [String: Any]? {
        auditRecords().last { $0["event"] as? String == "start" && $0["launched_by"] as? String == "standalone" }
    }

    /// Lines that do not parse are skipped: an engine may still be writing.
    private func auditRecords() -> [[String: Any]] {
        let content = (try? String(contentsOfFile: auditPath, encoding: .utf8)) ?? ""
        return content.split(whereSeparator: \.isNewline).compactMap {
            (try? JSONSerialization.jsonObject(with: Data($0.utf8))) as? [String: Any]
        }
    }

    private static func pid(of record: [String: Any]) -> pid_t? {
        (record["pid"] as? NSNumber)?.int32Value
    }

    private static func format(_ date: Date?) -> String {
        guard let date else { return "never" }
        return date.formatted(.iso8601.time(includingFractionalSeconds: true))
    }
}
