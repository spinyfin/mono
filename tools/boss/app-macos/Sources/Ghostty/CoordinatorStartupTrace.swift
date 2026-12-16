import Foundation
import os

/// Coarse startup stages only; never logs terminal contents or credentials.
enum CoordinatorStartupTrace {
    private static let logger = Logger(subsystem: "dev.spinyfin.bossmacapp", category: "coordinator-startup")
    private static let started = ProcessInfo.processInfo.systemUptime

    static func mark(_ step: String, session: String = "unattached", duration: TimeInterval = 0) {
        let elapsed = Int((ProcessInfo.processInfo.systemUptime - started) * 1000)
        let durationMs = Int(duration * 1000)
        logger.info("coordinator startup step=\(step, privacy: .public) session=\(session, privacy: .public) elapsed_ms=\(elapsed) duration_ms=\(durationMs)")
        if BossCaptureArgs.shared.isCaptureMode {
            fputs("coordinator startup step=\(step) session=\(session) elapsed_ms=\(elapsed) duration_ms=\(durationMs)\n", stderr)
        }
    }
}
