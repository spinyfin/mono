import Foundation
import ProcessExitGuard
import os.log

/// Installed at the executable entry point, before App/StateObject construction
/// can initialize Ghostty or launch background work. Tests and component capture
/// do not enter here; isolated app instances never write production diagnostics.
enum AppExitDiagnostics {
    static func install() {
        guard !BossCaptureArgs.parse(CommandLine.arguments).isCaptureMode,
              !BossEnginePaths.isRunningInTestContext else { return }
        let log = Logger(subsystem: "dev.spinyfin.bossmacapp", category: "exit-diagnostics")
        let root: URL
        if BossEnginePaths.isIsolatedInstance {
            guard let socket = ProcessInfo.processInfo.environment["BOSS_SOCKET_PATH"] else { return }
            root = URL(fileURLWithPath: socket + ".diagnostics", isDirectory: true)
        } else {
            root = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
                .appendingPathComponent("Boss/diagnostics", isDirectory: true)
        }
        let directory = root.appendingPathComponent("unexpected-exits", isDirectory: true)
        do {
            try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
            let version = Bundle.main.object(forInfoDictionaryKey: "BossFullVersion") as? String
                ?? Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "unknown"
            let result = boss_exit_guard_install(directory.path, version)
            if result != 0 { log.error("exit recorder installation failed: errno=\(result)") }
        } catch {
            log.error("exit recorder directory unavailable: \(error.localizedDescription, privacy: .public)")
        }
    }
}
