import AppKit
import Darwin
import Foundation
import os

/// Holds a Mach thread send right and releases it on deinit, preventing
/// port leaks and races between `stop()` and an in-flight watchdog tick.
final class MainThreadPortBox: @unchecked Sendable {
    let port: thread_t

    init(_ port: thread_t) {
        self.port = port
    }

    deinit {
        if port != 0 {
            mach_port_deallocate(mach_task_self_, port)
        }
    }

    /// Read `THREAD_BASIC_INFO` for this thread (CPU time + run state).
    /// Returns `nil` when the kernel refuses the query.
    func basicInfo() -> (cpuSeconds: Double, runState: Int32)? {
        var info = thread_basic_info()
        var count = mach_msg_type_number_t(
            MemoryLayout<thread_basic_info>.size / MemoryLayout<integer_t>.size
        )
        let kr = withUnsafeMutablePointer(to: &info) {
            $0.withMemoryRebound(to: integer_t.self, capacity: Int(count)) {
                thread_info(port, thread_flavor_t(THREAD_BASIC_INFO), $0, &count)
            }
        }
        guard kr == KERN_SUCCESS else { return nil }
        let seconds = Double(info.user_time.seconds + info.system_time.seconds)
            + Double(info.user_time.microseconds + info.system_time.microseconds) / 1_000_000.0
        return (seconds, info.run_state)
    }
}

/// Counts snapshotted lazily (default 1 Hz) on the main thread for
/// responsiveness summaries and stall records.
struct ResponsivenessCounts: Sendable, Equatable {
    var openWindows: Int
    var chatItems: Int
    var mountedChatRows: Int
    var agents: Int
    var tasks: Int

    static let empty = ResponsivenessCounts(
        openWindows: 0, chatItems: 0, mountedChatRows: 0, agents: 0, tasks: 0
    )
}

/// Point-in-time UI context captured on the main-thread heartbeat.
struct ResponsivenessContext: Sendable, Equatable {
    var appVersion: String
    var windowTitle: String
    var screen: String
    var panel: String?
    var counts: ResponsivenessCounts?
}

/// Pure budget that restricts stack capture to bad minutes and caps how many
/// stacks are stored per minute and per hour.
struct StallStackBudget: Sendable {
    var severeStallMs: Double
    var badMinuteStallThreshold: Int
    var badMinuteTotalStallMs: Double
    var maxStacksPerMinute: Int
    var maxStacksPerHour: Int

    private(set) var stacksThisMinute: Int = 0
    private(set) var stacksThisHour: Int = 0
    private var hourStartNanos: UInt64 = 0

    init(
        severeStallMs: Double = 1000,
        badMinuteStallThreshold: Int = 3,
        badMinuteTotalStallMs: Double = 1000,
        maxStacksPerMinute: Int = 3,
        maxStacksPerHour: Int = 12
    ) {
        self.severeStallMs = severeStallMs
        self.badMinuteStallThreshold = badMinuteStallThreshold
        self.badMinuteTotalStallMs = badMinuteTotalStallMs
        self.maxStacksPerMinute = maxStacksPerMinute
        self.maxStacksPerHour = maxStacksPerHour
    }

    mutating func resetMinute() {
        stacksThisMinute = 0
    }

    /// Decide whether a freeze in the current minute may capture a stack.
    /// If allowed, consumes one slot from both minute and hour budgets.
    mutating func tryConsume(
        nowNanos: UInt64,
        durationMs: Double,
        minuteStallCount: Int,
        minuteTotalStallMs: Double
    ) -> (allowed: Bool, omittedReason: String?) {
        if hourStartNanos == 0 || nowNanos &- hourStartNanos >= 3_600_000_000_000 {
            hourStartNanos = nowNanos
            stacksThisHour = 0
        }
        let isBadMinute = durationMs >= severeStallMs
            || minuteStallCount >= badMinuteStallThreshold
            || minuteTotalStallMs >= badMinuteTotalStallMs
        guard isBadMinute else {
            return (false, "good-minute")
        }
        guard stacksThisMinute < maxStacksPerMinute else {
            return (false, "minute-budget")
        }
        guard stacksThisHour < maxStacksPerHour else {
            return (false, "hour-budget")
        }
        stacksThisMinute += 1
        stacksThisHour += 1
        return (true, nil)
    }
}

/// Default-on main-thread responsiveness monitor and hang watchdog.
///
/// Controlled by `boss.uiStalls.monitoring` in `UserDefaults` (`BossDefaults.store`).
/// Absent key defaults to **on**; an explicitly saved `false` is respected and
/// never overwritten. When off, there are no heartbeat or watchdog timers, no
/// watchdog queue, and no minute records.
///
/// Two timers cooperate when enabled:
///   * a **heartbeat** on the main queue stamps a monotonic timestamp,
///     the responsible screen/panel, and (at 1 Hz) lightweight counts;
///   * a **watchdog** on a background queue polls every `pollIntervalMs`,
///     detects overdue heartbeats, writes an `"ongoing"` record immediately
///     (so a freeze that never ends still leaves a record), checkpoints long
///     freezes, finalizes resolved freezes with their exact duration, and
///     emits one responsiveness summary line per minute.
///
/// `THREAD_BASIC_INFO` (main-thread CPU + run state) and `getloadavg` run
/// exclusively on the watchdog background queue so the main thread pays
/// essentially nothing.
///
/// Capture keeps raw return addresses only and captures stacks only in bad
/// minutes (capped per minute and per hour). Symbolication runs on
/// [[StallLog]]'s serial writer queue only for lines that actually carry a
/// stack.
final class MainThreadStallMonitor: @unchecked Sendable {
    static let shared = MainThreadStallMonitor()

    /// `UserDefaults` key for the App (local) off switch in Settings → Feature Flags.
    /// Absent key defaults to `true` (on); a saved `false` is respected.
    static let enabledKey = "boss.uiStalls.monitoring"

    static func isEnabled(in defaults: UserDefaults = BossDefaults.store) -> Bool {
        defaults.object(forKey: enabledKey) as? Bool ?? true
    }

    func applyEnabledFromDefaults(_ defaults: UserDefaults = BossDefaults.store) {
        dispatchPrecondition(condition: .onQueue(.main))
        if Self.isEnabled(in: defaults) {
            start()
        } else {
            stop()
        }
    }

    /// Monotonic thread CPU time in nanoseconds for the calling thread.
    @inline(__always)
    static func currentThreadCpuNanos() -> UInt64 {
        clock_gettime_nsec_np(CLOCK_THREAD_CPUTIME_ID)
    }

    /// Shallow depth used for the idle-wait check before committing a
    /// full-depth backtrace walk.
    private static let idleWaitCheckDepth = 8

    typealias ContextProvider = @MainActor @Sendable (_ includeCounts: Bool) -> ResponsivenessContext
    typealias BacktraceCapture = @Sendable (_ thread: thread_t, _ maxFrames: Int) -> [UInt]

    /// Monotonic timestamp captured once when the monitor type is first loaded,
    /// used to report process/app uptime rather than machine boot uptime.
    private static let processStartNanos: UInt64 = DispatchTime.now().uptimeNanoseconds

    static func appUptimeSeconds(nowNanos: UInt64, startNanos: UInt64 = processStartNanos) -> Double {
        guard nowNanos >= startNanos else { return 0 }
        return Double(nowNanos - startNanos) / 1_000_000_000.0
    }

    struct Config: Sendable {
        var heartbeatIntervalMs: Double = 100
        var thresholdMs: Double = 250
        var pollIntervalMs: Double = 50
        /// Deep enough to capture SwiftUI layout stacks beyond 64 frames.
        var maxFrames: Int = 256
        var minRecordIntervalMs: Double = 100
        var minuteIntervalSeconds: Double = 60
        /// Checkpoint interval for ongoing freezes written to disk.
        var ongoingCheckpointMs: Double = 1000
        /// Immediate stack-capture trigger for a single severe freeze.
        var severeStallMs: Double = 1000
        /// Bad-minute trigger: number of freezes in the current minute.
        var badMinuteStallThreshold: Int = 3
        /// Bad-minute trigger: cumulative freeze time in the current minute.
        var badMinuteTotalStallMs: Double = 1000
        var maxStacksPerMinute: Int = 3
        var maxStacksPerHour: Int = 12
        /// Main-thread CPU burn (ms) above which a late heartbeat is never
        /// discarded as an idle wait.
        var cpuBusyThresholdMs: Double = 20
        /// How often heavyweight-ish counts (tasks, windows, chat) refresh.
        var countsRefreshIntervalMs: Double = 1000
        /// Explicit app version override (defaults to bundle version).
        var appVersionOverride: String? = nil
    }

    let log: StallLog
    private let config: Config
    private let contextProviderLock = OSAllocatedUnfairLock<ContextProvider?>(initialState: nil)
    private let backtraceCaptureLock = OSAllocatedUnfairLock<BacktraceCapture>(
        initialState: { thread, maxFrames in
            MainThreadBacktrace.capture(thread: thread, maxFrames: maxFrames)
        }
    )
    private let beforeClaimBeatHookLock = OSAllocatedUnfairLock<(@Sendable () -> Void)?>(initialState: nil)

    var contextProvider: ContextProvider? {
        get { contextProviderLock.withLock { $0 } }
        set { contextProviderLock.withLock { $0 = newValue } }
    }

    /// Backtrace capture implementation. Defaults to [[MainThreadBacktrace.capture]];
    /// tests may override it to observe capture depths and counts.
    var backtraceCapture: BacktraceCapture {
        get { backtraceCaptureLock.withLock { $0 } }
        set { backtraceCaptureLock.withLock { $0 = newValue } }
    }

    /// Optional hook invoked right before the watchdog atomically claims
    /// `recordedBeat`, allowing deterministic tests for beat advancement races.
    var beforeClaimBeatHookForTesting: (@Sendable () -> Void)? {
        get { beforeClaimBeatHookLock.withLock { $0 } }
        set { beforeClaimBeatHookLock.withLock { $0 = newValue } }
    }

    var thresholdMs: Double { config.thresholdMs }
    var isRunning: Bool { running }
    var hasHeartbeatTimer: Bool { heartbeatTimer != nil }
    var hasWatchdogTimer: Bool { watchdogTimer != nil }
    var hasWatchdogQueue: Bool { watchdogQueue != nil }

    private struct RecoveryEvent: Sendable {
        let beat: UInt64
        let startNanos: UInt64
        let endNanos: UInt64
        let durationMs: Double
        let startCpuSeconds: Double?
        let endCpuSeconds: Double?
    }

    private struct State: Sendable {
        var lastBeatNanos: UInt64 = 0
        var lastBeatCpuSeconds: Double? = nil
        var beat: UInt64 = 0
        var recordedBeat: UInt64 = .max
        var context: String = "—"
        var screen: String = "unknown"
        var panel: String? = nil
        var openWindows: Int = 0
        var chatItems: Int = 0
        var mountedChatRows: Int = 0
        var agents: Int = 0
        var tasks: Int = 0
        var lastCountsNanos: UInt64 = 0
        var pendingRecovery: RecoveryEvent? = nil
    }
    private let state = OSAllocatedUnfairLock(initialState: State())

    private struct MonitorCostState: Sendable {
        var heartbeatCpuNanos: UInt64 = 0
        var heartbeatMaxCpuNanos: UInt64 = 0
        var watchdogCpuNanos: UInt64 = 0
    }
    private let monitorCost = OSAllocatedUnfairLock(initialState: MonitorCostState())

    private struct OngoingEpisode {
        let id: UUID
        let beat: UInt64
        let startCpuSeconds: Double?
        var lastFlushedDurationMs: Double
        var creditedDurationMs: Double
        var stackCaptured: Bool
        var lastLoadAvg1m: Double
    }

    private struct MinuteWindow {
        var startNanos: UInt64
        var startCpuSeconds: Double?
        var freezeCount: Int = 0
        var freezeTotalMs: Double = 0
        var freezeMaxMs: Double = 0
        var stacksCaptured: Int = 0
    }

    // Touched only from `start()`/`stop()` on the main thread.
    private var heartbeatTimer: DispatchSourceTimer?
    private var watchdogTimer: DispatchSourceTimer?
    private var watchdogQueue: DispatchQueue?
    private var mainThreadPort: MainThreadPortBox?
    private var running = false

    // Touched only on `watchdogQueue` (or synchronously in `stop()` after
    // cancelling the timer).
    private var ongoingEpisode: OngoingEpisode?
    private var lastRecordNanos: UInt64 = 0
    private var lastIdleCheckBeat: UInt64 = .max
    private var lastIdleCheckNanos: UInt64 = 0
    private var stackBudget: StallStackBudget
    private var minuteWindow = MinuteWindow(startNanos: 0, startCpuSeconds: nil)

    init(config: Config = Config(), log: StallLog = .shared) {
        self.config = config
        self.log = log
        self.stackBudget = StallStackBudget(
            severeStallMs: config.severeStallMs,
            badMinuteStallThreshold: config.badMinuteStallThreshold,
            badMinuteTotalStallMs: config.badMinuteTotalStallMs,
            maxStacksPerMinute: config.maxStacksPerMinute,
            maxStacksPerHour: config.maxStacksPerHour
        )
    }

    /// Cached app version string (resolved once).
    static let bundleAppVersion: String = {
        if let full = Bundle.main.object(forInfoDictionaryKey: "BossFullVersion") as? String, !full.isEmpty {
            return full
        }
        if let short = Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String, !short.isEmpty {
            return short
        }
        return "unknown"
    }()

    var resolvedAppVersion: String {
        config.appVersionOverride ?? Self.bundleAppVersion
    }

    /// Begin monitoring. Must be called on the main thread. Idempotent.
    func start() {
        dispatchPrecondition(condition: .onQueue(.main))
        guard !running else { return }
        running = true

        let portBox = MainThreadPortBox(mach_thread_self())
        mainThreadPort = portBox
        let initialCpu = portBox.basicInfo()?.cpuSeconds

        let now = DispatchTime.now().uptimeNanoseconds
        let initialCtx = MainActor.assumeIsolated { captureContext(includeCounts: true) }
        state.withLock {
            $0.lastBeatNanos = now
            $0.lastBeatCpuSeconds = initialCpu
            $0.beat = 0
            $0.recordedBeat = .max
            $0.context = initialCtx.windowTitle
            $0.screen = initialCtx.screen
            $0.panel = initialCtx.panel
            if let counts = initialCtx.counts {
                $0.openWindows = counts.openWindows
                $0.chatItems = counts.chatItems
                $0.mountedChatRows = counts.mountedChatRows
                $0.agents = counts.agents
                $0.tasks = counts.tasks
                $0.lastCountsNanos = now
            }
            $0.pendingRecovery = nil
        }
        ongoingEpisode = nil
        lastRecordNanos = 0
        lastIdleCheckBeat = .max
        lastIdleCheckNanos = 0
        monitorCost.withLock { $0 = MonitorCostState() }
        _ = log.drainWriterCpuNanos()
        stackBudget = StallStackBudget(
            severeStallMs: config.severeStallMs,
            badMinuteStallThreshold: config.badMinuteStallThreshold,
            badMinuteTotalStallMs: config.badMinuteTotalStallMs,
            maxStacksPerMinute: config.maxStacksPerMinute,
            maxStacksPerHour: config.maxStacksPerHour
        )
        minuteWindow = MinuteWindow(startNanos: now, startCpuSeconds: initialCpu)

        let interval = DispatchTimeInterval.milliseconds(max(1, Int(config.heartbeatIntervalMs)))
        let hb = DispatchSource.makeTimerSource(queue: .main)
        hb.schedule(deadline: .now() + interval, repeating: interval, leeway: .milliseconds(10))
        hb.setEventHandler { [weak self] in self?.beat() }
        hb.resume()
        heartbeatTimer = hb

        let queue = DispatchQueue(
            label: "boss.diagnostics.stall-watchdog",
            qos: .utility
        )
        watchdogQueue = queue

        let poll = DispatchTimeInterval.milliseconds(max(1, Int(config.pollIntervalMs)))
        let wd = DispatchSource.makeTimerSource(queue: queue)
        wd.schedule(deadline: .now() + poll, repeating: poll, leeway: .milliseconds(10))
        wd.setEventHandler { [weak self] in self?.tick() }
        wd.resume()
        watchdogTimer = wd
    }

    /// Tear down timers and the watchdog queue, flushing any pending recovery
    /// or ongoing freeze checkpoint so nothing is lost on stop. Idempotent.
    func stop() {
        dispatchPrecondition(condition: .onQueue(.main))
        heartbeatTimer?.cancel()
        watchdogTimer?.cancel()
        heartbeatTimer = nil
        watchdogTimer = nil
        if let queue = watchdogQueue {
            let now = DispatchTime.now().uptimeNanoseconds
            queue.sync { [self] in
                drainPendingRecovery(nowNanos: now)
                if let ep = ongoingEpisode {
                    let snap = state.withLock { $0 }
                    let dur = StallDetector.stallDurationMs(
                        lastHeartbeatNanos: snap.lastBeatNanos,
                        nowNanos: now,
                        thresholdMs: config.thresholdMs
                    ) ?? ep.creditedDurationMs
                    let cpuInfo = mainThreadPort?.basicInfo()
                    let cpuDeltaMs = Self.cpuDeltaMs(start: ep.startCpuSeconds, end: cpuInfo?.cpuSeconds)
                    let cpuPct = (cpuDeltaMs != nil && dur > 0) ? (cpuDeltaMs! / dur) * 100.0 : nil
                    let load = Self.systemLoadAverage()
                    log.updateEpisode(
                        id: ep.id,
                        durationMs: dur,
                        phase: StallRecord.phaseResolved,
                        ongoing: false,
                        mainCpuMs: cpuDeltaMs,
                        mainCpuPct: cpuPct,
                        loadAvg1m: load.0,
                        writeToDisk: true,
                        emitBacktrace: false
                    )
                    ongoingEpisode = nil
                }
            }
        }
        watchdogQueue = nil
        mainThreadPort = nil
        running = false
    }

    /// Heartbeat — runs on the main queue. Keeps work minimal: stamps the
    /// monotonic clock and CPU time, captures screen/panel, and refreshes counts at 1 Hz.
    func beat() {
        let cpuStart = Self.currentThreadCpuNanos()
        defer {
            let cpuEnd = Self.currentThreadCpuNanos()
            let delta = cpuEnd >= cpuStart ? cpuEnd - cpuStart : 0
            monitorCost.withLock { cost in
                cost.heartbeatCpuNanos &+= delta
                if delta > cost.heartbeatMaxCpuNanos {
                    cost.heartbeatMaxCpuNanos = delta
                }
            }
        }
        let now = DispatchTime.now().uptimeNanoseconds
        let currentCpu = mainThreadPort?.basicInfo()?.cpuSeconds
        let needsCounts = state.withLock { s in
            s.lastCountsNanos == 0 || Double(now &- s.lastCountsNanos) / 1_000_000.0 >= config.countsRefreshIntervalMs
        }
        let ctx = MainActor.assumeIsolated { captureContext(includeCounts: needsCounts) }
        state.withLock { s in
            let prevLast = s.lastBeatNanos
            let prevBeat = s.beat
            let prevCpu = s.lastBeatCpuSeconds
            if prevBeat == s.recordedBeat && prevLast > 0 && now > prevLast {
                let elapsedMs = Double(now - prevLast) / 1_000_000.0
                s.pendingRecovery = RecoveryEvent(
                    beat: prevBeat,
                    startNanos: prevLast,
                    endNanos: now,
                    durationMs: elapsedMs,
                    startCpuSeconds: prevCpu,
                    endCpuSeconds: currentCpu
                )
            }
            s.lastBeatNanos = now
            s.lastBeatCpuSeconds = currentCpu
            s.beat &+= 1
            s.context = ctx.windowTitle
            s.screen = ctx.screen
            s.panel = ctx.panel
            if let counts = ctx.counts {
                s.openWindows = counts.openWindows
                s.chatItems = counts.chatItems
                s.mountedChatRows = counts.mountedChatRows
                s.agents = counts.agents
                s.tasks = counts.tasks
                s.lastCountsNanos = now
            }
        }
    }

    func tick() {
        let wdCpuStart = Self.currentThreadCpuNanos()
        defer {
            let wdCpuEnd = Self.currentThreadCpuNanos()
            let delta = wdCpuEnd >= wdCpuStart ? wdCpuEnd - wdCpuStart : 0
            monitorCost.withLock { $0.watchdogCpuNanos &+= delta }
        }
        let now = DispatchTime.now().uptimeNanoseconds
        drainPendingRecovery(nowNanos: now)
        maybeEmitMinuteSummary(nowNanos: now)

        let snap = state.withLock { $0 }
        guard let durationMs = StallDetector.stallDurationMs(
            lastHeartbeatNanos: snap.lastBeatNanos,
            nowNanos: now,
            thresholdMs: config.thresholdMs
        ) else {
            return
        }

        // Ongoing episode already detected on this heartbeat sequence.
        if snap.beat == snap.recordedBeat {
            if var ep = ongoingEpisode, ep.beat == snap.beat {
                let cpuInfo = mainThreadPort?.basicInfo()
                let cpuDeltaMs = Self.cpuDeltaMs(start: ep.startCpuSeconds, end: cpuInfo?.cpuSeconds)
                let cpuPct = (cpuDeltaMs != nil && durationMs > 0) ? (cpuDeltaMs! / durationMs) * 100.0 : nil
                let load = Self.systemLoadAverage()

                if durationMs > ep.creditedDurationMs {
                    minuteWindow.freezeTotalMs += durationMs - ep.creditedDurationMs
                    ep.creditedDurationMs = durationMs
                }
                if durationMs > minuteWindow.freezeMaxMs {
                    minuteWindow.freezeMaxMs = durationMs
                }
                ep.lastLoadAvg1m = load.0

                // If this episode started in a good minute without a stack and
                // just crossed `severeStallMs`, capture a stack now (once).
                var capturedFrames: [UInt]? = nil
                var truncated: Bool? = nil
                var shouldEmitStack = false
                if !ep.stackCaptured && durationMs >= config.severeStallMs {
                    let budget = stackBudget.tryConsume(
                        nowNanos: now,
                        durationMs: durationMs,
                        minuteStallCount: minuteWindow.freezeCount,
                        minuteTotalStallMs: minuteWindow.freezeTotalMs
                    )
                    if budget.allowed, let port = mainThreadPort?.port {
                        let capture = backtraceCapture
                        let frames = capture(port, config.maxFrames)
                        if !frames.isEmpty {
                            capturedFrames = frames
                            truncated = frames.count >= config.maxFrames
                            ep.stackCaptured = true
                            minuteWindow.stacksCaptured += 1
                            shouldEmitStack = true
                        }
                    }
                }

                let checkpointStep = Self.checkpointIntervalMs(
                    lastFlushedMs: ep.lastFlushedDurationMs,
                    baseIntervalMs: config.ongoingCheckpointMs
                )
                let shouldCheckpoint = shouldEmitStack || durationMs >= ep.lastFlushedDurationMs + checkpointStep
                if shouldCheckpoint {
                    ep.lastFlushedDurationMs = durationMs
                }
                ongoingEpisode = ep

                log.updateEpisode(
                    id: ep.id,
                    durationMs: durationMs,
                    phase: StallRecord.phaseOngoing,
                    ongoing: true,
                    frameAddresses: capturedFrames,
                    mainCpuMs: cpuDeltaMs,
                    mainCpuPct: cpuPct,
                    loadAvg1m: load.0,
                    frameCountTruncated: truncated,
                    writeToDisk: shouldCheckpoint,
                    emitBacktrace: shouldEmitStack
                )
            }
            return
        }

        // Soft floor on *new* record frequency (must run before committing
        // `recordedBeat` so rejected episodes remain retryable).
        guard Self.acceptsNewRecord(
            nowNanos: now,
            lastRecordNanos: lastRecordNanos,
            minRecordIntervalMs: config.minRecordIntervalMs
        ) else {
            return
        }

        // Rate-limit repeated idle-wait probes on the same heartbeat so an
        // idle sample does not permanently mask a later freeze on that beat.
        if lastIdleCheckBeat == snap.beat {
            let recheckMs = max(100, config.pollIntervalMs)
            guard Self.acceptsNewRecord(
                nowNanos: now,
                lastRecordNanos: lastIdleCheckNanos,
                minRecordIntervalMs: recheckMs
            ) else {
                return
            }
        }

        let cpuInfo = mainThreadPort?.basicInfo()
        let startCpu = snap.lastBeatCpuSeconds ?? cpuInfo?.cpuSeconds
        let cpuDeltaMs = Self.cpuDeltaMs(start: startCpu, end: cpuInfo?.cpuSeconds)
        let load = Self.systemLoadAverage()
        let processors = ProcessInfo.processInfo.activeProcessorCount

        let port = mainThreadPort?.port ?? 0
        let capture = backtraceCapture

        // Check whether the thread is genuinely parked in the idle run loop
        // with minimal CPU burn using only a shallow walk (no full 256-frame
        // walk unless the stack budget allows it). Never commit `recordedBeat`
        // on an idle result so a subsequent freeze on this beat is still caught.
        if let runState = cpuInfo?.runState,
           runState == TH_STATE_WAITING,
           (cpuDeltaMs ?? 0) < config.cpuBusyThresholdMs,
           port != 0
        {
            let shallowFrames = capture(port, Self.idleWaitCheckDepth)
            if MainThreadBacktrace.isWaitingInIdleRunLoop(
                runState: runState,
                cpuDeltaMs: cpuDeltaMs ?? 0,
                addresses: shallowFrames,
                cpuBusyThresholdMs: config.cpuBusyThresholdMs,
                waitCheckDepth: Self.idleWaitCheckDepth
            ) {
                lastIdleCheckBeat = snap.beat
                lastIdleCheckNanos = now
                ongoingEpisode = nil
                return
            }
        }

        // Allow tests to deterministically advance the heartbeat between
        // snapshot and atomic claim.
        if let hook = beforeClaimBeatHookLock.withLock({ $0 }) {
            hook()
        }

        // Atomically claim the snapshotted beat; if a heartbeat ran in the
        // meantime, the freeze has already recovered so do not leave an
        // orphaned ongoing episode.
        let claimed = state.withLock { s -> Bool in
            guard s.beat == snap.beat else { return false }
            s.recordedBeat = snap.beat
            return true
        }
        guard claimed else {
            return
        }

        lastIdleCheckBeat = .max
        lastIdleCheckNanos = 0

        minuteWindow.freezeCount += 1
        minuteWindow.freezeTotalMs += durationMs
        if durationMs > minuteWindow.freezeMaxMs {
            minuteWindow.freezeMaxMs = durationMs
        }

        let budget = stackBudget.tryConsume(
            nowNanos: now,
            durationMs: durationMs,
            minuteStallCount: minuteWindow.freezeCount,
            minuteTotalStallMs: minuteWindow.freezeTotalMs
        )
        let storedFrames: [UInt]
        let truncated: Bool?
        if budget.allowed && port != 0 {
            let rawFrames = capture(port, config.maxFrames)
            storedFrames = rawFrames
            truncated = rawFrames.count >= config.maxFrames
        } else {
            storedFrames = []
            truncated = nil
        }
        if budget.allowed && !storedFrames.isEmpty {
            minuteWindow.stacksCaptured += 1
        }
        let cpuPct = (cpuDeltaMs != nil && durationMs > 0) ? (cpuDeltaMs! / durationMs) * 100.0 : nil

        let record = StallRecord(
            tsEpochMs: Int64(Date().timeIntervalSince1970 * 1000),
            durationMs: durationMs,
            heartbeatIntervalMs: config.heartbeatIntervalMs,
            thresholdMs: config.thresholdMs,
            context: snap.context,
            frameAddresses: storedFrames,
            phase: StallRecord.phaseOngoing,
            ongoing: true,
            appVersion: resolvedAppVersion,
            uptimeSecs: Self.appUptimeSeconds(nowNanos: now),
            screen: snap.screen,
            panel: snap.panel,
            openWindows: snap.openWindows,
            chatItems: snap.chatItems,
            mountedChatRows: snap.mountedChatRows,
            agents: snap.agents,
            tasks: snap.tasks,
            mainCpuMs: cpuDeltaMs,
            mainCpuPct: cpuPct,
            loadAvg1m: load.0,
            processors: processors,
            stackOmittedReason: budget.allowed ? nil : budget.omittedReason,
            frameCountTruncated: truncated
        )
        ongoingEpisode = OngoingEpisode(
            id: record.id,
            beat: snap.beat,
            startCpuSeconds: startCpu,
            lastFlushedDurationMs: durationMs,
            creditedDurationMs: durationMs,
            stackCaptured: budget.allowed && !storedFrames.isEmpty,
            lastLoadAvg1m: load.0
        )
        lastRecordNanos = now
        log.record(record)
    }

    private func drainPendingRecovery(nowNanos: UInt64) {
        let recovery: RecoveryEvent? = state.withLock { s in
            defer { s.pendingRecovery = nil }
            return s.pendingRecovery
        }
        guard let recovery, let ep = ongoingEpisode, ep.beat == recovery.beat else { return }

        let finalDurationMs = max(ep.creditedDurationMs, recovery.durationMs)
        let endCpu = recovery.endCpuSeconds ?? mainThreadPort?.basicInfo()?.cpuSeconds
        let startCpu = ep.startCpuSeconds ?? recovery.startCpuSeconds
        let cpuDeltaMs = Self.cpuDeltaMs(start: startCpu, end: endCpu)
        let cpuPct = (cpuDeltaMs != nil && finalDurationMs > 0) ? (cpuDeltaMs! / finalDurationMs) * 100.0 : nil
        let load = Self.systemLoadAverage()

        if finalDurationMs > ep.creditedDurationMs {
            minuteWindow.freezeTotalMs += finalDurationMs - ep.creditedDurationMs
        }
        if finalDurationMs > minuteWindow.freezeMaxMs {
            minuteWindow.freezeMaxMs = finalDurationMs
        }

        log.updateEpisode(
            id: ep.id,
            durationMs: finalDurationMs,
            phase: StallRecord.phaseResolved,
            ongoing: false,
            mainCpuMs: cpuDeltaMs,
            mainCpuPct: cpuPct,
            loadAvg1m: load.0,
            writeToDisk: true,
            emitBacktrace: false
        )
        ongoingEpisode = nil
    }

    private func maybeEmitMinuteSummary(nowNanos: UInt64) {
        guard config.minuteIntervalSeconds > 0 else { return }
        if minuteWindow.startNanos == 0 {
            minuteWindow.startNanos = nowNanos
            minuteWindow.startCpuSeconds = mainThreadPort?.basicInfo()?.cpuSeconds
            return
        }
        let elapsedSeconds = Double(nowNanos &- minuteWindow.startNanos) / 1_000_000_000.0
        guard elapsedSeconds >= config.minuteIntervalSeconds else { return }

        let snap = state.withLock { $0 }
        let currentCpu = mainThreadPort?.basicInfo()?.cpuSeconds
        let cpuMs = Self.cpuDeltaMs(start: minuteWindow.startCpuSeconds, end: currentCpu) ?? 0
        let cpuPct = elapsedSeconds > 0 ? (cpuMs / 1000.0) / elapsedSeconds * 100.0 : 0
        let load = Self.systemLoadAverage()
        let cost = monitorCost.withLock { c -> MonitorCostState in
            let snap = c
            c = MonitorCostState()
            return snap
        }
        let writerCpuNanos = log.drainWriterCpuNanos()
        let heartbeatCpuMs = Double(cost.heartbeatCpuNanos) / 1_000_000.0
        let heartbeatMaxMs = Double(cost.heartbeatMaxCpuNanos) / 1_000_000.0
        let watchdogCpuMs = Double(cost.watchdogCpuNanos &+ writerCpuNanos) / 1_000_000.0

        let summary = ResponsivenessMinuteRecord(
            tsEpochMs: Int64(Date().timeIntervalSince1970 * 1000),
            appVersion: resolvedAppVersion,
            uptimeSecs: Self.appUptimeSeconds(nowNanos: nowNanos),
            screen: snap.screen,
            panel: snap.panel,
            openWindows: snap.openWindows,
            chatItems: snap.chatItems,
            mountedChatRows: snap.mountedChatRows,
            agents: snap.agents,
            tasks: snap.tasks,
            mainCpuMs: cpuMs,
            mainCpuPct: cpuPct,
            loadAvg1m: load.0,
            loadAvg5m: load.1,
            loadAvg15m: load.2,
            processors: ProcessInfo.processInfo.activeProcessorCount,
            freezes: minuteWindow.freezeCount,
            freezeTotalMs: minuteWindow.freezeTotalMs,
            freezeMaxMs: minuteWindow.freezeMaxMs,
            stacksCaptured: minuteWindow.stacksCaptured,
            windowSeconds: elapsedSeconds,
            monitorHeartbeatCpuMs: heartbeatCpuMs,
            monitorWatchdogCpuMs: watchdogCpuMs,
            monitorHeartbeatMaxMs: heartbeatMaxMs
        )
        log.recordMinuteSummary(summary)
        minuteWindow = MinuteWindow(startNanos: nowNanos, startCpuSeconds: currentCpu)
        stackBudget.resetMinute()
    }

    static func checkpointIntervalMs(lastFlushedMs: Double, baseIntervalMs: Double) -> Double {
        let base = max(100, baseIntervalMs)
        return lastFlushedMs >= 5000 ? base * 5 : base
    }

    static func cpuDeltaMs(start: Double?, end: Double?) -> Double? {
        guard let start, let end, end >= start else { return nil }
        return (end - start) * 1000.0
    }

    static func systemLoadAverage() -> (Double, Double, Double) {
        var load = [0.0, 0.0, 0.0]
        let count = getloadavg(&load, 3)
        return (
            count > 0 ? load[0] : -1,
            count > 1 ? load[1] : -1,
            count > 2 ? load[2] : -1
        )
    }

    static func acceptsNewRecord(
        nowNanos: UInt64,
        lastRecordNanos: UInt64,
        minRecordIntervalMs: Double
    ) -> Bool {
        guard minRecordIntervalMs > 0, lastRecordNanos != 0 else { return true }
        let elapsedMs = Double(nowNanos &- lastRecordNanos) / 1_000_000.0
        return elapsedMs >= minRecordIntervalMs
    }

    /// Pure mapping from active window + app navigation state to a specific
    /// `(screen, panel)` pair so freezes pinpoint the responsible surface
    /// rather than only the window title.
    static func resolveScreenAndPanel(
        windowID: String?,
        windowTitle: String?,
        isMainWindow: Bool,
        navigationMode: String?,
        workViewMode: String?,
        navigatorTab: String?,
        isBossPanelCollapsed: Bool,
        isCoordinatorChatMounted: Bool,
        isCoordinatorChatVisible: Bool,
        firstResponderClass: String?
    ) -> (screen: String, panel: String?) {
        if !isMainWindow {
            if let windowID, !windowID.isEmpty {
                return ("window:\(windowID)", windowID)
            }
            if let title = windowTitle, !title.isEmpty {
                return ("window:\(title)", title)
            }
            return ("no-frontmost-window", nil)
        }

        let mode = navigationMode?.lowercased() ?? "unknown"
        let screen: String
        let defaultPanel: String
        switch mode {
        case "work":
            if workViewMode?.lowercased() == "navigator" {
                let tab = navigatorTab?.lowercased() ?? "activity"
                screen = "work/navigator/\(tab)"
                defaultPanel = "navigator/\(tab)"
            } else {
                screen = "work/kanban"
                defaultPanel = "kanban"
            }
        case "agents":
            screen = "agents"
            defaultPanel = "terminals"
        case "designs", "automations", "ideas":
            screen = mode
            defaultPanel = mode
        default:
            screen = mode
            defaultPanel = mode
        }

        if let responder = firstResponderClass {
            let lower = responder.lowercased()
            if lower.contains("ghostty") || lower.contains("terminal") {
                return (screen, "terminal")
            }
            if lower.contains("coordinatorchat") {
                return (screen, "coordinator-chat")
            }
        }
        if isCoordinatorChatMounted && isCoordinatorChatVisible && !isBossPanelCollapsed && mode == "work" {
            return (screen, "\(defaultPanel)+coordinator-chat")
        }
        return (screen, defaultPanel)
    }

    @MainActor
    private func captureContext(includeCounts: Bool) -> ResponsivenessContext {
        if let provider = contextProvider {
            return provider(includeCounts)
        }
        // `NSApp` is an implicitly unwrapped optional and is `nil` in unit
        // tests or before `NSApplication.shared` exists.
        let app: NSApplication? = NSApp
        let window = app?.keyWindow
            ?? app?.mainWindow
            ?? app?.windows.first(where: { $0.isVisible })
        let title = (window?.title).flatMap { $0.isEmpty ? nil : $0 } ?? "no-frontmost-window"
        let id = window?.identifier?.rawValue
        let isMain = window?.identifier == MainWindowQuit.mainWindowIdentifier
        let firstResponder = window?.firstResponder.map { String(describing: type(of: $0)) }
        let resolved = Self.resolveScreenAndPanel(
            windowID: id,
            windowTitle: title,
            isMainWindow: isMain,
            navigationMode: nil,
            workViewMode: nil,
            navigatorTab: nil,
            isBossPanelCollapsed: true,
            isCoordinatorChatMounted: false,
            isCoordinatorChatVisible: false,
            firstResponderClass: firstResponder
        )
        let counts: ResponsivenessCounts? = includeCounts
            ? ResponsivenessCounts(
                openWindows: app?.windows.filter(\.isVisible).count ?? 0,
                chatItems: 0,
                mountedChatRows: 0,
                agents: 0,
                tasks: 0
            )
            : nil
        return ResponsivenessContext(
            appVersion: resolvedAppVersion,
            windowTitle: title,
            screen: resolved.screen,
            panel: resolved.panel,
            counts: counts
        )
    }
}
