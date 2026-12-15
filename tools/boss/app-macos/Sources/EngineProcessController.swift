import CryptoKit
import Darwin
import Foundation

/// Bounded restart policy for an app-managed engine. The schedule is indexed
/// from one, and stays at its final value when callers allow more attempts
/// than explicit delays. Keeping this policy separate from process launching
/// makes the operational limits straightforward to test and tune.
struct EngineRestartPolicy: Equatable, Sendable {
    static let `default` = EngineRestartPolicy(
        backoffSchedule: [1, 2, 4, 8, 16, 30],
        maximumAttempts: 6,
        pollInterval: 1,
        healthyResetInterval: 60,
        consecutiveFailureThreshold: 3
    )

    let backoffSchedule: [TimeInterval]
    let maximumAttempts: Int
    let pollInterval: TimeInterval
    let healthyResetInterval: TimeInterval
    let consecutiveFailureThreshold: Int

    init(
        backoffSchedule: [TimeInterval],
        maximumAttempts: Int,
        pollInterval: TimeInterval = Self.default.pollInterval,
        healthyResetInterval: TimeInterval = Self.default.healthyResetInterval,
        consecutiveFailureThreshold: Int = Self.default.consecutiveFailureThreshold
    ) {
        self.backoffSchedule = backoffSchedule.isEmpty ? Self.default.backoffSchedule : backoffSchedule
        self.maximumAttempts = max(1, maximumAttempts)
        self.pollInterval = max(0.1, pollInterval)
        self.healthyResetInterval = max(0, healthyResetInterval)
        self.consecutiveFailureThreshold = max(1, consecutiveFailureThreshold)
    }

    func delay(forAttempt attempt: Int) -> TimeInterval {
        backoffSchedule[min(max(0, attempt - 1), backoffSchedule.count - 1)]
    }

    static func fromEnvironment(_ environment: [String: String] = ProcessInfo.processInfo.environment) -> Self {
        let schedule = environment["BOSS_ENGINE_RESTART_BACKOFF_SECONDS"]?
            .split(separator: ",")
            .compactMap { TimeInterval($0.trimmingCharacters(in: .whitespaces)) }
            .filter { $0 > 0 && $0.isFinite }
        let attempts = environment["BOSS_ENGINE_RESTART_MAX_ATTEMPTS"].flatMap(Int.init)
        return Self(
            backoffSchedule: schedule ?? [],
            maximumAttempts: attempts.map { max(1, $0) } ?? Self.default.maximumAttempts
        )
    }
}

/// Bounded wait + escalation for stopping an already-running engine.
/// Socket close is not proof the process has exited; the pid-exit wait
/// is. SIGTERM then SIGKILL only run if the pid is still alive.
struct EngineStopPolicy: Equatable, Sendable {
    static let `default` = EngineStopPolicy(
        socketCloseTimeout: 8,
        pidExitTimeout: 5,
        termWaitTimeout: 5,
        killWaitTimeout: 3,
        pollInterval: 0.1
    )

    let socketCloseTimeout: TimeInterval
    let pidExitTimeout: TimeInterval
    let termWaitTimeout: TimeInterval
    let killWaitTimeout: TimeInterval
    let pollInterval: TimeInterval

    init(
        socketCloseTimeout: TimeInterval = Self.default.socketCloseTimeout,
        pidExitTimeout: TimeInterval = Self.default.pidExitTimeout,
        termWaitTimeout: TimeInterval = Self.default.termWaitTimeout,
        killWaitTimeout: TimeInterval = Self.default.killWaitTimeout,
        pollInterval: TimeInterval = Self.default.pollInterval
    ) {
        self.socketCloseTimeout = max(0, socketCloseTimeout)
        self.pidExitTimeout = max(0, pidExitTimeout)
        self.termWaitTimeout = max(0, termWaitTimeout)
        self.killWaitTimeout = max(0, killWaitTimeout)
        self.pollInterval = max(0.01, pollInterval)
    }
}

/// Process-table operations used by engine start/stop. Injected so tests
/// can drive pid-exit waits and SIGTERM/SIGKILL without real processes.
protocol EngineProcessObserving: Sendable {
    func isRunning(_ pid: pid_t) -> Bool
    func isLikelyEngine(_ pid: pid_t) -> Bool
    func sendSignal(_ pid: pid_t, _ signal: Int32)
}

struct RealEngineProcessObserver: EngineProcessObserving {
    func isRunning(_ pid: pid_t) -> Bool {
        if kill(pid, 0) == 0 {
            return true
        }
        return errno == EPERM
    }

    func isLikelyEngine(_ pid: pid_t) -> Bool {
        guard let command = commandLine(for: pid) else {
            return false
        }
        return command.contains(BossEngineBinary.bazelOutputPathFragment)
            || command.contains(BossEngineBinary.bazelRunCommand)
            || command.contains(BossEngineBinary.bundlePathFragment)
    }

    func sendSignal(_ pid: pid_t, _ signal: Int32) {
        _ = kill(pid, signal)
    }

    private func commandLine(for pid: pid_t) -> String? {
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: "/bin/ps")
        proc.arguments = ["-p", "\(pid)", "-o", "command="]
        let output = Pipe()
        proc.standardOutput = output
        proc.standardError = Pipe()

        do {
            try proc.run()
            proc.waitUntilExit()
        } catch {
            return nil
        }

        guard proc.terminationStatus == 0 else {
            return nil
        }

        let data = output.fileHandleForReading.readDataToEndOfFile()
        let text = String(data: data, encoding: .utf8)?
            .trimmingCharacters(in: .whitespacesAndNewlines)
        if let text, !text.isEmpty {
            return text
        }
        return nil
    }
}

/// State sent to the app chrome while the controller is recovering from an
/// unexpected engine exit. A manual restart resets the policy and returns to
/// `.running` once a socket is reachable.
enum EngineSupervisionState: Equatable, Sendable {
    case running
    case restarting(attempt: Int, retryAfter: TimeInterval)
    case restartFailed(attempt: Int?, message: String, willRetry: Bool = true)
    case gaveUp(attempts: Int, lastError: String?)
}

final class EngineProcessController: @unchecked Sendable {
    private struct RunningEngine {
        let socketPath: String
        let pidPath: String
        let pid: pid_t?
    }

    private let paths: BossEnginePaths
    private let lockFilePath: String
    private let launchDirectory: String
    private let forceRestart: Bool
    private let stopOnExit: Bool
    private let restartPolicy: EngineRestartPolicy
    private let supervisionQueue = DispatchQueue(label: "Boss.EngineProcessController.supervision")
    private var supervisionTimer: DispatchSourceTimer?
    private var pendingRestart: DispatchWorkItem?
    private var supervisor: EngineSupervisor
    private var lastSupervisionState: EngineSupervisionState = .running
    private(set) var lastLaunchError: String?
    private let socketControl: any EngineSocketControlling
    private let processObserver: any EngineProcessObserving
    private let stopPolicy: EngineStopPolicy
    /// Runtime kill switch (default ON) for lock-held adoption and
    /// launch-failure supervision retry. Stored in `BossDefaults.store` so it
    /// is readable before any engine connection exists, and surfaced in
    /// Feature Flags.
    static let lockRecoveryEnabledKey = "boss.engine.lockRecovery"

    static func isLockRecoveryEnabled(in defaults: UserDefaults = BossDefaults.store) -> Bool {
        defaults.object(forKey: lockRecoveryEnabledKey) as? Bool ?? true
    }

    private let bundledEnginePathOverride: String?
    private let handoffTTLOverride: TimeInterval?
    private let launchHandler: (@Sendable (String, String?, String) throws -> pid_t)?
    nonisolated(unsafe) private let defaults: UserDefaults
    private let lockRecoveryEnabledOverride: (@Sendable () -> Bool)?
    private let lockHolderStartupTimeout: TimeInterval
    private var lockHolderWaitStarted: (pid: pid_t, startedAt: Date)?
    private var supervisionStartedByLockRecovery = false
    private let handoffTokenLock = NSLock()
    private var currentHandoffToken: String?
    private let supervisionStopLock = NSLock()
    private var supervisionStopped = false
    private var stopGeneration: UInt64 = 0

    var onOutputLine: (@MainActor @Sendable (String) -> Void)?
    var onSupervisionStateChange: (@MainActor @Sendable (EngineSupervisionState) -> Void)?
    /// Fired on `@MainActor` after a verified launch or compatible-engine
    /// adoption completes. `ChatViewModel` uses this to record startup
    /// handoff completion and start or wake `EngineClient` without connecting
    /// blindly to an unverified lock holder.
    var onEngineReady: (@MainActor @Sendable () -> Void)?

    /// Liveness signal for the per-`pollInterval` supervision tick. When set
    /// (normally to `EngineClient.isReachable`, which reflects the app's
    /// existing long-lived connection), the tick reuses that connection's
    /// state instead of opening and closing a fresh socket to the engine's
    /// frontend listener every tick — each such probe drives a full
    /// `handle_frontend_connection` session setup/teardown on the engine
    /// side. Falls back to a raw socket probe (`discoverRunningEngine`) when
    /// unset, e.g. in tests that exercise supervision without an
    /// `EngineClient`.
    var livenessProbe: (@Sendable () -> Bool)?

    init(
        paths: BossEnginePaths,
        launchDirectory: String = ProcessInfo.processInfo.environment["BUILD_WORKSPACE_DIRECTORY"]
            ?? FileManager.default.currentDirectoryPath,
        forceRestart: Bool = ProcessInfo.processInfo.environment["BOSS_ENGINE_FORCE_RESTART"] == "1",
        stopOnExit: Bool = ProcessInfo.processInfo.environment["BOSS_ENGINE_STOP_ON_EXIT"] == "1",
        restartPolicy: EngineRestartPolicy = .fromEnvironment(),
        socketControl: any EngineSocketControlling = EngineSocketControl(),
        processObserver: any EngineProcessObserving = RealEngineProcessObserver(),
        stopPolicy: EngineStopPolicy = .default,
        bundledEnginePathOverride: String? = nil,
        handoffTTLOverride: TimeInterval? = nil,
        launchHandler: (@Sendable (String, String?, String) throws -> pid_t)? = nil,
        livenessProbe: (@Sendable () -> Bool)? = nil,
        defaults: UserDefaults = BossDefaults.store,
        lockRecoveryEnabled: (@Sendable () -> Bool)? = nil,
        lockHolderStartupTimeout: TimeInterval = 30
    ) {
        self.paths = paths
        self.lockFilePath = "\(paths.pidPath).lock"
        self.launchDirectory = launchDirectory
        self.forceRestart = forceRestart
        self.stopOnExit = stopOnExit
        self.restartPolicy = restartPolicy
        self.supervisor = EngineSupervisor(policy: restartPolicy)
        self.socketControl = socketControl
        self.processObserver = processObserver
        self.stopPolicy = stopPolicy
        self.bundledEnginePathOverride = bundledEnginePathOverride
        self.handoffTTLOverride = handoffTTLOverride
        self.launchHandler = launchHandler
        self.livenessProbe = livenessProbe
        self.defaults = defaults
        self.lockRecoveryEnabledOverride = lockRecoveryEnabled
        self.lockHolderStartupTimeout = max(0, lockHolderStartupTimeout)
    }

    private func isLockRecoveryEnabled() -> Bool {
        if let lockRecoveryEnabledOverride {
            return lockRecoveryEnabledOverride()
        }
        return Self.isLockRecoveryEnabled(in: defaults)
    }

    deinit {
        supervisionTimer?.cancel()
        pendingRestart?.cancel()
    }

    func start() throws {
        let expectedStopGeneration = currentStopGeneration()
        do {
            try start(resetRestartBudget: true, expectedStopGeneration: expectedStopGeneration)
        } catch {
            let willRetry = isLockRecoveryEnabled()
                && !isSupervisionStopped
                && currentStopGeneration() == expectedStopGeneration
            reportLaunchFailure(error, attempt: nil, willRetry: willRetry)
            if willRetry {
                emit("[engine launch] scheduling supervision retry after initial launch failure")
                enableSupervision(
                    resetRestartBudget: true,
                    initialState: .restartFailed(
                        attempt: nil,
                        message: error.localizedDescription,
                        willRetry: true
                    ),
                    startedByLockRecovery: true
                )
            }
            throw error
        }
    }

    private func start(resetRestartBudget: Bool, expectedStopGeneration: UInt64) throws {
        let socketPath = paths.socketPath
        try withStartLock {
            let (command, bossBinDir) = resolveEngineCommand(socketPath: socketPath)
            var handoffGuard: EngineHandoffGuard?
            defer {
                setActiveHandoffToken(nil)
                handoffGuard?.release()
            }

            if forceRestart, let running = discoverRunningEngine() {
                handoffGuard = try beginHandoffIfEnabled(
                    replacingPID: running.pid,
                    socketPath: socketPath,
                    commandHint: command
                )
                emit("[engine restart] terminating existing engine \(describe(running))")
                try stopRunningEngine(running)
            }

            if let running = discoverRunningEngine() {
                if try resolveRunningEngine(
                    running,
                    socketPath: socketPath,
                    commandHint: command,
                    handoffGuard: &handoffGuard
                ) {
                    lockHolderWaitStarted = nil
                    lastLaunchError = nil
                    return
                }
            }

            if isLockRecoveryEnabled(), !forceRestart {
                if try waitForLiveEngineBeforeTermination(
                    expectedStopGeneration: expectedStopGeneration,
                    commandHint: command,
                    handoffGuard: &handoffGuard
                ) {
                    return
                }
            }

            if handoffGuard == nil {
                handoffGuard = try beginHandoffIfEnabled(
                    replacingPID: nil,
                    socketPath: socketPath,
                    commandHint: command
                )
            }
            try ensureNoLiveEngineProcess()
            try launchWithLockRecovery(
                command: command,
                bossBinDir: bossBinDir,
                socketPath: socketPath,
                logPrefix: "[engine launch]",
                expectedStopGeneration: expectedStopGeneration,
                handoffGuard: &handoffGuard
            )
        }
        // `disableSupervision()` may be called while a supervised relaunch is
        // waiting on filesystem or socket I/O above. It sets this lock-backed
        // flag without waiting for this queue, so do not reactivate polling
        // after that cancellation has won.
        guard !isSupervisionStopped, currentStopGeneration() == expectedStopGeneration else { return }
        enableSupervision(resetRestartBudget: resetRestartBudget)
        notifyEngineReady()
    }

    /// Before `ensureNoLiveEngineProcess()` terminates a live engine PID that
    /// has not yet bound its socket, give a starting lock holder a realistic
    /// startup window to finish binding and be version-checked/adopted.
    /// Returns `true` if a compatible running engine was adopted.
    private func waitForLiveEngineBeforeTermination(
        expectedStopGeneration: UInt64,
        commandHint: String,
        handoffGuard: inout EngineHandoffGuard?
    ) throws -> Bool {
        for endpoint in paths.endpointPaths {
            guard let pid = currentEnginePID(pidPath: endpoint.pidPath) else {
                continue
            }
            guard let running = waitForLockHolderSocket(
                holderPID: pid,
                socketPath: paths.socketPath,
                expectedStopGeneration: expectedStopGeneration
            ) else {
                continue
            }
            lockHolderWaitStarted = nil
            if try resolveRunningEngine(
                running,
                socketPath: paths.socketPath,
                commandHint: commandHint,
                handoffGuard: &handoffGuard
            ) {
                lastLaunchError = nil
                emit("[engine launch] adopted healthy compatible lock holder \(describe(running))")
                return true
            }
            emit("[engine launch] replaced incompatible lock holder \(describe(running)); proceeding to launch")
            return false
        }
        return false
    }

    private func launchWithLockRecovery(
        command: String,
        bossBinDir: String?,
        socketPath: String,
        logPrefix: String,
        expectedStopGeneration: UInt64,
        handoffGuard: inout EngineHandoffGuard?
    ) throws {
        do {
            let pid = try launchEngine(
                command: command,
                bossBinDir: bossBinDir,
                socketPath: socketPath,
                handoffToken: handoffGuard?.payload.handoffToken
            )
            lockHolderWaitStarted = nil
            lastLaunchError = nil
            emit("\(logPrefix) detached pid=\(pid) socket=\(socketPath) \(command)")
        } catch {
            guard isLockRecoveryEnabled(),
                  let lockFailure = parseInstanceLockFailure(error) else {
                throw error
            }
            let holderSuffix = lockFailure.holderPID.map { " by pid=\($0)" } ?? ""
            emit("\(logPrefix) instance lock held\(holderSuffix); checking whether lock holder is serving \(socketPath)")
            let running = discoverRunningEngine()
                ?? waitForLockHolderSocket(
                    holderPID: lockFailure.holderPID,
                    socketPath: socketPath,
                    expectedStopGeneration: expectedStopGeneration
                )
            guard let running else {
                emit("\(logPrefix) lock holder\(holderSuffix) is not serving a reachable socket at \(socketPath)")
                throw error
            }
            lockHolderWaitStarted = nil
            if try resolveRunningEngine(
                running,
                socketPath: socketPath,
                commandHint: command,
                handoffGuard: &handoffGuard
            ) {
                lastLaunchError = nil
                emit("\(logPrefix) adopted healthy compatible lock holder \(describe(running))")
                return
            }
            emit("\(logPrefix) replaced incompatible lock holder \(describe(running)); retrying launch")
            try ensureNoLiveEngineProcess()
            let pid = try launchEngine(
                command: command,
                bossBinDir: bossBinDir,
                socketPath: socketPath,
                handoffToken: handoffGuard?.payload.handoffToken
            )
            lastLaunchError = nil
            emit("\(logPrefix) detached pid=\(pid) socket=\(socketPath) \(command)")
        }
    }

    /// Wait up to `lockHolderStartupTimeout` for a live lock holder to bind
    /// its socket before giving up or allowing termination on a later retry.
    private func waitForLockHolderSocket(
        holderPID: pid_t?,
        socketPath: String,
        expectedStopGeneration: UInt64
    ) -> RunningEngine? {
        guard lockHolderStartupTimeout > 0 else {
            return discoverRunningEngine()
        }
        if let holderPID, !processObserver.isRunning(holderPID) {
            if lockHolderWaitStarted?.pid == holderPID {
                lockHolderWaitStarted = nil
            }
            return discoverRunningEngine()
        }

        let now = Date()
        let startedAt: Date
        if let holderPID {
            if let existing = lockHolderWaitStarted, existing.pid == holderPID {
                startedAt = existing.startedAt
            } else {
                lockHolderWaitStarted = (pid: holderPID, startedAt: now)
                startedAt = now
            }
        } else {
            startedAt = now
        }

        let deadline = startedAt.addingTimeInterval(lockHolderStartupTimeout)
        let remaining = deadline.timeIntervalSince(now)
        guard remaining > 0 else {
            return discoverRunningEngine()
        }

        let holderSuffix = holderPID.map { " pid=\($0)" } ?? ""
        emit("[engine launch] waiting up to \(Int(ceil(remaining)))s for lock holder\(holderSuffix) to bind \(socketPath)")

        while Date() < deadline {
            if currentStopGeneration() != expectedStopGeneration || !isLockRecoveryEnabled() {
                return nil
            }
            if let running = discoverRunningEngine() {
                if let holderPID, lockHolderWaitStarted?.pid == holderPID {
                    lockHolderWaitStarted = nil
                }
                return running
            }
            if let holderPID, !processObserver.isRunning(holderPID) {
                if lockHolderWaitStarted?.pid == holderPID {
                    lockHolderWaitStarted = nil
                }
                return discoverRunningEngine()
            }
            Thread.sleep(forTimeInterval: stopPolicy.pollInterval)
        }

        return discoverRunningEngine()
    }

    /// Version-check a reachable engine. Returns `true` if the app should adopt
    /// and attach to `running` (compatible, dev mode, or inconclusive), or
    /// `false` if `running` was incompatible and stopped for replacement.
    private func resolveRunningEngine(
        _ running: RunningEngine,
        socketPath: String,
        commandHint: String,
        handoffGuard: inout EngineHandoffGuard?
    ) throws -> Bool {
        // An engine is already running. Check if its binary matches
        // the app's bundled engine. If not, replace it so the user
        // always gets the version that shipped with this app launch.
        //
        // Each branch emits a distinct log line so a user reporting
        // "engine wasn't restarted after I updated Boss" can grep
        // the system messages and tell exactly which path fired:
        //   [engine version-check skipped: <reason>] — check didn't run
        //   [engine version-check ok] — ran, fingerprints matched
        //   [engine upgrade] — ran, fingerprints differed, restarting
        //
        // BOSS_ENGINE_CMD wins unconditionally (see
        // resolveEngineCommand): a dev running against a custom
        // engine binary has nothing bundled to compare it to, and
        // fingerprinting the *bundled* binary against it would
        // always mismatch and tear down the dev's own engine.
        if ProcessInfo.processInfo.environment["BOSS_ENGINE_CMD"] != nil {
            emit("[engine version-check skipped: BOSS_ENGINE_CMD is set (developer custom engine)] attaching to \(describe(running))")
            return true
        }
        guard let bundledPath = bundledEnginePath() else {
            emit("[engine version-check skipped: no bundled engine in app resources (dev/bazel-run mode)] attaching to \(describe(running))")
            return true
        }
        guard let bundledFP = computeBinaryFingerprint(path: bundledPath) else {
            throw controllerError("could not fingerprint bundled engine at \(bundledPath)")
        }

        // A single missed 3s deadline can mean "the engine is busy",
        // not "the engine is stale" — retry a couple of times before
        // treating non-response as a mismatch, so a slow-but-healthy
        // engine isn't torn down and replaced (and doesn't then hit
        // the SIGTERM/SIGKILL fallback if the follow-on shutdown RPC
        // also times out).
        var runningFP: String?
        var fingerprintAttempts = 0
        let maxFingerprintAttempts = 3
        while fingerprintAttempts < maxFingerprintAttempts {
            fingerprintAttempts += 1
            runningFP = socketControl.fingerprint(socketPath: running.socketPath, timeoutSeconds: 3.0)
            if runningFP != nil { break }
        }

        guard let runningFP else {
            emit("[engine version-check inconclusive] running fingerprint unavailable after \(fingerprintAttempts) attempts bundled=\(bundledFP) — keeping reachable \(describe(running))")
            return true
        }
        if bundledFP == runningFP {
            emit("[engine version-check ok] running=\(runningFP) matches bundled — attaching to \(describe(running))")
            return true
        }
        if handoffGuard == nil {
            handoffGuard = try beginHandoffIfEnabled(
                replacingPID: running.pid,
                socketPath: socketPath,
                commandHint: commandHint
            )
        }
        emit("[engine upgrade] running=\(runningFP) bundled=\(bundledFP) — replacing \(describe(running))")
        try stopRunningEngine(running)
        emit("[engine upgrade] old engine stopped — launching new engine from bundle")
        return false
    }

    private func parseInstanceLockFailure(_ error: Error) -> (holderPID: pid_t?, message: String)? {
        let message = error.localizedDescription
        guard let range = message.range(of: "instance lock held", options: .caseInsensitive) else {
            return nil
        }
        let suffix = message[range.upperBound...]
        var holderPID: pid_t?
        if let pidRange = suffix.range(of: "by pid ") {
            let digits = suffix[pidRange.upperBound...].prefix { $0.isNumber }
            if let value = Int32(digits), value > 1 {
                holderPID = value
            }
        }
        return (holderPID: holderPID, message: message)
    }

    // MARK: - Version-check helpers

    /// Path to the engine binary shipped inside the current app bundle.
    /// Returns `nil` in dev/bazel-run mode where no bundle engine exists.
    private func bundledEnginePath() -> String? {
        if let bundledEnginePathOverride {
            return bundledEnginePathOverride
        }
        guard let resourcePath = Bundle.main.resourcePath else { return nil }
        let path = "\(resourcePath)/bin/\(BossEngineBinary.executableName)"
        guard FileManager.default.fileExists(atPath: path) else { return nil }
        return path
    }

    /// Compute a binary fingerprint of `path` using the same algorithm
    /// as `boss_engine::build_info::binary_fingerprint`:
    ///   SHA-256 of up to 64 MiB of file content → first 6 bytes as
    ///   12 lowercase hex digits, optionally suffixed "-truncated".
    private func computeBinaryFingerprint(path: String) -> String? {
        guard let fh = FileHandle(forReadingAtPath: path) else { return nil }
        defer { try? fh.close() }

        let cap: Int = 64 * 1024 * 1024
        var hasher = SHA256()
        var readTotal = 0
        var truncated = false
        let chunkSize = 64 * 1024

        while true {
            let remaining = cap - readTotal
            guard remaining > 0 else {
                // Probe for more bytes to set the truncated flag.
                let probe = (try? fh.read(upToCount: 1)) ?? Data()
                if !probe.isEmpty { truncated = true }
                break
            }
            let toRead = min(chunkSize, remaining)
            guard let chunk = try? fh.read(upToCount: toRead), !chunk.isEmpty else { break }
            hasher.update(data: chunk)
            readTotal += chunk.count
            if chunk.count < toRead {
                // EOF before cap.
                break
            }
        }

        let digest = hasher.finalize()
        let firstSixBytes = digest.prefix(6)
        let hex = firstSixBytes.map { String(format: "%02x", $0) }.joined()
        return truncated ? "\(hex)-truncated" : hex
    }

    /// Resolve the engine command and the BOSS_BIN_DIR to export.
    ///
    /// Resolution order (per design doc Q3):
    ///   1. BOSS_ENGINE_CMD env override — wins unconditionally so a dev
    ///      running `bazel run //tools/boss/app-macos:Boss` against a custom
    ///      engine still works.
    ///   2. Bundle-relative path: `<Bundle.main.resourcePath>/bin/<engine>` —
    ///      the installed app path; BOSS_BIN_DIR is set to the bin/ dir so
    ///      the engine can resolve its sibling CLIs.
    ///   3. `bazel run` fallback — dev mode for when the bundle lacks the
    ///      pre-built engine (e.g. iterating on just the Swift side).
    private func resolveEngineCommand(socketPath: String) -> (command: String, bossBinDir: String?) {
        if let override = ProcessInfo.processInfo.environment["BOSS_ENGINE_CMD"] {
            return (override, nil)
        }
        if let resourcePath = Bundle.main.resourcePath {
            let enginePath = "\(resourcePath)/bin/\(BossEngineBinary.executableName)"
            if FileManager.default.fileExists(atPath: enginePath) {
                let bossBinDir = "\(resourcePath)/bin"
                return ("\(shellQuote(enginePath)) --socket-path \(shellQuote(socketPath))", bossBinDir)
            }
        }
        return ("\(BossEngineBinary.bazelRunCommand) -- --socket-path \(shellQuote(socketPath))", nil)
    }

    func stop() {
        emit("[engine stop] begin")
        defer { emit("[engine stop] end") }
        disableSupervision()
        guard stopOnExit else {
            emit("[engine stop] keeping shared engine running")
            return
        }

        guard let running = discoverRunningEngine() else {
            return
        }

        do {
            try stopRunningEngine(running)
            emit("[engine stop] terminated \(describe(running))")
        } catch {
            emit("[engine stop] failed: \(error.localizedDescription)")
        }
    }

    /// User-initiated recovery for a stale engine: discover the reachable
    /// engine by socket (token-auth RPC first, then a validated peer/pid-file
    /// SIGTERM/SIGKILL fallback) and relaunch
    /// from the same binary `start()` would. Used by the "Restart
    /// engine" affordance on the unreachable banner so a hung or
    /// orphaned engine no longer requires a shell `pkill` (issue #697).
    ///
    /// Holds the start lock for the whole terminate + launch sequence
    /// so a concurrent `start()` can't race and end up with two
    /// engines fighting over the same socket. Safe to call when no
    /// engine is running — falls through to the launch step.
    func restart() throws {
        disableSupervision()
        let expectedStopGeneration = currentStopGeneration()
        do {
            try withStartLock {
                let socketPath = paths.socketPath
                let (command, bossBinDir) = resolveEngineCommand(socketPath: socketPath)
                let running = discoverRunningEngine()
                var handoffGuard = try beginHandoffIfEnabled(
                    replacingPID: running?.pid,
                    socketPath: socketPath,
                    commandHint: command
                )
                defer {
                    setActiveHandoffToken(nil)
                    handoffGuard?.release()
                }

                if let running {
                    emit("[engine restart] terminating existing engine \(describe(running))")
                    try stopRunningEngine(running)
                }

                try ensureNoLiveEngineProcess()
                try launchWithLockRecovery(
                    command: command,
                    bossBinDir: bossBinDir,
                    socketPath: socketPath,
                    logPrefix: "[engine restart]",
                    expectedStopGeneration: expectedStopGeneration,
                    handoffGuard: &handoffGuard
                )
            }
            guard currentStopGeneration() == expectedStopGeneration else { return }
            enableSupervision(resetRestartBudget: true)
            notifyEngineReady()
        } catch {
            let willRetry = isLockRecoveryEnabled() && currentStopGeneration() == expectedStopGeneration
            reportLaunchFailure(error, attempt: nil, willRetry: willRetry)
            if willRetry {
                emit("[engine restart] scheduling supervision retry after restart failure")
                enableSupervision(
                    resetRestartBudget: true,
                    initialState: .restartFailed(
                        attempt: nil,
                        message: error.localizedDescription,
                        willRetry: true
                    ),
                    startedByLockRecovery: true
                )
            }
            throw error
        }
    }

    // MARK: - Unexpected-exit supervision

    /// The engine is deliberately detached from the app so it survives an app
    /// restart. That also means `Process.terminationHandler` cannot observe
    /// it. Polling socket reachability gives the controller the same answer
    /// without making the engine an app child, and serializing this work
    /// prevents two timer ticks from launching competing replacements.
    private func enableSupervision(
        resetRestartBudget: Bool,
        initialState: EngineSupervisionState = .running,
        startedByLockRecovery: Bool = false
    ) {
        // Set this before hopping onto the supervision queue so a later
        // `stop()` always wins, even if this queued block has not run yet.
        setSupervisionStopped(false)
        supervisionQueue.async { [weak self] in
            guard let self else { return }
            self.supervisionStartedByLockRecovery = startedByLockRecovery
            if resetRestartBudget {
                self.supervisor.reset()
            }
            if self.supervisionTimer == nil {
                let timer = DispatchSource.makeTimerSource(queue: self.supervisionQueue)
                timer.schedule(
                    deadline: .now() + self.restartPolicy.pollInterval,
                    repeating: self.restartPolicy.pollInterval
                )
                timer.setEventHandler { [weak self] in
                    self?.checkEngineLiveness()
                }
                self.supervisionTimer = timer
                timer.resume()
            }
            self.emitSupervisionState(initialState)
        }
    }

    private func disableSupervision() {
        setSupervisionStopped(true, incrementGeneration: true)
        supervisionQueue.async { [weak self] in
            guard let self else { return }
            self.supervisionStartedByLockRecovery = false
            pendingRestart?.cancel()
            pendingRestart = nil
            supervisionTimer?.cancel()
            supervisionTimer = nil
        }
    }

    /// Stops an active retry loop that was started by lock recovery after the
    /// runtime kill switch was flipped OFF. Must be called on `supervisionQueue`.
    private func stopLockRecoveryLoopLocked() {
        supervisionStartedByLockRecovery = false
        setSupervisionStopped(true, incrementGeneration: true)
        pendingRestart?.cancel()
        pendingRestart = nil
        supervisionTimer?.cancel()
        supervisionTimer = nil
        emitSupervisionState(
            .restartFailed(
                attempt: nil,
                message: lastLaunchError ?? "Engine launch failed",
                willRetry: false
            )
        )
    }

    private func checkEngineLiveness() {
        guard !isSupervisionStopped, pendingRestart == nil else { return }
        if supervisionStartedByLockRecovery, !isLockRecoveryEnabled() {
            emit("[engine supervision] lock recovery kill switch turned OFF; stopping launch retry loop")
            stopLockRecoveryLoopLocked()
            return
        }
        let liveness: (isReachable: Bool, source: String)
        if let livenessProbe {
            liveness = (livenessProbe(), "engine client connection")
        } else {
            liveness = (discoverRunningEngine() != nil, "socket probe")
        }
        let action = supervisor.tick(isAlive: liveness.isReachable, now: Date())
        switch action {
        case .running:
            lastLaunchError = nil
            emitSupervisionState(.running)
            return
        case let .unreachable(consecutiveFailures, requiredFailures):
            emit("[engine supervision] \(liveness.source) reported engine unreachable; failed liveness tick \(consecutiveFailures)/\(requiredFailures), keeping engine running")
            return
        case let .gaveUp(attempts):
            emit("[engine supervision] gave up after \(attempts) restart attempts; use Restart engine to try again")
            emitSupervisionState(.gaveUp(attempts: attempts, lastError: lastLaunchError))
            return
        case let .restart(attempt, delay):
            emit("[engine supervision] engine remained unreachable for \(restartPolicy.consecutiveFailureThreshold) consecutive ticks; restart attempt \(attempt)/\(restartPolicy.maximumAttempts) in \(Int(delay))s")
            emitSupervisionState(.restarting(attempt: attempt, retryAfter: delay))
            let work = DispatchWorkItem { [weak self] in
                self?.relaunchAfterUnexpectedExit(attempt: attempt)
            }
            pendingRestart = work
            supervisionQueue.asyncAfter(deadline: .now() + delay, execute: work)
        case .wait:
            return
        }
    }

    private func relaunchAfterUnexpectedExit(attempt: Int) {
        pendingRestart = nil
        guard !isSupervisionStopped else { return }
        if supervisionStartedByLockRecovery, !isLockRecoveryEnabled() {
            emit("[engine supervision] lock recovery kill switch turned OFF; cancelling retry attempt \(attempt)")
            stopLockRecoveryLoopLocked()
            return
        }
        let expectedStopGeneration = currentStopGeneration()
        do {
            try start(resetRestartBudget: false, expectedStopGeneration: expectedStopGeneration)
        } catch {
            lastLaunchError = error.localizedDescription
            emit("[engine supervision] restart launch failed: \(error.localizedDescription)")
            if supervisionStartedByLockRecovery, !isLockRecoveryEnabled() {
                stopLockRecoveryLoopLocked()
                return
            }
            let willRetry = attempt < restartPolicy.maximumAttempts
            emitSupervisionState(
                .restartFailed(
                    attempt: attempt,
                    message: error.localizedDescription,
                    willRetry: willRetry
                )
            )
            // The next timer tick applies the next backoff slot.
        }
    }

    private func beginHandoffIfEnabled(
        replacingPID: pid_t?,
        socketPath: String,
        commandHint: String? = nil
    ) throws -> EngineHandoffGuard? {
        guard EngineHandoffGuard.isGateEnabled(featureFlagsPath: paths.featureFlagsPath) else {
            return nil
        }
        let defaultTTL = (commandHint?.contains(BossEngineBinary.bazelRunCommand) == true)
            ? EngineHandoffGuard.bazelRunTTL
            : EngineHandoffGuard.defaultTTL
        let ttl = handoffTTLOverride ?? defaultTTL
        do {
            let guardInstance = try EngineHandoffGuard.acquire(
                handoffPath: paths.handoffMarkerPath,
                socketPath: socketPath,
                replacingPID: replacingPID,
                ttl: ttl
            )
            setActiveHandoffToken(guardInstance.payload.handoffToken)
            return guardInstance
        } catch {
            emit("[engine handoff] failed to publish handoff marker at \(paths.handoffMarkerPath): \(error.localizedDescription)")
            throw error
        }
    }

    /// Active per-handoff token while `start()` / `restart()` is inside its
    /// launch critical section; `nil` outside a gated handoff.
    var activeHandoffToken: String? {
        handoffTokenLock.withLock { currentHandoffToken }
    }

    private func setActiveHandoffToken(_ token: String?) {
        handoffTokenLock.withLock { currentHandoffToken = token }
    }

    /// Environment passed to an app-launched engine process. Shared between
    /// `launchDetached` and sandboxed integration tests that spawn the fixture
    /// engine binary directly through `launchHandler`.
    func engineLaunchEnvironment(
        bossBinDir: String?,
        handoffToken: String? = nil,
        baseEnvironment: [String: String] = ProcessInfo.processInfo.environment
    ) -> [String: String] {
        var env = baseEnvironment
        // Tell the engine the app's pid explicitly. `bazel run`
        // daemonizes its server, which reparents the engine binary
        // away from the app's process tree, so `getppid()` and any
        // ancestor walk both miss the real app. The engine reads
        // BOSS_APP_PID to set its trust root for `RegisterAppSession`.
        env["BOSS_APP_PID"] = String(getpid())
        if let token = handoffToken ?? activeHandoffToken {
            env[EngineHandoffGuard.tokenEnvironmentKey] = token
        } else {
            env.removeValue(forKey: EngineHandoffGuard.tokenEnvironmentKey)
        }
        // The engine's tracing layer continues writing its bounded text log,
        // while direct startup failures from Rust's main function land in the
        // launch-error file for this controller to surface verbatim.
        env["BOSS_ENGINE_STDERR_LOGGING"] = "0"
        // BOSS_BIN_DIR tells the engine where its sibling CLIs live
        // (boss, bossctl, boss-event) in installed mode. The engine
        // propagates this to workers so they resolve the bundled copies
        // rather than any PATH match. Unset in dev mode (no bundle bin/).
        if let dir = bossBinDir {
            env["BOSS_BIN_DIR"] = dir
        }
        // When launched from Finder/Dock/launchctl, the app inherits a minimal
        // launchd GUI session PATH (/usr/bin:/bin:/usr/sbin:/sbin) that omits
        // developer tool directories. The engine and its cube subprocesses need
        // jj, mint, and other tools that live outside that minimal set.
        //
        // We prepend well-known locations rather than shelling out to read the
        // user's login-shell PATH (which would be more accurate but brittle — a
        // misbehaving shell init could hang the app or print garbage). Extra
        // segments that don't exist on a given machine are ignored by the kernel.
        env["PATH"] = augmentedPATH(current: env["PATH"] ?? "/usr/bin:/bin:/usr/sbin:/sbin")
        // If the user pasted an ANTHROPIC_API_KEY into Settings → Engine,
        // override whatever the launchd parent inherited so the Settings
        // value always wins (work item #735). When no Settings value is
        // stored, leave the inherited env entry untouched so a shell
        // `export ANTHROPIC_API_KEY=…` followed by `boss` from a terminal
        // continues to work for users who prefer that path.
        if let stored = APIKeyStore.readAnthropicApiKey() {
            env["ANTHROPIC_API_KEY"] = stored
        }
        return env
    }

    private func launchEngine(
        command: String,
        bossBinDir: String?,
        socketPath: String,
        handoffToken: String?
    ) throws -> pid_t {
        // Rotation happens ahead of the launch-handler seam so tests exercise it;
        // a failure is reported but never prevents the launch.
        EngineLaunchLog.preservePreviousOrReport(at: URL(fileURLWithPath: launchErrorPath)) { [weak self] message in
            self?.emit(message)
        }
        if let launchHandler {
            return try launchHandler(command, bossBinDir, socketPath)
        }
        return try launchDetached(
            command: command,
            bossBinDir: bossBinDir,
            socketPath: socketPath,
            handoffToken: handoffToken
        )
    }

    private var launchErrorPath: String {
        URL(fileURLWithPath: paths.pidPath)
            .deletingLastPathComponent()
            .appendingPathComponent("engine-launch.log")
            .path
    }

    private func launchDetached(
        command: String,
        bossBinDir: String?,
        socketPath: String,
        handoffToken: String?
    ) throws -> pid_t {
        let launchErrorPath = self.launchErrorPath
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: "/bin/zsh")
        // zsh's BG_NICE option (on by default) reduces the priority of any
        // job started with `&` by a non-interactive shell — nice(5) rather
        // than the caller's own nice(0) — because a `zsh -c` script has no
        // job control (monitor mode) active. That silently demoted the
        // detached engine, and everything it forks (the private tmux
        // server, then the coordinator's `claude` pane inside it) inherit
        // that nice(5) by plain fork inheritance. `NO_BG_NICE` keeps the
        // backgrounded engine at the same priority as this app.
        //
        // This only reaches a tmux server started by a post-fix engine: a
        // private server already running under the durable state-root socket
        // is never killed by this codebase, so on an existing install it
        // keeps the nice(5) it was born with even after this fix ships. After
        // upgrading, `tmux -S "$HOME/Library/Application Support/Boss/tmux.sock"
        // kill-server` (or a reboot) once so the next engine launch creates a
        // fresh server under this corrected priority. A leftover `-L boss`
        // server is drained at boot rather than relocated.
        let script = """
        setopt NO_BG_NICE
        nohup \(command) >/dev/null 2>\(shellQuote(launchErrorPath)) &
        child=$!
        print -r -- $child
        sleep 0.25
        if ! kill -0 $child 2>/dev/null; then
          wait $child
          exit $?
        fi
        """
        proc.arguments = ["-c", script]
        proc.currentDirectoryURL = URL(fileURLWithPath: launchDirectory, isDirectory: true)
        proc.environment = engineLaunchEnvironment(bossBinDir: bossBinDir, handoffToken: handoffToken)
        let output = Pipe()
        let shellError = Pipe()
        proc.standardOutput = output
        proc.standardError = shellError

        try proc.run()
        proc.waitUntilExit()
        let outputData = output.fileHandleForReading.readDataToEndOfFile()
        let shellErrorData = shellError.fileHandleForReading.readDataToEndOfFile()
        let childPID = String(data: outputData, encoding: .utf8)?
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .split(separator: "\n")
            .first
            .flatMap { pid_t($0) }
        if proc.terminationStatus != 0 {
            let shellMessage = String(data: shellErrorData, encoding: .utf8)?
                .trimmingCharacters(in: .whitespacesAndNewlines)
            throw controllerError(
                launchFailureMessage(
                    prefix: "engine process exited during launch with status \(proc.terminationStatus)",
                    launchErrorPath: launchErrorPath,
                    fallback: shellMessage
                ),
                code: Int(proc.terminationStatus)
            )
        }
        guard let childPID, childPID > 1 else {
            throw controllerError("detached engine launcher did not report the child pid")
        }

        // The frontend socket binds late in engine startup — after
        // `WorkDb::open`, the tmux preflight probe (which shells out to
        // tmux), and planner-run recovery — so a slow-but-healthy start can
        // legitimately outlast this window, especially the `bazel run`
        // command shape used in dev mode, where a cold build alone can
        // exceed it. Only the child actually exiting (checked every
        // iteration above) is treated as a launch failure; a still-running
        // child that simply hasn't bound its socket yet is not killed —
        // supervision (`checkEngineLiveness`) observes the outcome once the
        // socket comes up, or once the process actually exits.
        let readinessWindow: TimeInterval = command.contains(BossEngineBinary.bazelRunCommand) ? 120 : 30
        let deadline = Date().addingTimeInterval(readinessWindow)
        while Date() < deadline {
            if socketControl.isReachable(socketPath: socketPath, timeoutSeconds: 0.5) {
                return childPID
            }
            if !processObserver.isRunning(childPID) {
                throw controllerError(
                    launchFailureMessage(
                        prefix: "engine process pid=\(childPID) exited before its socket became reachable",
                        launchErrorPath: launchErrorPath,
                        fallback: nil
                    )
                )
            }
            Thread.sleep(forTimeInterval: 0.1)
        }

        emit(
            "[engine launch] pid=\(childPID) socket \(socketPath) not yet reachable after \(Int(readinessWindow))s; still running, leaving it to supervision rather than killing it"
        )
        return childPID
    }

    private func launchFailureMessage(prefix: String, launchErrorPath: String, fallback: String?) -> String {
        let data = try? Data(contentsOf: URL(fileURLWithPath: launchErrorPath))
        let tail = data.map { Data($0.suffix(32 * 1024)) }
        let engineError = tail.flatMap { String(data: $0, encoding: .utf8) }?
            .trimmingCharacters(in: .whitespacesAndNewlines)
        let detail = [engineError, fallback]
            .compactMap { $0 }
            .first { !$0.isEmpty }
        return detail.map { "\(prefix): \($0)" } ?? prefix
    }

    private func shellQuote(_ value: String) -> String {
        "'\(value.replacingOccurrences(of: "'", with: "'\"'\"'"))'"
    }

    /// Prepend standard developer-tool directories to PATH so the engine and its
    /// subprocesses (cube, jj, mint, cargo binaries) can be found when the app is
    /// launched from Finder/Dock/launchctl with a minimal launchd PATH.
    ///
    /// Order matches typical shell precedence: Apple Silicon Homebrew, Intel/manual
    /// Homebrew, LinkedIn corporate tools, Rust/Cargo, then user-local directories.
    /// Segments that don't exist on the current machine are harmless — the kernel
    /// skips non-existent PATH entries. The original launchd PATH is preserved at the
    /// end so system tools continue to resolve normally.
    private func augmentedPATH(current: String) -> String {
        let home = ProcessInfo.processInfo.environment["HOME"] ?? NSHomeDirectory()
        let extra = [
            "/opt/homebrew/bin",        // Apple Silicon Homebrew (jj, etc.)
            "/usr/local/bin",           // Intel Homebrew, manual installs
            "/usr/local/linkedin/bin",  // LinkedIn corporate tools (mint, etc.)
            "\(home)/.cargo/bin",       // Rust binaries (jj commonly installed here)
            "\(home)/bin",              // user-local binaries
            "\(home)/.local/bin",       // XDG-style user-local binaries
        ]
        // Deduplicate: keep the first occurrence of each segment.
        var seen = Set(current.split(separator: ":").map(String.init))
        let unique = extra.filter { seen.insert($0).inserted }
        let prefix = unique.joined(separator: ":")
        return prefix.isEmpty ? current : "\(prefix):\(current)"
    }

    private func discoverRunningEngine() -> RunningEngine? {
        for endpoint in paths.endpointPaths {
            guard socketControl.isReachable(socketPath: endpoint.socketPath) else {
                continue
            }
            // Peer credentials are direct, unforgeable proof of which
            // process owns the socket we just connected to; the pid file is
            // the deletable, potentially stale artefact this discovery step
            // otherwise leans on. Prefer the peer pid and only fall back to
            // the file when peer credentials aren't available.
            let pid = socketControl.peerPID(socketPath: endpoint.socketPath, timeoutSeconds: 1)
                ?? currentEnginePID(pidPath: endpoint.pidPath)
            return RunningEngine(
                socketPath: endpoint.socketPath,
                pidPath: endpoint.pidPath,
                pid: pid
            )
        }
        return nil
    }

    private func currentEnginePID(pidPath: String) -> pid_t? {
        guard let pid = readPIDFile(pidPath: pidPath) else {
            return nil
        }

        if !processObserver.isRunning(pid) {
            clearPIDFileIfOwned(pid: pid, pidPath: pidPath)
            return nil
        }

        guard processObserver.isLikelyEngine(pid) else {
            emit("[engine pid] pid file points to non-engine process pid=\(pid)")
            return nil
        }

        return pid
    }

    private func readPIDFile(pidPath: String) -> pid_t? {
        guard let content = try? String(contentsOfFile: pidPath, encoding: .utf8) else {
            return nil
        }

        let trimmed = content.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let value = Int32(trimmed), value > 1 else {
            return nil
        }
        return value
    }

    private func clearPIDFileIfOwned(pid: pid_t, pidPath: String) {
        guard let owner = readPIDFile(pidPath: pidPath), owner == pid else {
            return
        }
        try? FileManager.default.removeItem(atPath: pidPath)
    }

    private func stopRunningEngine(_ running: RunningEngine) throws {
        var fallbackPID = running.pid
        var rpcFailure: Error?
        var socketClosed = false
        do {
            fallbackPID = try socketControl.shutdown(
                socketPath: running.socketPath,
                tokenPath: paths.controlTokenPath,
                timeoutSeconds: 5
            ) ?? fallbackPID
            socketClosed = socketControl.waitForClose(
                socketPath: running.socketPath,
                timeoutSeconds: stopPolicy.socketCloseTimeout
            )
            if !socketClosed {
                rpcFailure = controllerError(
                    "shutdown RPC was accepted, but socket \(running.socketPath) remained reachable after \(Int(stopPolicy.socketCloseTimeout)) seconds"
                )
            }
        } catch {
            rpcFailure = error
        }

        guard let pid = fallbackPID else {
            throw controllerError(
                "engine at \(running.socketPath) \(socketClosed ? "closed its socket" : "is still reachable"), but no pid is available to confirm the process exited: \(rpcFailure?.localizedDescription ?? "unknown error")"
            )
        }

        try confirmProcessGone(pid: pid, pidPath: running.pidPath, failureContext: rpcFailure?.localizedDescription ?? "unknown error")
    }

    /// Wait for `pid` to exit, escalating SIGTERM then SIGKILL, and throw if
    /// death cannot be confirmed so no replacement engine is launched.
    private func confirmProcessGone(pid: pid_t, pidPath: String, failureContext: String) throws {
        if waitForProcessExit(pid: pid, timeout: stopPolicy.pidExitTimeout) {
            clearPIDFileIfOwned(pid: pid, pidPath: pidPath)
            return
        }

        guard processObserver.isRunning(pid) else {
            clearPIDFileIfOwned(pid: pid, pidPath: pidPath)
            return
        }
        guard processObserver.isLikelyEngine(pid) else {
            throw controllerError(
                "engine pid \(pid) is still alive after stop, but is not a running Boss engine: \(failureContext)"
            )
        }

        emit("[engine stop] pid=\(pid) still alive after socket close; sending SIGTERM")
        processObserver.sendSignal(pid, SIGTERM)
        if waitForProcessExit(pid: pid, timeout: stopPolicy.termWaitTimeout) {
            clearPIDFileIfOwned(pid: pid, pidPath: pidPath)
            return
        }

        emit("[engine stop] pid=\(pid) still alive after SIGTERM; sending SIGKILL")
        processObserver.sendSignal(pid, SIGKILL)
        if waitForProcessExit(pid: pid, timeout: stopPolicy.killWaitTimeout) {
            clearPIDFileIfOwned(pid: pid, pidPath: pidPath)
            return
        }

        throw controllerError(
            "engine pid \(pid) is still alive after SIGKILL; refusing to launch a replacement"
        )
    }

    /// Before any replacement launch: an engine whose socket is already closed
    /// (or whose earlier stop failed) can still be alive and named by its pid
    /// file. Route a validated live pid through the bounded exit wait and
    /// escalation, and throw if it cannot be confirmed gone.
    private func ensureNoLiveEngineProcess() throws {
        for endpoint in paths.endpointPaths {
            guard let pid = currentEnginePID(pidPath: endpoint.pidPath) else {
                continue
            }
            emit("[engine launch] pid=\(pid) from \(endpoint.pidPath) is still alive with no reachable socket; waiting for it to exit")
            try confirmProcessGone(
                pid: pid,
                pidPath: endpoint.pidPath,
                failureContext: "socket \(endpoint.socketPath) was not reachable"
            )
        }
    }

    /// Poll until `pid` is gone or `timeout` elapses. Socket close is not
    /// treated as process exit.
    private func waitForProcessExit(pid: pid_t, timeout: TimeInterval) -> Bool {
        let deadline = Date().addingTimeInterval(timeout)
        while Date() < deadline {
            if !processObserver.isRunning(pid) {
                return true
            }
            Thread.sleep(forTimeInterval: stopPolicy.pollInterval)
        }
        return !processObserver.isRunning(pid)
    }

    private func describe(_ running: RunningEngine) -> String {
        if let pid = running.pid {
            return "pid=\(pid) socket=\(running.socketPath)"
        }
        return "socket=\(running.socketPath) (pid file absent)"
    }

    private func controllerError(_ message: String, code: Int = 1) -> NSError {
        NSError(
            domain: "Boss.EngineProcessController",
            code: code,
            userInfo: [NSLocalizedDescriptionKey: message]
        )
    }

    private func reportLaunchFailure(_ error: Error, attempt: Int?, willRetry: Bool) {
        let message = error.localizedDescription
        lastLaunchError = message
        emit("[engine launch] failed: \(message)")
        supervisionQueue.async { [weak self] in
            self?.emitSupervisionState(
                .restartFailed(attempt: attempt, message: message, willRetry: willRetry)
            )
        }
    }

    private func withStartLock<T>(_ body: () throws -> T) throws -> T {
        let lockDirectory = URL(fileURLWithPath: lockFilePath).deletingLastPathComponent()
        try FileManager.default.createDirectory(at: lockDirectory, withIntermediateDirectories: true)
        let fd = open(lockFilePath, O_CREAT | O_RDWR | O_CLOEXEC, 0o600)
        guard fd >= 0 else {
            throw NSError(
                domain: "Boss.EngineProcessController",
                code: Int(errno),
                userInfo: [NSLocalizedDescriptionKey: "failed to open lock file: \(lockFilePath)"]
            )
        }

        defer {
            close(fd)
        }

        guard flock(fd, LOCK_EX) == 0 else {
            throw NSError(
                domain: "Boss.EngineProcessController",
                code: Int(errno),
                userInfo: [NSLocalizedDescriptionKey: "failed to acquire engine start lock"]
            )
        }

        defer {
            _ = flock(fd, LOCK_UN)
        }

        return try body()
    }

    private func emit(_ line: String) {
        Task { @MainActor in
            self.onOutputLine?(line)
        }
    }

    private func notifyEngineReady() {
        Task { @MainActor in
            self.onEngineReady?()
        }
    }

    private var isSupervisionStopped: Bool {
        supervisionStopLock.lock()
        defer { supervisionStopLock.unlock() }
        return supervisionStopped
    }

    private func currentStopGeneration() -> UInt64 {
        supervisionStopLock.lock()
        defer { supervisionStopLock.unlock() }
        return stopGeneration
    }

    private func setSupervisionStopped(_ stopped: Bool, incrementGeneration: Bool = false) {
        supervisionStopLock.lock()
        supervisionStopped = stopped
        if incrementGeneration {
            stopGeneration &+= 1
        }
        supervisionStopLock.unlock()
    }

    /// Must be called from `supervisionQueue`, which serializes state changes.
    private func emitSupervisionState(_ state: EngineSupervisionState) {
        guard state != lastSupervisionState else { return }
        lastSupervisionState = state
        Task { @MainActor in
            self.onSupervisionStateChange?(state)
        }
    }
}
