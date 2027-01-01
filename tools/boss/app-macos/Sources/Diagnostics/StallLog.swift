import Foundation
import os

/// One recorded main-thread stall episode.
///
/// The watchdog writes an `"ongoing"` line to disk as soon as the main thread
/// crosses the threshold (so a hang that never ends still leaves a record),
/// periodically checkpoints long freezes, and writes a `"resolved"` line with
/// the true end-to-end duration when the main thread runs its next heartbeat.
/// The in-memory ring keeps one entry per episode and updates it in place.
///
/// **Capture vs durability.** Capture keeps raw `frameAddresses` so the
/// watchdog never pays for `dladdr`. The on-disk JSONL writer symbolicates on
/// the private serial writer queue only when emitting a line with
/// `emitBacktrace == true`.
struct StallRecord: Codable, Identifiable, Sendable, Equatable {
    static let recordKind = "stall"
    static let phaseOngoing = "ongoing"
    static let phaseResolved = "resolved"

    let kind: String
    let id: UUID
    /// Wall-clock time the stall was detected, ms since the Unix epoch.
    let tsEpochMs: Int64
    /// Stall duration in milliseconds (grows while ongoing; exact recovery
    /// gap once resolved).
    let durationMs: Double
    /// Heartbeat cadence the monitor was running at (ms).
    let heartbeatIntervalMs: Double
    /// Late-threshold the watchdog tripped on (ms).
    let thresholdMs: Double
    /// Frontmost window title (kept for compatibility with existing logs).
    let context: String
    /// Raw main-thread return addresses, innermost first.
    let frameAddresses: [UInt]
    /// Process-death-durable symbolicated frames, written on the JSONL
    /// writer path.
    let backtrace: [String]?
    /// `"ongoing"` while the freeze is still in progress; `"resolved"` once
    /// the main thread recovered.
    let phase: String
    /// Convenience mirror of `phase == "ongoing"`.
    let ongoing: Bool
    /// App version (`BossFullVersion` / `CFBundleShortVersionString`).
    let appVersion: String?
    /// Process uptime in seconds when detected.
    let uptimeSecs: Double?
    /// Responsible screen identifier (e.g. `"work/kanban"`,
    /// `"work/navigator/agent"`, `"agents"`, `"window:pr-diff"`).
    let screen: String?
    /// Responsible panel or surface (e.g. `"coordinator-chat"`, `"kanban"`,
    /// `"terminal"`, `"settings"`).
    let panel: String?
    /// Visible top-level window count when sampled.
    let openWindows: Int?
    /// Coordinator chat item count (important for long chat layouts).
    let chatItems: Int?
    /// Realized/mounted coordinator chat row count.
    let mountedChatRows: Int?
    /// Active agent count.
    let agents: Int?
    /// Loaded task count.
    let tasks: Int?
    /// Main-thread CPU time consumed during this freeze (ms).
    let mainCpuMs: Double?
    /// Main-thread CPU percentage during this freeze (`mainCpuMs / durationMs * 100`).
    let mainCpuPct: Double?
    /// System 1-minute load average beside the freeze (distinguishes a busy
    /// Mac from an app hang).
    let loadAvg1m: Double?
    /// Active processor count for interpreting `loadAvg1m`.
    let processors: Int?
    /// Why a stack was omitted (`"good-minute"`, `"minute-budget"`,
    /// `"hour-budget"`, `"size-limit"`). `nil` when captured or legacy.
    let stackOmittedReason: String?
    /// True when the frame walk hit `maxFrames`.
    let frameCountTruncated: Bool?

    enum CodingKeys: String, CodingKey {
        case kind
        case id
        case tsEpochMs = "ts_epoch_ms"
        case durationMs = "duration_ms"
        case heartbeatIntervalMs = "heartbeat_interval_ms"
        case thresholdMs = "threshold_ms"
        case context
        case frameAddresses = "frame_addresses"
        case backtrace
        case phase
        case ongoing
        case appVersion = "app_version"
        case uptimeSecs = "uptime_secs"
        case screen
        case panel
        case openWindows = "open_windows"
        case chatItems = "chat_items"
        case mountedChatRows = "mounted_chat_rows"
        case agents
        case tasks
        case mainCpuMs = "main_cpu_ms"
        case mainCpuPct = "main_cpu_pct"
        case loadAvg1m = "load_avg_1m"
        case processors
        case stackOmittedReason = "stack_omitted_reason"
        case frameCountTruncated = "frame_count_truncated"
    }

    init(
        id: UUID = UUID(),
        tsEpochMs: Int64,
        durationMs: Double,
        heartbeatIntervalMs: Double,
        thresholdMs: Double,
        context: String,
        frameAddresses: [UInt],
        backtrace: [String]? = nil,
        phase: String = StallRecord.phaseResolved,
        ongoing: Bool = false,
        appVersion: String? = nil,
        uptimeSecs: Double? = nil,
        screen: String? = nil,
        panel: String? = nil,
        openWindows: Int? = nil,
        chatItems: Int? = nil,
        mountedChatRows: Int? = nil,
        agents: Int? = nil,
        tasks: Int? = nil,
        mainCpuMs: Double? = nil,
        mainCpuPct: Double? = nil,
        loadAvg1m: Double? = nil,
        processors: Int? = nil,
        stackOmittedReason: String? = nil,
        frameCountTruncated: Bool? = nil
    ) {
        self.kind = Self.recordKind
        self.id = id
        self.tsEpochMs = tsEpochMs
        self.durationMs = durationMs
        self.heartbeatIntervalMs = heartbeatIntervalMs
        self.thresholdMs = thresholdMs
        self.context = context
        self.frameAddresses = frameAddresses
        self.backtrace = backtrace
        self.phase = phase
        self.ongoing = ongoing
        self.appVersion = appVersion
        self.uptimeSecs = uptimeSecs
        self.screen = screen
        self.panel = panel
        self.openWindows = openWindows
        self.chatItems = chatItems
        self.mountedChatRows = mountedChatRows
        self.agents = agents
        self.tasks = tasks
        self.mainCpuMs = mainCpuMs
        self.mainCpuPct = mainCpuPct
        self.loadAvg1m = loadAvg1m
        self.processors = processors
        self.stackOmittedReason = stackOmittedReason
        self.frameCountTruncated = frameCountTruncated
    }

    /// Best human-facing label for where the freeze occurred.
    var displayLocation: String {
        switch (screen, panel) {
        case let (s?, p?) where !s.isEmpty && !p.isEmpty && p != s:
            return "\(s) · \(p)"
        case let (s?, _) where !s.isEmpty:
            return s
        case let (_, p?) where !p.isEmpty:
            return p
        default:
            return context
        }
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        kind = try c.decodeIfPresent(String.self, forKey: .kind) ?? Self.recordKind
        id = try c.decode(UUID.self, forKey: .id)
        tsEpochMs = try c.decode(Int64.self, forKey: .tsEpochMs)
        durationMs = try c.decode(Double.self, forKey: .durationMs)
        heartbeatIntervalMs = try c.decode(Double.self, forKey: .heartbeatIntervalMs)
        thresholdMs = try c.decode(Double.self, forKey: .thresholdMs)
        context = try c.decode(String.self, forKey: .context)
        let hexes = try c.decodeIfPresent([String].self, forKey: .frameAddresses) ?? []
        frameAddresses = try hexes.map { hex in
            let trimmed = hex.hasPrefix("0x") || hex.hasPrefix("0X")
                ? String(hex.dropFirst(2))
                : hex
            guard let value = UInt(trimmed, radix: 16) else {
                throw DecodingError.dataCorruptedError(
                    forKey: .frameAddresses,
                    in: c,
                    debugDescription: "invalid frame address hex: \(hex)"
                )
            }
            return value
        }
        backtrace = try c.decodeIfPresent([String].self, forKey: .backtrace)
        let decodedOngoing = try c.decodeIfPresent(Bool.self, forKey: .ongoing)
        let decodedPhase = try c.decodeIfPresent(String.self, forKey: .phase)
        if let decodedPhase {
            phase = decodedPhase
            ongoing = decodedOngoing ?? (decodedPhase == Self.phaseOngoing)
        } else {
            ongoing = decodedOngoing ?? false
            phase = ongoing ? Self.phaseOngoing : Self.phaseResolved
        }
        appVersion = try c.decodeIfPresent(String.self, forKey: .appVersion)
        uptimeSecs = try c.decodeIfPresent(Double.self, forKey: .uptimeSecs)
        screen = try c.decodeIfPresent(String.self, forKey: .screen)
        panel = try c.decodeIfPresent(String.self, forKey: .panel)
        openWindows = try c.decodeIfPresent(Int.self, forKey: .openWindows)
        chatItems = try c.decodeIfPresent(Int.self, forKey: .chatItems)
        mountedChatRows = try c.decodeIfPresent(Int.self, forKey: .mountedChatRows)
        agents = try c.decodeIfPresent(Int.self, forKey: .agents)
        tasks = try c.decodeIfPresent(Int.self, forKey: .tasks)
        mainCpuMs = try c.decodeIfPresent(Double.self, forKey: .mainCpuMs)
        mainCpuPct = try c.decodeIfPresent(Double.self, forKey: .mainCpuPct)
        loadAvg1m = try c.decodeIfPresent(Double.self, forKey: .loadAvg1m)
        processors = try c.decodeIfPresent(Int.self, forKey: .processors)
        stackOmittedReason = try c.decodeIfPresent(String.self, forKey: .stackOmittedReason)
        frameCountTruncated = try c.decodeIfPresent(Bool.self, forKey: .frameCountTruncated)
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(kind, forKey: .kind)
        try c.encode(id, forKey: .id)
        try c.encode(tsEpochMs, forKey: .tsEpochMs)
        try c.encode(durationMs, forKey: .durationMs)
        try c.encode(heartbeatIntervalMs, forKey: .heartbeatIntervalMs)
        try c.encode(thresholdMs, forKey: .thresholdMs)
        try c.encode(context, forKey: .context)
        try c.encode(
            frameAddresses.map { "0x" + String($0, radix: 16) },
            forKey: .frameAddresses
        )
        let frames: [String]
        if let backtrace, !backtrace.isEmpty {
            frames = backtrace
        } else {
            frames = MainThreadBacktrace.symbolicatedStrings(frameAddresses)
        }
        try c.encode(frames, forKey: .backtrace)
        try c.encode(phase, forKey: .phase)
        try c.encode(ongoing, forKey: .ongoing)
        try c.encodeIfPresent(appVersion, forKey: .appVersion)
        try c.encodeIfPresent(uptimeSecs, forKey: .uptimeSecs)
        try c.encodeIfPresent(screen, forKey: .screen)
        try c.encodeIfPresent(panel, forKey: .panel)
        try c.encodeIfPresent(openWindows, forKey: .openWindows)
        try c.encodeIfPresent(chatItems, forKey: .chatItems)
        try c.encodeIfPresent(mountedChatRows, forKey: .mountedChatRows)
        try c.encodeIfPresent(agents, forKey: .agents)
        try c.encodeIfPresent(tasks, forKey: .tasks)
        try c.encodeIfPresent(mainCpuMs, forKey: .mainCpuMs)
        try c.encodeIfPresent(mainCpuPct, forKey: .mainCpuPct)
        try c.encodeIfPresent(loadAvg1m, forKey: .loadAvg1m)
        try c.encodeIfPresent(processors, forKey: .processors)
        try c.encodeIfPresent(stackOmittedReason, forKey: .stackOmittedReason)
        try c.encodeIfPresent(frameCountTruncated, forKey: .frameCountTruncated)
    }

    /// Return a copy with updated `durationMs` and optional state/telemetry.
    func updated(
        durationMs: Double,
        phase: String? = nil,
        ongoing: Bool? = nil,
        frameAddresses: [UInt]? = nil,
        backtrace: [String]? = nil,
        mainCpuMs: Double? = nil,
        mainCpuPct: Double? = nil,
        loadAvg1m: Double? = nil,
        stackOmittedReason: String? = nil,
        frameCountTruncated: Bool? = nil
    ) -> StallRecord {
        let nextOngoing = ongoing ?? self.ongoing
        let nextPhase = phase ?? (nextOngoing ? Self.phaseOngoing : Self.phaseResolved)
        let hasNewStack = (frameAddresses.map { !$0.isEmpty } ?? false)
            || (backtrace.map { !$0.isEmpty } ?? false)
        let nextStackOmittedReason: String?
        if let stackOmittedReason {
            nextStackOmittedReason = stackOmittedReason
        } else if hasNewStack {
            nextStackOmittedReason = nil
        } else {
            nextStackOmittedReason = self.stackOmittedReason
        }
        return StallRecord(
            id: id,
            tsEpochMs: tsEpochMs,
            durationMs: max(self.durationMs, durationMs),
            heartbeatIntervalMs: heartbeatIntervalMs,
            thresholdMs: thresholdMs,
            context: context,
            frameAddresses: frameAddresses ?? self.frameAddresses,
            backtrace: backtrace ?? self.backtrace,
            phase: nextPhase,
            ongoing: nextOngoing,
            appVersion: appVersion,
            uptimeSecs: uptimeSecs,
            screen: screen,
            panel: panel,
            openWindows: openWindows,
            chatItems: chatItems,
            mountedChatRows: mountedChatRows,
            agents: agents,
            tasks: tasks,
            mainCpuMs: mainCpuMs ?? self.mainCpuMs,
            mainCpuPct: mainCpuPct ?? self.mainCpuPct,
            loadAvg1m: loadAvg1m ?? self.loadAvg1m,
            processors: processors,
            stackOmittedReason: nextStackOmittedReason,
            frameCountTruncated: frameCountTruncated ?? self.frameCountTruncated
        )
    }

    /// A copy with `durationMs` replaced (never shrinks).
    func withDurationMs(_ ms: Double) -> StallRecord {
        updated(durationMs: ms)
    }

    /// A copy with backtrace stripped for compact checkpoint / resolved lines
    /// so we neither repeat nor re-symbolicate an already-written stack.
    func withoutBacktraceForCheckpoint() -> StallRecord {
        StallRecord(
            id: id,
            tsEpochMs: tsEpochMs,
            durationMs: durationMs,
            heartbeatIntervalMs: heartbeatIntervalMs,
            thresholdMs: thresholdMs,
            context: context,
            frameAddresses: [],
            backtrace: nil,
            phase: phase,
            ongoing: ongoing,
            appVersion: appVersion,
            uptimeSecs: uptimeSecs,
            screen: screen,
            panel: panel,
            openWindows: openWindows,
            chatItems: chatItems,
            mountedChatRows: mountedChatRows,
            agents: agents,
            tasks: tasks,
            mainCpuMs: mainCpuMs,
            mainCpuPct: mainCpuPct,
            loadAvg1m: loadAvg1m,
            processors: processors,
            stackOmittedReason: stackOmittedReason,
            frameCountTruncated: frameCountTruncated
        )
    }

    /// Frames for display or plain-text dump. Prefers durable symbolicated
    /// strings when present (disk reload); otherwise resolves addresses
    /// via the live `dladdr` memo.
    func symbolicatedBacktrace() -> [String] {
        if let backtrace, !backtrace.isEmpty { return backtrace }
        return MainThreadBacktrace.symbolicatedStrings(frameAddresses)
    }
}

/// One-line-per-minute responsiveness summary written alongside stall records
/// into `ui-stalls-YYYY-MM-DD.jsonl` (`"kind": "minute"`).
struct ResponsivenessMinuteRecord: Codable, Identifiable, Sendable, Equatable {
    static let recordKind = "minute"

    let kind: String
    let id: UUID
    let tsEpochMs: Int64
    let appVersion: String
    let uptimeSecs: Double
    let screen: String
    let panel: String?
    let openWindows: Int
    let chatItems: Int
    let mountedChatRows: Int
    let agents: Int
    let tasks: Int
    let mainCpuMs: Double
    let mainCpuPct: Double
    let loadAvg1m: Double
    let loadAvg5m: Double
    let loadAvg15m: Double
    let processors: Int
    let freezes: Int
    let freezeTotalMs: Double
    let freezeMaxMs: Double
    let stacksCaptured: Int
    let windowSeconds: Double
    /// Thread CPU milliseconds spent in `MainThreadStallMonitor.beat()` on the main thread.
    let monitorHeartbeatCpuMs: Double?
    /// Thread CPU milliseconds spent on the watchdog queue and `StallLog` writer queue
    /// (including stack capture and symbol lookup).
    let monitorWatchdogCpuMs: Double?
    /// Thread CPU milliseconds of the longest single heartbeat in this window.
    let monitorHeartbeatMaxMs: Double?

    enum CodingKeys: String, CodingKey {
        case kind
        case id
        case tsEpochMs = "ts_epoch_ms"
        case appVersion = "app_version"
        case uptimeSecs = "uptime_secs"
        case screen
        case panel
        case openWindows = "open_windows"
        case chatItems = "chat_items"
        case mountedChatRows = "mounted_chat_rows"
        case agents
        case tasks
        case mainCpuMs = "main_cpu_ms"
        case mainCpuPct = "main_cpu_pct"
        case loadAvg1m = "load_avg_1m"
        case loadAvg5m = "load_avg_5m"
        case loadAvg15m = "load_avg_15m"
        case processors
        case freezes
        case freezeTotalMs = "freeze_total_ms"
        case freezeMaxMs = "freeze_max_ms"
        case stacksCaptured = "stacks_captured"
        case windowSeconds = "window_seconds"
        case monitorHeartbeatCpuMs = "monitor_heartbeat_cpu_ms"
        case monitorWatchdogCpuMs = "monitor_watchdog_cpu_ms"
        case monitorHeartbeatMaxMs = "monitor_heartbeat_max_ms"
    }

    init(
        id: UUID = UUID(),
        tsEpochMs: Int64,
        appVersion: String,
        uptimeSecs: Double,
        screen: String,
        panel: String?,
        openWindows: Int,
        chatItems: Int,
        mountedChatRows: Int,
        agents: Int,
        tasks: Int,
        mainCpuMs: Double,
        mainCpuPct: Double,
        loadAvg1m: Double,
        loadAvg5m: Double,
        loadAvg15m: Double,
        processors: Int,
        freezes: Int,
        freezeTotalMs: Double,
        freezeMaxMs: Double,
        stacksCaptured: Int,
        windowSeconds: Double,
        monitorHeartbeatCpuMs: Double? = nil,
        monitorWatchdogCpuMs: Double? = nil,
        monitorHeartbeatMaxMs: Double? = nil
    ) {
        self.kind = Self.recordKind
        self.id = id
        self.tsEpochMs = tsEpochMs
        self.appVersion = appVersion
        self.uptimeSecs = uptimeSecs
        self.screen = screen
        self.panel = panel
        self.openWindows = openWindows
        self.chatItems = chatItems
        self.mountedChatRows = mountedChatRows
        self.agents = agents
        self.tasks = tasks
        self.mainCpuMs = mainCpuMs
        self.mainCpuPct = mainCpuPct
        self.loadAvg1m = loadAvg1m
        self.loadAvg5m = loadAvg5m
        self.loadAvg15m = loadAvg15m
        self.processors = processors
        self.freezes = freezes
        self.freezeTotalMs = freezeTotalMs
        self.freezeMaxMs = freezeMaxMs
        self.stacksCaptured = stacksCaptured
        self.windowSeconds = windowSeconds
        self.monitorHeartbeatCpuMs = monitorHeartbeatCpuMs
        self.monitorWatchdogCpuMs = monitorWatchdogCpuMs
        self.monitorHeartbeatMaxMs = monitorHeartbeatMaxMs
    }
}

/// Decides whether the main thread is currently stalled given the last
/// heartbeat timestamp and "now". Pure so the threshold contract is
/// unit-testable without standing up a run loop. Times are monotonic
/// nanoseconds (`DispatchTime.uptimeNanoseconds`).
enum StallDetector {
    /// Returns the elapsed time in milliseconds if `now` is more than
    /// `thresholdMs` past `lastHeartbeatNanos`; otherwise `nil`.
    static func stallDurationMs(
        lastHeartbeatNanos: UInt64,
        nowNanos: UInt64,
        thresholdMs: Double
    ) -> Double? {
        guard nowNanos > lastHeartbeatNanos else { return nil }
        let elapsedMs = Double(nowNanos - lastHeartbeatNanos) / 1_000_000.0
        return elapsedMs > thresholdMs ? elapsedMs : nil
    }
}

/// Bounded in-memory ring of recent stalls and minute summaries plus an
/// append-only JSONL mirror on disk. All file I/O runs on a private serial
/// queue so recording never blocks the watchdog; daily files rotate,
/// `retainDays` (default 30) of history is kept, and total size across all
/// `ui-stalls-*.jsonl` files is capped at `maxTotalBytes` (default 50 MB).
///
/// Files live at:
///   `~/Library/Application Support/Boss/diagnostics/ui-stalls-YYYY-MM-DD.jsonl`
final class StallLog: @unchecked Sendable {
    static let shared: StallLog = {
        let appSupport = FileManager.default
            .urls(for: .applicationSupportDirectory, in: .userDomainMask)
            .first!
        let dir = appSupport.appendingPathComponent("Boss/diagnostics", isDirectory: true)
        return StallLog(directory: dir.path)
    }()

    static let defaultRetainDays = 30
    static let defaultMaxTotalBytes: Int64 = 50 * 1024 * 1024
    static let defaultMinuteCapacity = 120

    private let ring = OSAllocatedUnfairLock(initialState: [StallRecord]())
    private let minuteRing = OSAllocatedUnfairLock(initialState: [ResponsivenessMinuteRecord]())
    /// Accumulated thread CPU nanoseconds spent on `queue` (JSON encoding,
    /// symbol lookup via `dladdr`, file rotation/pruning, and writes).
    private let writerCpuNanos = OSAllocatedUnfairLock(initialState: UInt64(0))
    private let capacity: Int
    private let minuteCapacity: Int
    private let retainDays: Int
    private let maxTotalBytes: Int64

    /// `nil` directory means in-memory only (used by tests).
    private let directory: String?
    private let queue = DispatchQueue(label: "Boss.StallLog")
    private var currentDate = ""
    private var fileHandle: FileHandle?
    private var currentFileBytes: Int64 = 0
    private var bytesWrittenSincePrune: Int64 = 0
    private var sizeLimitHit = false
    /// Throttles the write-failure warning to at most one per rotation.
    private var writeFailureWarned = false
    private let dateFormatter: DateFormatter = {
        let f = DateFormatter()
        f.dateFormat = "yyyy-MM-dd"
        f.timeZone = TimeZone(identifier: "UTC")
        return f
    }()

    private static let encoder: JSONEncoder = {
        let e = JSONEncoder()
        e.outputFormatting = [.sortedKeys]
        return e
    }()

    init(
        directory: String?,
        capacity: Int = 256,
        retainDays: Int = StallLog.defaultRetainDays,
        maxTotalBytes: Int64 = StallLog.defaultMaxTotalBytes,
        minuteCapacity: Int = StallLog.defaultMinuteCapacity
    ) {
        self.directory = directory
        self.capacity = max(1, capacity)
        self.minuteCapacity = max(1, minuteCapacity)
        self.retainDays = max(1, retainDays)
        self.maxTotalBytes = max(1, maxTotalBytes)
    }

    /// Append a stall to the ring (synchronous, lock-guarded) and queue
    /// the JSONL line for the on-disk mirror (asynchronous).
    func record(_ rec: StallRecord) {
        ring.withLock { buf in
            buf.append(rec)
            if buf.count > capacity {
                buf.removeFirst(buf.count - capacity)
            }
        }
        enqueueDiskWrite(rec, tsEpochMs: rec.tsEpochMs, isStackBearing: !rec.frameAddresses.isEmpty || !(rec.backtrace?.isEmpty ?? true))
    }

    /// Update an existing episode in the ring (never shrinking `durationMs`,
    /// preserving any captured backtrace). When `writeToDisk` is true, appends
    /// an updated JSONL line with the same `id` so the on-disk log records
    /// the true duration and resolved/ongoing status.
    func updateEpisode(
        id: UUID,
        durationMs: Double,
        phase: String? = nil,
        ongoing: Bool? = nil,
        frameAddresses: [UInt]? = nil,
        backtrace: [String]? = nil,
        mainCpuMs: Double? = nil,
        mainCpuPct: Double? = nil,
        loadAvg1m: Double? = nil,
        stackOmittedReason: String? = nil,
        frameCountTruncated: Bool? = nil,
        writeToDisk: Bool,
        emitBacktrace: Bool = false
    ) {
        let updated: StallRecord? = ring.withLock { buf in
            guard let idx = buf.lastIndex(where: { $0.id == id }) else { return nil }
            let next = buf[idx].updated(
                durationMs: durationMs,
                phase: phase,
                ongoing: ongoing,
                frameAddresses: frameAddresses,
                backtrace: backtrace,
                mainCpuMs: mainCpuMs,
                mainCpuPct: mainCpuPct,
                loadAvg1m: loadAvg1m,
                stackOmittedReason: stackOmittedReason,
                frameCountTruncated: frameCountTruncated
            )
            buf[idx] = next
            return next
        }
        guard writeToDisk, let record = updated else { return }
        let diskRec = emitBacktrace ? record : record.withoutBacktraceForCheckpoint()
        enqueueDiskWrite(
            diskRec,
            tsEpochMs: record.tsEpochMs,
            isStackBearing: emitBacktrace && (!diskRec.frameAddresses.isEmpty || !(diskRec.backtrace?.isEmpty ?? true))
        )
    }

    /// Grow the recorded duration of an ongoing stall episode (in-memory
    /// ring only). Prefer [[updateEpisode]] when checkpointing or resolving
    /// so the on-disk log reflects the true duration too.
    func growDuration(id: UUID, toAtLeast durationMs: Double) {
        updateEpisode(id: id, durationMs: durationMs, writeToDisk: false)
    }

    /// Record a once-a-minute responsiveness summary line.
    func recordMinuteSummary(_ summary: ResponsivenessMinuteRecord) {
        minuteRing.withLock { buf in
            buf.append(summary)
            if buf.count > minuteCapacity {
                buf.removeFirst(buf.count - minuteCapacity)
            }
        }
        enqueueDiskWrite(summary, tsEpochMs: summary.tsEpochMs, isStackBearing: false)
    }

    /// Newest-last snapshot of the stall ring.
    func snapshot() -> [StallRecord] {
        ring.withLock { $0 }
    }

    /// Stalls detected on or after `since`, newest last.
    func recent(since: Date) -> [StallRecord] {
        let cutoffMs = Int64(since.timeIntervalSince1970 * 1000)
        return ring.withLock { $0.filter { $0.tsEpochMs >= cutoffMs } }
    }

    /// Newest-last snapshot of minute summaries.
    func minuteSnapshot() -> [ResponsivenessMinuteRecord] {
        minuteRing.withLock { $0 }
    }

    /// Minute summaries recorded on or after `since`, newest last.
    func recentMinutes(since: Date) -> [ResponsivenessMinuteRecord] {
        let cutoffMs = Int64(since.timeIntervalSince1970 * 1000)
        return minuteRing.withLock { $0.filter { $0.tsEpochMs >= cutoffMs } }
    }

    /// Atomically return and reset accumulated writer-queue CPU nanoseconds.
    func drainWriterCpuNanos() -> UInt64 {
        writerCpuNanos.withLock { total in
            let snap = total
            total = 0
            return snap
        }
    }

    /// Block until queued file writes have drained. Test-only helper.
    func flushForTesting() {
        queue.sync {}
    }

    /// Collapse multiple JSONL lines for the same episode `id` (initial
    /// ongoing, progress checkpoints, final resolved) into one record per
    /// freeze with the longest duration, resolved status if any line resolved,
    /// and the captured backtrace if any line carried one.
    static func coalesceEpisodes(_ records: [StallRecord]) -> [StallRecord] {
        var order: [UUID] = []
        var byId: [UUID: StallRecord] = [:]
        for rec in records {
            if let existing = byId[rec.id] {
                let mergedOngoing = existing.ongoing && rec.ongoing
                let mergedAddresses = existing.frameAddresses.isEmpty ? rec.frameAddresses : existing.frameAddresses
                let mergedBacktrace: [String]?
                if let eb = existing.backtrace, !eb.isEmpty {
                    mergedBacktrace = eb
                } else if let rb = rec.backtrace, !rb.isEmpty {
                    mergedBacktrace = rb
                } else {
                    mergedBacktrace = nil
                }
                let winner = rec.durationMs >= existing.durationMs ? rec : existing
                byId[rec.id] = StallRecord(
                    id: rec.id,
                    tsEpochMs: min(existing.tsEpochMs, rec.tsEpochMs),
                    durationMs: max(existing.durationMs, rec.durationMs),
                    heartbeatIntervalMs: winner.heartbeatIntervalMs,
                    thresholdMs: winner.thresholdMs,
                    context: winner.context,
                    frameAddresses: mergedAddresses,
                    backtrace: mergedBacktrace,
                    phase: mergedOngoing ? StallRecord.phaseOngoing : StallRecord.phaseResolved,
                    ongoing: mergedOngoing,
                    appVersion: winner.appVersion ?? existing.appVersion,
                    uptimeSecs: existing.uptimeSecs ?? winner.uptimeSecs,
                    screen: winner.screen ?? existing.screen,
                    panel: winner.panel ?? existing.panel,
                    openWindows: winner.openWindows ?? existing.openWindows,
                    chatItems: winner.chatItems ?? existing.chatItems,
                    mountedChatRows: winner.mountedChatRows ?? existing.mountedChatRows,
                    agents: winner.agents ?? existing.agents,
                    tasks: winner.tasks ?? existing.tasks,
                    mainCpuMs: winner.mainCpuMs ?? existing.mainCpuMs,
                    mainCpuPct: winner.mainCpuPct ?? existing.mainCpuPct,
                    loadAvg1m: winner.loadAvg1m ?? existing.loadAvg1m,
                    processors: winner.processors ?? existing.processors,
                    stackOmittedReason: mergedBacktrace == nil ? (rec.stackOmittedReason ?? existing.stackOmittedReason) : nil,
                    frameCountTruncated: winner.frameCountTruncated ?? existing.frameCountTruncated
                )
            } else {
                order.append(rec.id)
                byId[rec.id] = rec
            }
        }
        return order.compactMap { byId[$0] }
    }

    private func enqueueDiskWrite<T: Encodable & Sendable>(
        _ rec: T,
        tsEpochMs: Int64,
        isStackBearing: Bool
    ) {
        guard directory != nil else { return }
        queue.async { [self] in
            let cpuStart = clock_gettime_nsec_np(CLOCK_THREAD_CPUTIME_ID)
            defer {
                let cpuEnd = clock_gettime_nsec_np(CLOCK_THREAD_CPUTIME_ID)
                if cpuEnd >= cpuStart {
                    writerCpuNanos.withLock { $0 &+= cpuEnd - cpuStart }
                }
            }
            let when = Date(timeIntervalSince1970: Double(tsEpochMs) / 1000.0)
            let dateStr = dateFormatter.string(from: when)
            if dateStr != currentDate || fileHandle == nil {
                if dateStr != currentDate {
                    pruneOldFiles(now: when, activeDate: dateStr)
                }
                openFile(dateStr: dateStr)
            } else if bytesWrittenSincePrune >= 256 * 1024 {
                pruneOldFiles(now: when, activeDate: dateStr)
                bytesWrittenSincePrune = 0
            }

            // If we hit the total-size cap on the current day file alone,
            // drop stack-bearing payloads and stop growing past the limit.
            if sizeLimitHit && (isStackBearing || currentFileBytes >= maxTotalBytes) {
                return
            }

            guard let json = try? Self.encoder.encode(rec) else { return }
            let lineData = json + Data([0x0A])
            let projected = currentFileBytes + Int64(lineData.count)
            if projected > maxTotalBytes {
                pruneOldFiles(now: when, activeDate: dateStr)
                if currentFileBytes + Int64(lineData.count) > maxTotalBytes {
                    sizeLimitHit = true
                    return
                }
            }
            if let handle = fileHandle {
                DiagnosticWrite.append(lineData, to: handle, site: "StallLog", warned: &writeFailureWarned)
                currentFileBytes += Int64(lineData.count)
                bytesWrittenSincePrune += Int64(lineData.count)
            }
        }
    }

    private func openFile(dateStr: String) {
        guard let directory else { return }
        DiagnosticWrite.closeQuietly(fileHandle)
        fileHandle = nil
        currentFileBytes = 0
        sizeLimitHit = false

        do {
            try FileManager.default.createDirectory(
                atPath: directory,
                withIntermediateDirectories: true
            )
        } catch {
            return
        }

        let path = (directory as NSString).appendingPathComponent("ui-stalls-\(dateStr).jsonl")
        guard let handle = DiagnosticWrite.openForAppending(atPath: path) else { return }
        fileHandle = handle
        currentDate = dateStr
        writeFailureWarned = false
        if let attrs = try? FileManager.default.attributesOfItem(atPath: path),
           let size = attrs[.size] as? NSNumber
        {
            currentFileBytes = size.int64Value
        }
        sizeLimitHit = currentFileBytes >= maxTotalBytes
    }

    /// Prune files older than `retainDays`, then evict oldest day files
    /// (never the active day file) until total bytes fit under `maxTotalBytes`.
    func pruneOldFiles(now: Date = Date(), activeDate: String? = nil) {
        guard let directory else { return }
        let cutoff = now.addingTimeInterval(-Double(retainDays) * 86_400)
        let cutoffStr = dateFormatter.string(from: cutoff)

        guard let entries = try? FileManager.default.contentsOfDirectory(atPath: directory) else {
            return
        }
        var kept: [(dateStr: String, path: String, size: Int64)] = []
        for name in entries {
            guard name.hasPrefix("ui-stalls-"), name.hasSuffix(".jsonl") else { continue }
            let dateStr = String(name.dropFirst("ui-stalls-".count).dropLast(".jsonl".count))
            let fullPath = (directory as NSString).appendingPathComponent(name)
            if dateStr < cutoffStr {
                try? FileManager.default.removeItem(atPath: fullPath)
                continue
            }
            let size = (try? FileManager.default.attributesOfItem(atPath: fullPath)[.size] as? NSNumber)?.int64Value ?? 0
            kept.append((dateStr, fullPath, size))
        }

        kept.sort { $0.dateStr < $1.dateStr }
        var total = kept.reduce(Int64(0)) { $0 + $1.size }
        for item in kept {
            guard total > maxTotalBytes else { break }
            if let activeDate, item.dateStr == activeDate { continue }
            if (try? FileManager.default.removeItem(atPath: item.path)) != nil {
                total -= item.size
            }
        }
        sizeLimitHit = total >= maxTotalBytes && kept.count <= 1
    }

    // MARK: - Plain-text dump

    /// Render `records` as a human-readable report suitable for pasting
    /// into a bug. Pure so the format is unit-testable. Records are
    /// printed newest-first.
    static func formattedDump(_ records: [StallRecord], generatedAt: Date = Date()) -> String {
        let iso = ISO8601DateFormatter()
        iso.formatOptions = [.withInternetDateTime]
        var out = "Boss UI main-thread stall report\n"
        out += "generated: \(iso.string(from: generatedAt))\n"
        out += "stalls: \(records.count)\n"
        if records.isEmpty {
            out += "\nNo stalls recorded in range. 🎉\n"
            return out
        }
        for rec in records.reversed() {
            let when = iso.string(from: Date(timeIntervalSince1970: Double(rec.tsEpochMs) / 1000.0))
            let ongoingTag = rec.ongoing ? " [ongoing]" : ""
            var meta: [String] = []
            if let version = rec.appVersion, !version.isEmpty { meta.append("v\(version)") }
            if let cpuPct = rec.mainCpuPct { meta.append(String(format: "cpu=%.0f%%", cpuPct)) }
            if let load = rec.loadAvg1m { meta.append(String(format: "load=%.2f", load)) }
            if let items = rec.chatItems, items > 0 {
                if let mounted = rec.mountedChatRows {
                    meta.append("chat=\(items)/\(mounted)")
                } else {
                    meta.append("chat=\(items)")
                }
            }
            let metaSuffix = meta.isEmpty ? "" : "  (" + meta.joined(separator: ", ") + ")"
            out += "\n"
            out += String(
                format: "── %@  ≥%.0f ms%@  [%@]%@\n",
                when, rec.durationMs, ongoingTag, rec.displayLocation, metaSuffix
            )
            let frames = rec.symbolicatedBacktrace()
            if frames.isEmpty {
                if let reason = rec.stackOmittedReason {
                    out += "   (no backtrace: \(reason))\n"
                } else {
                    out += "   (no backtrace captured)\n"
                }
            } else {
                for frame in frames {
                    out += "   \(frame)\n"
                }
            }
        }
        return out
    }
}
