import Foundation
import os

private let logger = Logger(subsystem: "com.boss.app", category: "BossPaneModel")

/// Attaches the single libghostty pane to the engine-owned coordinator tmux
/// session. The engine owns coordinator creation and restart; this model only
/// recreates its local tmux viewer when that client exits.
@MainActor
final class BossPaneModel: ObservableObject {
    let runtime: GhosttyRuntime
    @Published private(set) var session: TerminalPaneSession?
    @Published private(set) var activeBackend: CoordinatorBackend = .terminal
    private var attachedSpawnToken: String?
    /// Last validated `.terminal` attach request retained solely for local
    /// Ghostty viewer reattachment after a client exit. Cleared when switching
    /// to `.chat`, and never updated for invalid requests.
    private var lastRequest: EngineCoordinatorAttachRequest?
    /// Read-only test hook for verifying terminal reattach request retention.
    var retainedTerminalReattachRequestForTesting: EngineCoordinatorAttachRequest? { lastRequest }
    /// Bumped on every viewer install so dual `onChildExited` paths
    /// (childExited + closeSurface) for one exit only schedule one rebuild.
    private var viewerGeneration = 0
    private var lastHandledExitGeneration: Int?
    private var consecutiveImmediateExits = 0
    private var viewerInstalledAt: Date?
    private var reattachTask: Task<Void, Never>?

    private static let minStableUptime: TimeInterval = 5
    private static let maxConsecutiveImmediateExits = 8
    private static let baseBackoffSeconds: TimeInterval = 1
    private static let maxBackoffSeconds: TimeInterval = 30
    private let reattachBaseBackoffSeconds: TimeInterval
    private let environment: [String: String]
    private let sessionDirectory: URL
    /// The `engine_coordinator_prompt_render` value last acted on.
    private var engineRendersSessionDirectory = true
    private var renderFlagWatch: Task<Void, Never>?

    init(
        reattachBaseBackoffSeconds: TimeInterval = BossPaneModel.baseBackoffSeconds,
        environment: [String: String] = ProcessInfo.processInfo.environment,
        renderFlagPollInterval: Duration = .seconds(1)
    ) {
        CoordinatorStartupTrace.mark("pane_model_init")
        self.runtime = GhosttyRuntime.shared
        self.reattachBaseBackoffSeconds = reattachBaseBackoffSeconds
        self.environment = environment
        self.sessionDirectory = Self.coordinatorSessionDirectory(environment: environment)
        prepareSessionDirectory()
        // `bossctl flags set` does not notify the app, and the engine can
        // relaunch the coordinator without it, so watch the flag file.
        renderFlagWatch = Task { @MainActor [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(for: renderFlagPollInterval)
                guard let self else { return }
                let enabled = engineCoordinatorPromptRenderEnabled(environment: self.environment)
                if enabled != self.engineRendersSessionDirectory {
                    self.prepareSessionDirectory()
                }
            }
        }
    }

    /// Writes the instruction files when `engine_coordinator_prompt_render` is
    /// off. Call before any request that can make the engine launch the
    /// coordinator.
    ///
    /// With the flag on this deliberately does not even create the directory:
    /// the engine creates it when rendering, and a flag-off launch refuses a
    /// missing directory rather than starting with no instructions.
    func prepareSessionDirectory() {
        engineRendersSessionDirectory = engineCoordinatorPromptRenderEnabled(environment: environment)
        guard !engineRendersSessionDirectory else { return }
        Self.renderSessionDirectory(at: sessionDirectory, directDeveloperMode: readDirectDeveloperMode())
    }

    /// Attach to the exact engine-verified singleton. Reusing the same token
    /// preserves an existing Ghostty client across socket reconnects; a new
    /// token means the engine deliberately recreated the coordinator and the
    /// viewer must start a fresh tmux client. When the coordinator runs on the
    /// chat backend, no Ghostty terminal viewer is attached to the tmux pane
    /// (which hosts `boss-agent-host` stderr rather than interactive Claude).
    func attach(_ request: EngineCoordinatorAttachRequest) -> EngineCoordinatorAttachResult {
        CoordinatorStartupTrace.mark("attach_received", session: request.spawnToken)
        guard !request.sessionName.isEmpty, !request.spawnToken.isEmpty else {
            return .failure(.internalFailure("engine supplied an incomplete coordinator tmux identity"))
        }
        if request.backend == .chat {
            lastRequest = nil
            consecutiveImmediateExits = 0
            reattachTask?.cancel()
            reattachTask = nil
            viewerGeneration += 1
            session = nil
            activeBackend = .chat
            attachedSpawnToken = request.spawnToken
            return .success
        }
        guard !request.tmuxProgram.isEmpty, request.tmuxProgram.hasPrefix("/") else {
            return .failure(.internalFailure("engine supplied an invalid tmux program"))
        }
        guard !request.tmuxSocketPath.isEmpty else {
            return .failure(.internalFailure("engine supplied an empty tmux socket path"))
        }
        lastRequest = request
        let switchingFromChat = activeBackend != .terminal
        activeBackend = .terminal
        guard switchingFromChat || attachedSpawnToken != request.spawnToken || session == nil else {
            return .success
        }
        consecutiveImmediateExits = 0
        reattachTask?.cancel()
        reattachTask = nil
        installViewer(for: request)
        return .success
    }

    private func installViewer(for request: EngineCoordinatorAttachRequest) {
        viewerGeneration += 1
        let generation = viewerGeneration
        let launchSpec = TerminalLaunchSpec(
            fontSize: 11.0,
            workingDirectory: FileManager.default.homeDirectoryForCurrentUser.path,
            initialInput: "exec \(bossShellQuote(request.tmuxProgram)) -S \(bossShellQuote(request.tmuxSocketPath)) attach-session -t \(bossShellQuote(request.sessionName))\n",
            env: []
        )
        let viewer = TerminalPaneSession(
            id: "boss-\(request.spawnToken)-\(generation)",
            role: .boss,
            launchSpec: launchSpec
        )
        viewer.onChildExited = { [weak self] in
            Task { @MainActor [weak self] in
                self?.reattachViewer(generation: generation)
            }
        }
        session = viewer
        attachedSpawnToken = request.spawnToken
        viewerInstalledAt = Date()
        CoordinatorStartupTrace.mark("viewer_installed", session: viewer.id)
    }

    /// Rebuild the local tmux client after it exits. Bounded with
    /// exponential backoff so a missing durable session cannot spin a
    /// surface-recreate hot loop; dual Ghostty exit callbacks for one
    /// child are collapsed by `viewerGeneration`.
    private func reattachViewer(generation: Int) {
        guard generation == viewerGeneration else { return }
        guard activeBackend == .terminal else { return }
        guard lastHandledExitGeneration != generation else { return }
        lastHandledExitGeneration = generation
        guard lastRequest?.backend == .terminal else { return }

        let uptime = viewerInstalledAt.map { Date().timeIntervalSince($0) } ?? 0
        if uptime >= Self.minStableUptime {
            consecutiveImmediateExits = 0
        }
        consecutiveImmediateExits += 1

        if consecutiveImmediateExits > Self.maxConsecutiveImmediateExits {
            session?.statusMessage =
                "Picard could not attach after repeated attempts. Waiting for the coordinator session…"
            logger.error("Boss pane viewer reattach ceiling reached; leaving failure status")
            return
        }

        let exponent = min(consecutiveImmediateExits - 1, 5)
        let delay = min(
            reattachBaseBackoffSeconds * pow(2.0, Double(exponent)),
            Self.maxBackoffSeconds
        )
        reattachTask?.cancel()
        reattachTask = Task { @MainActor [weak self] in
            let nanos = UInt64(delay * 1_000_000_000)
            try? await Task.sleep(nanoseconds: nanos)
            guard !Task.isCancelled else { return }
            guard let self else { return }
            guard generation == self.viewerGeneration else { return }
            guard self.activeBackend == .terminal else { return }
            guard let request = self.lastRequest, request.backend == .terminal else { return }
            self.installViewer(for: request)
        }
    }

    private static func coordinatorSessionDirectory(environment: [String: String]) -> URL {
        // A non-production engine launches the coordinator in a directory
        // beside its own state; never touch the production session there.
        if let isolated = BossEnginePaths.isolatedCoordinatorSessionDirectory(
            socketPath: environment["BOSS_SOCKET_PATH"]
        ) {
            return isolated
        }
        let appSupport = FileManager.default
            .urls(for: .applicationSupportDirectory, in: .userDomainMask)
            .first ?? URL(fileURLWithPath: NSHomeDirectory())
                .appendingPathComponent("Library/Application Support")
        return appSupport.appendingPathComponent("Boss/boss-session")
    }

    /// Writes the coordinator's Claude instructions (`CLAUDE.md`), Codex
    /// instructions (`AGENTS.md`), and Claude tool-permission settings
    /// (`.claude/settings.local.json`) into `bossSession`.
    ///
    /// The destination is a parameter so a caller that needs the same files
    /// somewhere else, such as the coordinator chat probe fixture, gets what
    /// this build would give the real coordinator, written by the same code.
    /// Nothing here reads or writes outside `bossSession`. Codex production
    /// selection is not enabled here; both instruction files are prepared so
    /// a later runtime can consume them.
    nonisolated static func renderSessionDirectory(at bossSession: URL, directDeveloperMode: Bool) {
        renderCoordinatorSessionDirectory(at: bossSession, directDeveloperMode: directDeveloperMode)
    }
}

/// POSIX single-quote a value for `/bin/sh` (safe for arbitrary engine-supplied paths).
func bossShellQuote(_ value: String) -> String {
    // Replacement is the five-character POSIX idiom '"'"' so a value
    // containing `'` stays inside a well-formed single-quoted string.
    "'\(value.replacingOccurrences(of: "'", with: "'\"'\"'"))'"
}

/// Reads `coordinator.direct_developer_mode` from the engine settings.toml on disk.
/// Returns false when the file is absent, unreadable, or the key is not set to true.
/// Called at Boss-session startup so the right filing guidance lands in CLAUDE.md.
private func readDirectDeveloperMode() -> Bool {
    let fm = FileManager.default
    guard let appSupport = fm.urls(for: .applicationSupportDirectory, in: .userDomainMask).first else {
        return false
    }
    let settingsPath = appSupport.appendingPathComponent("Boss/settings.toml")
    guard let contents = try? String(contentsOf: settingsPath, encoding: .utf8) else {
        return false
    }
    let key = "coordinator.direct_developer_mode"
    for line in contents.components(separatedBy: .newlines) {
        let trimmed = line.trimmingCharacters(in: .whitespaces)
        // The TOML serializer quotes keys that contain dots, producing:
        //   "coordinator.direct_developer_mode" = true
        guard trimmed.contains(key),
              let eqIdx = trimmed.firstIndex(of: "=") else { continue }
        let rhs = trimmed[trimmed.index(after: eqIdx)...].trimmingCharacters(in: .whitespaces)
        return rhs.hasPrefix("true")
    }
    return false
}
