import Darwin
import XCTest
@testable import Boss

/// Covers main-thread stall detection, real end-to-end duration tracking,
/// ongoing-freeze recording, minute responsiveness summaries, deep-stack
/// idle-wait classification, stack-capture budgets, 30-day/size-bounded
/// retention, and screen/panel resolution.
final class MainThreadStallDiagnosticsTests: XCTestCase {

    // MARK: - StallDetector

    func testStallDetectorReturnsNilBelowThreshold() {
        let last: UInt64 = 1_000_000_000
        let now = last + 100_000_000
        XCTAssertNil(StallDetector.stallDurationMs(
            lastHeartbeatNanos: last, nowNanos: now, thresholdMs: 250
        ))
    }

    func testStallDetectorReportsElapsedAboveThreshold() {
        let last: UInt64 = 1_000_000_000
        let now = last + 300_000_000
        let dur = StallDetector.stallDurationMs(
            lastHeartbeatNanos: last, nowNanos: now, thresholdMs: 250
        )
        XCTAssertEqual(dur ?? 0, 300, accuracy: 0.001)
    }

    func testStallDetectorBoundaryIsStrictlyGreater() {
        XCTAssertNil(StallDetector.stallDurationMs(
            lastHeartbeatNanos: 0, nowNanos: 250_000_000, thresholdMs: 250
        ))
    }

    func testStallDetectorHandlesNonMonotonicClock() {
        XCTAssertNil(StallDetector.stallDurationMs(
            lastHeartbeatNanos: 500, nowNanos: 100, thresholdMs: 250
        ))
    }

    // MARK: - StallRecord JSON contract

    func testStallRecordJSONUsesSnakeCaseKeys() throws {
        let rec = StallRecord(
            id: UUID(uuidString: "00000000-0000-0000-0000-000000000001")!,
            tsEpochMs: 1_700_000_000_000,
            durationMs: 312.5,
            heartbeatIntervalMs: 100,
            thresholdMs: 250,
            context: "Picard",
            frameAddresses: [0x10abc, 0xdead_beef_0000],
            phase: StallRecord.phaseResolved,
            ongoing: false,
            appVersion: "2.3.4",
            uptimeSecs: 42.5,
            screen: "work/kanban",
            panel: "coordinator-chat",
            openWindows: 2,
            chatItems: 500,
            mountedChatRows: 24,
            agents: 4,
            tasks: 31,
            mainCpuMs: 290,
            mainCpuPct: 92.8,
            loadAvg1m: 3.1,
            processors: 10
        )
        let data = try JSONEncoder().encode(rec)
        let json = try XCTUnwrap(String(data: data, encoding: .utf8))
        for key in [
            "\"kind\"", "\"ts_epoch_ms\"", "\"duration_ms\"",
            "\"heartbeat_interval_ms\"", "\"threshold_ms\"", "\"frame_addresses\"",
            "\"backtrace\"", "\"phase\"", "\"ongoing\"", "\"app_version\"",
            "\"uptime_secs\"", "\"screen\"", "\"panel\"", "\"open_windows\"",
            "\"chat_items\"", "\"mounted_chat_rows\"", "\"agents\"", "\"tasks\"",
            "\"main_cpu_ms\"", "\"main_cpu_pct\"", "\"load_avg_1m\"", "\"processors\"",
        ] {
            XCTAssertTrue(json.contains(key), "missing key \(key) in \(json)")
        }

        let decoded = try JSONDecoder().decode(StallRecord.self, from: data)
        XCTAssertEqual(decoded.id, rec.id)
        XCTAssertEqual(decoded.frameAddresses, [0x10abc, 0xdead_beef_0000])
        XCTAssertEqual(decoded.appVersion, "2.3.4")
        XCTAssertEqual(decoded.screen, "work/kanban")
        XCTAssertEqual(decoded.panel, "coordinator-chat")
        XCTAssertEqual(decoded.chatItems, 500)
        XCTAssertEqual(decoded.mountedChatRows, 24)
        XCTAssertEqual(decoded.ongoing, false)
        XCTAssertEqual(decoded.phase, StallRecord.phaseResolved)
        XCTAssertEqual(try XCTUnwrap(decoded.backtrace).count, 2)
    }

    func testStallRecordDecodeAcceptsAddressOnlyWithoutBacktrace() throws {
        let json = """
        {"context":"Data","duration_ms":300,"frame_addresses":["0x1","0x2"],\
        "heartbeat_interval_ms":100,"id":"00000000-0000-0000-0000-000000000002",\
        "threshold_ms":250,"ts_epoch_ms":1700000000000}
        """
        let decoded = try JSONDecoder().decode(StallRecord.self, from: Data(json.utf8))
        XCTAssertEqual(decoded.frameAddresses, [1, 2])
        XCTAssertNil(decoded.backtrace)
        XCTAssertFalse(decoded.ongoing)
        XCTAssertEqual(decoded.phase, StallRecord.phaseResolved)
        XCTAssertFalse(decoded.symbolicatedBacktrace().isEmpty)
    }

    func testStallRecordDecodeAcceptsLegacyBacktraceWithoutFrameAddresses() throws {
        let json = """
        {"backtrace":["0  Boss  0x1 foo + 0","1  Boss  0x2 bar + 4"],\
        "context":"Legacy","duration_ms":400,"heartbeat_interval_ms":100,\
        "id":"00000000-0000-0000-0000-000000000003","threshold_ms":250,\
        "ts_epoch_ms":1700000000000}
        """
        let decoded = try JSONDecoder().decode(StallRecord.self, from: Data(json.utf8))
        XCTAssertEqual(decoded.frameAddresses, [])
        XCTAssertEqual(decoded.backtrace, ["0  Boss  0x1 foo + 0", "1  Boss  0x2 bar + 4"])
        XCTAssertEqual(decoded.symbolicatedBacktrace(), ["0  Boss  0x1 foo + 0", "1  Boss  0x2 bar + 4"])
    }

    func testDurableBacktracePreferredOverLiveAddresses() {
        let rec = StallRecord(
            tsEpochMs: 1,
            durationMs: 300,
            heartbeatIntervalMs: 100,
            thresholdMs: 250,
            context: "offline",
            frameAddresses: [0xdead],
            backtrace: ["0  Boss  0x1 foo + 0"]
        )
        XCTAssertEqual(rec.symbolicatedBacktrace(), ["0  Boss  0x1 foo + 0"])
    }

    // MARK: - StallLog ring buffer, coalescing, and retention

    func testStallLogRingBufferEvictsOldest() {
        let log = StallLog(directory: nil, capacity: 3)
        for i in 0..<5 {
            log.record(makeRecord(tsEpochMs: Int64(i), context: "c\(i)"))
        }
        XCTAssertEqual(log.snapshot().map(\.context), ["c2", "c3", "c4"])
    }

    func testStallLogRecentFiltersBySince() {
        let log = StallLog(directory: nil, capacity: 10)
        let nowMs = Int64(Date().timeIntervalSince1970 * 1000)
        log.record(makeRecord(tsEpochMs: nowMs - 600_000, context: "old"))
        log.record(makeRecord(tsEpochMs: nowMs - 60_000, context: "recent"))

        let lastFiveMin = log.recent(since: Date().addingTimeInterval(-300))
        XCTAssertEqual(lastFiveMin.map(\.context), ["recent"])
    }

    func testGrowDurationRaisesOngoingStallAndNeverShrinks() {
        let log = StallLog(directory: nil, capacity: 10)
        let rec = makeRecord(tsEpochMs: 1, context: "Activity", duration: 250)
        log.record(rec)
        log.growDuration(id: rec.id, toAtLeast: 5200)
        XCTAssertEqual(log.snapshot().first?.durationMs, 5200)
        log.growDuration(id: rec.id, toAtLeast: 300)
        XCTAssertEqual(log.snapshot().first?.durationMs, 5200)
        log.growDuration(id: UUID(), toAtLeast: 9999)
        XCTAssertEqual(log.snapshot().first?.durationMs, 5200)
    }

    func testCoalesceEpisodesMergesDurationStatusAndBacktrace() {
        let id = UUID()
        let initial = StallRecord(
            id: id, tsEpochMs: 1000, durationMs: 260, heartbeatIntervalMs: 100,
            thresholdMs: 250, context: "Boss", frameAddresses: [0x1],
            backtrace: ["0  Boss  0x1 foo + 0"],
            phase: StallRecord.phaseOngoing, ongoing: true,
            appVersion: "1.0.0", screen: "work/kanban", panel: "kanban"
        )
        let resolved = StallRecord(
            id: id, tsEpochMs: 1000, durationMs: 1750, heartbeatIntervalMs: 100,
            thresholdMs: 250, context: "Boss", frameAddresses: [],
            backtrace: nil,
            phase: StallRecord.phaseResolved, ongoing: false,
            appVersion: "1.0.0", screen: "work/kanban", panel: "kanban"
        )
        let coalesced = StallLog.coalesceEpisodes([initial, resolved])
        XCTAssertEqual(coalesced.count, 1)
        XCTAssertEqual(coalesced[0].durationMs, 1750)
        XCTAssertFalse(coalesced[0].ongoing)
        XCTAssertEqual(coalesced[0].phase, StallRecord.phaseResolved)
        XCTAssertEqual(coalesced[0].backtrace, ["0  Boss  0x1 foo + 0"])
    }

    private func makeTestTempDirectory(prefix: String) throws -> URL {
        let base = URL(
            fileURLWithPath: ProcessInfo.processInfo.environment["TEST_TMPDIR"] ?? NSTemporaryDirectory(),
            isDirectory: true
        )
        let url = base.appendingPathComponent("\(prefix)-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
        return url
    }

    func testStallLogRetains30DaysAndEnforcesSizeLimit() throws {
        let tmp = try makeTestTempDirectory(prefix: "boss-stall-retention")
        defer { try? FileManager.default.removeItem(at: tmp) }

        let formatter = DateFormatter()
        formatter.dateFormat = "yyyy-MM-dd"
        formatter.timeZone = TimeZone(identifier: "UTC")
        let now = Date(timeIntervalSince1970: 1_800_000_000)

        func writeFile(daysAgo: Double, bytes: Int) throws -> URL {
            let name = "ui-stalls-\(formatter.string(from: now.addingTimeInterval(-daysAgo * 86_400))).jsonl"
            let url = tmp.appendingPathComponent(name)
            try Data(repeating: 0x61, count: bytes).write(to: url)
            return url
        }

        let tooOld = try writeFile(daysAgo: 35, bytes: 100)
        let day20 = try writeFile(daysAgo: 20, bytes: 400)
        let day10 = try writeFile(daysAgo: 10, bytes: 400)
        let today = try writeFile(daysAgo: 0, bytes: 400)

        // Default 30-day retention removes 35-day-old file; 900-byte cap
        // removes oldest remaining day (day20) while keeping day10 + today.
        let log = StallLog(directory: tmp.path, retainDays: 30, maxTotalBytes: 900)
        log.pruneOldFiles(now: now, activeDate: formatter.string(from: now))

        XCTAssertFalse(FileManager.default.fileExists(atPath: tooOld.path))
        XCTAssertFalse(FileManager.default.fileExists(atPath: day20.path))
        XCTAssertTrue(FileManager.default.fileExists(atPath: day10.path))
        XCTAssertTrue(FileManager.default.fileExists(atPath: today.path))
    }

    // MARK: - Text dump

    func testFormattedDumpEmpty() {
        let dump = StallLog.formattedDump([])
        XCTAssertTrue(dump.contains("stalls: 0"))
        XCTAssertTrue(dump.contains("No stalls recorded"))
    }

    func testFormattedDumpIncludesVersionScreenOngoingAndFrames() {
        let older = makeRecord(tsEpochMs: 1_700_000_000_000, context: "Worf", duration: 300)
        let newer = StallRecord(
            tsEpochMs: 1_700_000_005_000,
            durationMs: 1750,
            heartbeatIntervalMs: 100,
            thresholdMs: 250,
            context: "Boss",
            frameAddresses: [0x1, 0x2],
            phase: StallRecord.phaseOngoing,
            ongoing: true,
            appVersion: "2.0.0",
            screen: "work/kanban",
            panel: "coordinator-chat",
            chatItems: 800,
            mountedChatRows: 28,
            mainCpuPct: 88,
            loadAvg1m: 4.2
        )
        let dump = StallLog.formattedDump([older, newer])
        XCTAssertTrue(dump.contains("stalls: 2"))
        XCTAssertTrue(dump.contains("≥1750 ms [ongoing]"))
        XCTAssertTrue(dump.contains("work/kanban · coordinator-chat"))
        XCTAssertTrue(dump.contains("v2.0.0"))
        XCTAssertTrue(dump.contains("chat=800/28"))
        XCTAssertTrue(dump.contains("load=4.20"))
    }

    // MARK: - Backtrace wait classification (keeps deep SwiftUI stacks)

    func testIsIdleRunLoopWaitTrueOnlyForRunLoopMachPort() {
        XCTAssertTrue(MainThreadBacktrace.isIdleRunLoopWait(symbolNames: [
            "mach_msg2_trap",
            "mach_msg2_internal",
            "mach_msg_overwrite",
            "mach_msg",
            "__CFRunLoopServiceMachPort",
            "__CFRunLoopRun",
        ]))
    }

    func testIsIdleRunLoopWaitFalseForLocksSleepsIOAndSwiftUI() {
        // Deep SwiftUI layout stack with no Boss frame anywhere must NOT be discarded.
        let deepSwiftUI = (0..<100).map { "AG::Graph::UpdateStack::frame_\($0)" }
        XCTAssertFalse(MainThreadBacktrace.isIdleRunLoopWait(symbolNames: deepSwiftUI))

        // Locks / semaphores / sleeps / IO even if CFRunLoopServiceMachPort is further down.
        XCTAssertFalse(MainThreadBacktrace.isIdleRunLoopWait(symbolNames: [
            "__psynch_mutexwait", "_pthread_mutex_firstfit_lock_wait", "__CFRunLoopServiceMachPort",
        ]))
        XCTAssertFalse(MainThreadBacktrace.isIdleRunLoopWait(symbolNames: [
            "semaphore_wait_trap", "_dispatch_sema4_wait", "__CFRunLoopServiceMachPort",
        ]))
        XCTAssertFalse(MainThreadBacktrace.isIdleRunLoopWait(symbolNames: [
            "__semwait_signal", "nanosleep", "usleep",
        ]))
        XCTAssertFalse(MainThreadBacktrace.isIdleRunLoopWait(symbolNames: [
            "__read", "NSData",
        ]))
        XCTAssertFalse(MainThreadBacktrace.isIdleRunLoopWait(symbolNames: []))
    }

    func testIsWaitingInIdleRunLoopSkipsRunningAndHighCPU() {
        XCTAssertFalse(MainThreadBacktrace.isWaitingInIdleRunLoop(
            runState: TH_STATE_RUNNING,
            cpuDeltaMs: 0,
            addresses: [0x1]
        ))
        XCTAssertFalse(MainThreadBacktrace.isWaitingInIdleRunLoop(
            runState: TH_STATE_WAITING,
            cpuDeltaMs: 25,
            addresses: [0x1]
        ))
        XCTAssertFalse(MainThreadBacktrace.isWaitingInIdleRunLoop(
            runState: TH_STATE_WAITING,
            cpuDeltaMs: 0,
            addresses: []
        ))
    }

    // MARK: - Stack capture budget

    func testStackBudgetCapturesOnlyInBadMinutesAndCapsCounts() {
        var budget = StallStackBudget(
            severeStallMs: 1000,
            badMinuteStallThreshold: 3,
            badMinuteTotalStallMs: 1000,
            maxStacksPerMinute: 2,
            maxStacksPerHour: 3
        )
        let t0: UInt64 = 1_000_000_000

        // Single brief stall in a good minute -> no stack.
        let r1 = budget.tryConsume(nowNanos: t0, durationMs: 300, minuteStallCount: 1, minuteTotalStallMs: 300)
        XCTAssertFalse(r1.allowed)
        XCTAssertEqual(r1.omittedReason, "good-minute")

        // Severe freeze -> captures (1/2 min, 1/3 hr).
        let r2 = budget.tryConsume(nowNanos: t0 + 1, durationMs: 1200, minuteStallCount: 2, minuteTotalStallMs: 1500)
        XCTAssertTrue(r2.allowed)
        XCTAssertNil(r2.omittedReason)

        // 3rd stall in same bad minute -> captures (2/2 min, 2/3 hr).
        let r3 = budget.tryConsume(nowNanos: t0 + 2, durationMs: 400, minuteStallCount: 3, minuteTotalStallMs: 1900)
        XCTAssertTrue(r3.allowed)

        // 4th stall in same minute -> minute-budget cap.
        let r4 = budget.tryConsume(nowNanos: t0 + 3, durationMs: 1500, minuteStallCount: 4, minuteTotalStallMs: 3400)
        XCTAssertFalse(r4.allowed)
        XCTAssertEqual(r4.omittedReason, "minute-budget")

        // Next minute: 1 allowed (3/3 hr), then hour-budget cap.
        budget.resetMinute()
        let r5 = budget.tryConsume(nowNanos: t0 + 60_000_000_000, durationMs: 1500, minuteStallCount: 1, minuteTotalStallMs: 1500)
        XCTAssertTrue(r5.allowed)
        let r6 = budget.tryConsume(nowNanos: t0 + 61_000_000_000, durationMs: 1500, minuteStallCount: 2, minuteTotalStallMs: 3000)
        XCTAssertFalse(r6.allowed)
        XCTAssertEqual(r6.omittedReason, "hour-budget")
    }

    // MARK: - Screen & panel resolution

    func testResolveScreenAndPanel() {
        let kanbanChat = MainThreadStallMonitor.resolveScreenAndPanel(
            windowID: "boss.main-window",
            windowTitle: "Boss",
            isMainWindow: true,
            navigationMode: "Work",
            workViewMode: "kanban",
            navigatorTab: "activity",
            isBossPanelCollapsed: false,
            isCoordinatorChatMounted: true,
            isCoordinatorChatVisible: true,
            firstResponderClass: nil
        )
        XCTAssertEqual(kanbanChat.screen, "work/kanban")
        XCTAssertEqual(kanbanChat.panel, "kanban+coordinator-chat")

        let navTerminal = MainThreadStallMonitor.resolveScreenAndPanel(
            windowID: "boss.main-window",
            windowTitle: "Boss",
            isMainWindow: true,
            navigationMode: "Work",
            workViewMode: "navigator",
            navigatorTab: "agent",
            isBossPanelCollapsed: true,
            isCoordinatorChatMounted: false,
            isCoordinatorChatVisible: false,
            firstResponderClass: "GhosttyTerminalView"
        )
        XCTAssertEqual(navTerminal.screen, "work/navigator/agent")
        XCTAssertEqual(navTerminal.panel, "terminal")

        let secondary = MainThreadStallMonitor.resolveScreenAndPanel(
            windowID: "pr-diff",
            windowTitle: "PR Diff",
            isMainWindow: false,
            navigationMode: "Work",
            workViewMode: "kanban",
            navigatorTab: nil,
            isBossPanelCollapsed: true,
            isCoordinatorChatMounted: false,
            isCoordinatorChatVisible: false,
            firstResponderClass: nil
        )
        XCTAssertEqual(secondary.screen, "window:pr-diff")
        XCTAssertEqual(secondary.panel, "pr-diff")
    }

    // MARK: - Live blocked main thread & ongoing freeze tests

    func testDeliberatelyBlockedMainThreadRecordsRealDurationVersionAndScreen() throws {
        let tmp = try makeTestTempDirectory(prefix: "boss-stall-block")
        defer { try? FileManager.default.removeItem(at: tmp) }

        let log = StallLog(directory: tmp.path, capacity: 16)
        let mon = MainThreadStallMonitor(
            config: MainThreadStallMonitor.Config(
                heartbeatIntervalMs: 30,
                thresholdMs: 80,
                pollIntervalMs: 20,
                maxFrames: 64,
                minRecordIntervalMs: 0,
                minuteIntervalSeconds: 0.8,
                ongoingCheckpointMs: 100,
                severeStallMs: 100,
                appVersionOverride: "9.8.7-test"
            ),
            log: log
        )
        mon.contextProvider = { includeCounts in
            ResponsivenessContext(
                appVersion: "9.8.7-test",
                windowTitle: "Boss",
                screen: "work/kanban",
                panel: "coordinator-chat",
                counts: includeCounts
                    ? ResponsivenessCounts(openWindows: 2, chatItems: 1200, mountedChatRows: 32, agents: 3, tasks: 18)
                    : nil
            )
        }

        mon.start()
        defer { mon.stop() }

        // Block the main thread synchronously for 400 ms so heartbeats cannot fire.
        // RunLoop stays inside this block (usleep -> __semwait_signal), never idle.
        usleep(400_000)

        // Spin the main run loop so the recovery heartbeat and minute summary run.
        let deadline = Date().addingTimeInterval(2.0)
        while Date() < deadline {
            RunLoop.current.run(mode: .default, before: Date().addingTimeInterval(0.02))
            if let rec = log.snapshot().first, !rec.ongoing, !log.minuteSnapshot().isEmpty {
                break
            }
        }
        mon.stop()
        log.flushForTesting()

        let records = log.snapshot()
        XCTAssertEqual(records.count, 1, "expected exactly 1 stall episode, got \(records.count)")
        let rec = try XCTUnwrap(records.first)
        XCTAssertFalse(rec.ongoing, "recovered freeze must be marked resolved")
        XCTAssertEqual(rec.phase, StallRecord.phaseResolved)
        XCTAssertGreaterThanOrEqual(rec.durationMs, 350, "must record real ~400ms duration, got \(rec.durationMs)")
        XCTAssertLessThan(rec.durationMs, 2000)
        XCTAssertEqual(rec.appVersion, "9.8.7-test")
        XCTAssertEqual(rec.screen, "work/kanban")
        XCTAssertEqual(rec.panel, "coordinator-chat")
        XCTAssertEqual(rec.chatItems, 1200)
        XCTAssertEqual(rec.mountedChatRows, 32)
        XCTAssertEqual(rec.agents, 3)
        XCTAssertEqual(rec.tasks, 18)
        XCTAssertNotNil(rec.loadAvg1m)

        // Disk JSONL must carry the final resolved duration and a minute summary.
        let files = try FileManager.default.contentsOfDirectory(at: tmp, includingPropertiesForKeys: nil)
        let lines = try files.flatMap { url in
            try String(contentsOf: url, encoding: .utf8).split(separator: "\n").map(String.init)
        }
        let decodedStalls = lines.compactMap { line -> StallRecord? in
            guard line.contains("\"kind\":\"stall\"") else { return nil }
            return try? JSONDecoder().decode(StallRecord.self, from: Data(line.utf8))
        }
        let coalesced = StallLog.coalesceEpisodes(decodedStalls)
        XCTAssertEqual(coalesced.count, 1)
        XCTAssertFalse(coalesced[0].ongoing)
        XCTAssertGreaterThanOrEqual(coalesced[0].durationMs, 350)

        let minutes = log.minuteSnapshot()
        XCTAssertFalse(minutes.isEmpty, "expected at least one minute summary")
        let minute = try XCTUnwrap(minutes.first)
        XCTAssertEqual(minute.appVersion, "9.8.7-test")
        XCTAssertEqual(minute.screen, "work/kanban")
        XCTAssertEqual(minute.openWindows, 2)
        XCTAssertEqual(minute.chatItems, 1200)
        XCTAssertEqual(minute.mountedChatRows, 32)
        XCTAssertEqual(minute.agents, 3)
        XCTAssertEqual(minute.tasks, 18)
        XCTAssertGreaterThanOrEqual(minute.freezes, 1)
        XCTAssertGreaterThanOrEqual(minute.freezeMaxMs, 350)
    }

    func testFreezeStillInProgressLeavesOngoingRecordOnDisk() throws {
        let tmp = try makeTestTempDirectory(prefix: "boss-stall-ongoing")
        defer { try? FileManager.default.removeItem(at: tmp) }

        let log = StallLog(directory: tmp.path, capacity: 16)
        let mon = MainThreadStallMonitor(
            config: MainThreadStallMonitor.Config(
                heartbeatIntervalMs: 30,
                thresholdMs: 80,
                pollIntervalMs: 20,
                minRecordIntervalMs: 0,
                minuteIntervalSeconds: 0,
                ongoingCheckpointMs: 100,
                severeStallMs: 1000,
                appVersionOverride: "9.8.7-ongoing"
            ),
            log: log
        )
        mon.contextProvider = { _ in
            ResponsivenessContext(
                appVersion: "9.8.7-ongoing",
                windowTitle: "Boss",
                screen: "agents",
                panel: "terminals",
                counts: ResponsivenessCounts(openWindows: 1, chatItems: 0, mountedChatRows: 0, agents: 2, tasks: 5)
            )
        }

        mon.start()
        defer { mon.stop() }

        // Block the main thread until a background thread confirms the ongoing
        // freeze has ALREADY been written to disk while still frozen.
        let unblock = DispatchSemaphore(value: 0)
        var sawOngoingInMemory = false
        var sawOngoingOnDisk = false
        var observedDurationMs: Double = 0
        var observedVersion: String?
        var observedScreen: String?

        DispatchQueue.global(qos: .userInitiated).async {
            let deadline = Date().addingTimeInterval(2.0)
            while Date() < deadline {
                if let rec = log.snapshot().first, rec.ongoing, rec.durationMs >= 200 {
                    sawOngoingInMemory = true
                    observedDurationMs = rec.durationMs
                    observedVersion = rec.appVersion
                    observedScreen = rec.screen
                    log.flushForTesting()
                    if let files = try? FileManager.default.contentsOfDirectory(at: tmp, includingPropertiesForKeys: nil) {
                        for url in files {
                            if let content = try? String(contentsOf: url, encoding: .utf8),
                               content.contains("\"ongoing\":true"),
                               content.contains("\"9.8.7-ongoing\"")
                            {
                                sawOngoingOnDisk = true
                                break
                            }
                        }
                    }
                    if sawOngoingOnDisk { break }
                }
                usleep(20_000)
            }
            unblock.signal()
        }

        unblock.wait()
        XCTAssertTrue(sawOngoingInMemory, "ongoing freeze must appear in memory while main thread is still blocked")
        XCTAssertTrue(sawOngoingOnDisk, "ongoing freeze must be written to disk while main thread is still blocked")
        XCTAssertGreaterThanOrEqual(observedDurationMs, 200)
        XCTAssertEqual(observedVersion, "9.8.7-ongoing")
        XCTAssertEqual(observedScreen, "agents")
    }

    // MARK: - CPU attribution, stack budget gating, uptime, race & C7 fixes

    func testBusySpinRecordsHighMainCpuPctAndSleepRecordsLow() throws {
        // 1. Busy-spinning main thread should record a high CPU percentage.
        let busyLog = StallLog(directory: nil, capacity: 8)
        let busyMon = MainThreadStallMonitor(
            config: MainThreadStallMonitor.Config(
                heartbeatIntervalMs: 25,
                thresholdMs: 80,
                pollIntervalMs: 20,
                maxFrames: 16,
                minRecordIntervalMs: 0,
                minuteIntervalSeconds: 0,
                ongoingCheckpointMs: 100,
                severeStallMs: 1000,
                appVersionOverride: "1.0.0-busy"
            ),
            log: busyLog
        )
        busyMon.start()
        let spinEnd = DispatchTime.now().uptimeNanoseconds + 260_000_000
        var sink: UInt64 = 0
        while DispatchTime.now().uptimeNanoseconds < spinEnd {
            sink &+= 1
        }
        withExtendedLifetime(sink) {}
        let busyDeadline = Date().addingTimeInterval(2.0)
        while Date() < busyDeadline {
            RunLoop.current.run(mode: .default, before: Date().addingTimeInterval(0.02))
            if let rec = busyLog.snapshot().first, !rec.ongoing { break }
        }
        busyMon.stop()
        let busyRec = try XCTUnwrap(busyLog.snapshot().first)
        XCTAssertGreaterThanOrEqual(
            busyRec.mainCpuPct ?? 0, 50.0,
            "busy spin should attribute high main-thread CPU%, got \(String(describing: busyRec.mainCpuPct))"
        )

        // 2. Sleeping main thread should record a low CPU percentage.
        let sleepLog = StallLog(directory: nil, capacity: 8)
        let sleepMon = MainThreadStallMonitor(
            config: MainThreadStallMonitor.Config(
                heartbeatIntervalMs: 25,
                thresholdMs: 80,
                pollIntervalMs: 20,
                maxFrames: 16,
                minRecordIntervalMs: 0,
                minuteIntervalSeconds: 0,
                ongoingCheckpointMs: 100,
                severeStallMs: 1000,
                appVersionOverride: "1.0.0-sleep"
            ),
            log: sleepLog
        )
        sleepMon.start()
        usleep(260_000)
        let sleepDeadline = Date().addingTimeInterval(2.0)
        while Date() < sleepDeadline {
            RunLoop.current.run(mode: .default, before: Date().addingTimeInterval(0.02))
            if let rec = sleepLog.snapshot().first, !rec.ongoing { break }
        }
        sleepMon.stop()
        let sleepRec = try XCTUnwrap(sleepLog.snapshot().first)
        XCTAssertLessThan(
            sleepRec.mainCpuPct ?? 100, 20.0,
            "sleeping main thread should attribute low main-thread CPU%, got \(String(describing: sleepRec.mainCpuPct))"
        )
    }

    func testGoodMinuteAndExhaustedBudgetSkipFullDepthStackCapture() throws {
        let log = StallLog(directory: nil, capacity: 16)
        let mon = MainThreadStallMonitor(
            config: MainThreadStallMonitor.Config(
                heartbeatIntervalMs: 10_000,
                thresholdMs: 40,
                pollIntervalMs: 10_000,
                maxFrames: 256,
                minRecordIntervalMs: 0,
                minuteIntervalSeconds: 0,
                severeStallMs: 10_000,
                badMinuteStallThreshold: 2,
                badMinuteTotalStallMs: 10_000,
                maxStacksPerMinute: 1,
                maxStacksPerHour: 1
            ),
            log: log
        )
        final class DepthRecorder: @unchecked Sendable {
            private let lock = NSLock()
            private var values: [Int] = []
            func record(_ depth: Int) {
                lock.lock()
                values.append(depth)
                lock.unlock()
            }
            var depths: [Int] {
                lock.lock()
                defer { lock.unlock() }
                return values
            }
        }
        let recorder = DepthRecorder()
        mon.backtraceCapture = { _, maxFrames in
            recorder.record(maxFrames)
            return [0xdead_beef]
        }
        mon.start()
        defer { mon.stop() }

        // First freeze: good minute -> no full-depth capture allowed.
        usleep(60_000)
        mon.tick()
        XCTAssertEqual(log.snapshot().count, 1)
        XCTAssertEqual(log.snapshot().first?.stackOmittedReason, "good-minute")
        XCTAssertFalse(
            recorder.depths.contains(256),
            "good minute must not trigger a full-depth walk, got depths \(recorder.depths)"
        )

        // Second freeze: crosses badMinuteStallThreshold (2) -> 1 full-depth capture allowed.
        mon.beat()
        usleep(60_000)
        mon.tick()
        XCTAssertEqual(log.snapshot().count, 2)
        XCTAssertEqual(recorder.depths.filter { $0 == 256 }.count, 1)

        // Third freeze: minute/hour cap exhausted -> no additional full-depth capture.
        mon.beat()
        usleep(60_000)
        mon.tick()
        XCTAssertEqual(log.snapshot().count, 3)
        XCTAssertEqual(log.snapshot().last?.stackOmittedReason, "minute-budget")
        XCTAssertEqual(
            recorder.depths.filter { $0 == 256 }.count, 1,
            "exhausted budget must not trigger another full-depth walk, got depths \(recorder.depths)"
        )
    }

    func testHeartbeatAdvancingBetweenSnapshotAndClaimLeavesNoOngoingEpisode() {
        let log = StallLog(directory: nil, capacity: 8)
        let mon = MainThreadStallMonitor(
            config: MainThreadStallMonitor.Config(
                heartbeatIntervalMs: 10_000,
                thresholdMs: 40,
                pollIntervalMs: 10_000,
                maxFrames: 64,
                minRecordIntervalMs: 0,
                minuteIntervalSeconds: 0
            ),
            log: log
        )
        mon.backtraceCapture = { _, _ in [0xdead_beef] }
        mon.beforeClaimBeatHookForTesting = { [weak mon] in
            mon?.beat()
        }
        mon.start()
        defer { mon.stop() }

        usleep(60_000)
        mon.tick()

        XCTAssertTrue(
            log.snapshot().isEmpty,
            "beat advancing between snapshot and claim must not leave an ongoing episode"
        )
    }

    func testAppUptimeSecondsUsesStartBaseline() {
        let start: UInt64 = 1_000_000_000_000
        let now: UInt64 = start + 12_500_000_000
        XCTAssertEqual(MainThreadStallMonitor.appUptimeSeconds(nowNanos: now, startNanos: start), 12.5, accuracy: 0.0001)
        XCTAssertEqual(MainThreadStallMonitor.appUptimeSeconds(nowNanos: start - 10, startNanos: start), 0)
    }

    func testUpdatedClearsStackOmittedReasonWhenStackSupplied() {
        let base = StallRecord(
            tsEpochMs: 1000,
            durationMs: 300,
            heartbeatIntervalMs: 100,
            thresholdMs: 250,
            context: "Boss",
            frameAddresses: [],
            phase: StallRecord.phaseOngoing,
            ongoing: true,
            stackOmittedReason: "good-minute"
        )
        let unchanged = base.updated(durationMs: 500)
        XCTAssertEqual(unchanged.stackOmittedReason, "good-minute")

        let withAddrs = base.updated(durationMs: 1200, frameAddresses: [0x1, 0x2])
        XCTAssertNil(withAddrs.stackOmittedReason)
        XCTAssertEqual(withAddrs.frameAddresses, [0x1, 0x2])

        let withBacktrace = base.updated(durationMs: 1200, backtrace: ["0  Boss  0x1 foo + 0"])
        XCTAssertNil(withBacktrace.stackOmittedReason)
        XCTAssertEqual(withBacktrace.backtrace, ["0  Boss  0x1 foo + 0"])
    }

    // MARK: - Backtrace frame formatting

    func testFormatFramePadsColumns() {
        let frame = MainThreadBacktrace.formatFrame(
            index: 7, image: "Boss", address: 0x10abc, symbol: "$s4Boss3fooyyF", offset: 24
        )
        XCTAssertTrue(frame.hasPrefix("7  "))
        XCTAssertTrue(frame.contains("0x0000000000010abc"))
        XCTAssertTrue(frame.hasSuffix("$s4Boss3fooyyF + 24"))
    }

    func testFormatFrameTruncatesLongImageName() {
        let longName = String(repeating: "X", count: 50)
        let frame = MainThreadBacktrace.formatFrame(
            index: 0, image: longName, address: 0, symbol: "s", offset: 0
        )
        XCTAssertTrue(frame.contains(String(repeating: "X", count: 30)))
        XCTAssertFalse(frame.contains(String(repeating: "X", count: 31)))
    }

    func testAcceptsNewRecordFloor() {
        XCTAssertTrue(MainThreadStallMonitor.acceptsNewRecord(nowNanos: 1_000_000, lastRecordNanos: 999_000, minRecordIntervalMs: 0))
        XCTAssertTrue(MainThreadStallMonitor.acceptsNewRecord(nowNanos: 50_000_000, lastRecordNanos: 0, minRecordIntervalMs: 100))
        let last: UInt64 = 1_000_000_000
        XCTAssertFalse(MainThreadStallMonitor.acceptsNewRecord(nowNanos: last + 50_000_000, lastRecordNanos: last, minRecordIntervalMs: 100))
        XCTAssertTrue(MainThreadStallMonitor.acceptsNewRecord(nowNanos: last + 100_000_000, lastRecordNanos: last, minRecordIntervalMs: 100))
    }

    func testFormatMapsSymbolicatedFramesToRenderedStrings() {
        let frames = [
            MainThreadBacktrace.SymbolicatedFrame(
                index: 0, image: "Boss", address: 0x10, symbol: "foo", offset: 4
            ),
        ]
        XCTAssertEqual(MainThreadBacktrace.format(frames), [
            MainThreadBacktrace.formatFrame(index: 0, image: "Boss", address: 0x10, symbol: "foo", offset: 4),
        ])
    }

    // MARK: - Frame-drop tally

    func testFrameTallyComputesDrops() {
        let result = InteractionFrameCounter.tally(elapsed: 1.0, frameInterval: 1.0 / 60.0, actualFrames: 30)
        XCTAssertEqual(result?.expected, 61)
        XCTAssertEqual(result?.actual, 30)
        XCTAssertEqual(result?.dropped, 31)
    }

    func testFrameTallyClampsNegativeDrops() {
        let result = InteractionFrameCounter.tally(elapsed: 0.5, frameInterval: 1.0 / 60.0, actualFrames: 100)
        XCTAssertEqual(result?.dropped, 0)
    }

    func testFrameTallyRejectsDegenerateInput() {
        XCTAssertNil(InteractionFrameCounter.tally(elapsed: 0, frameInterval: 1.0 / 60.0, actualFrames: 0))
        XCTAssertNil(InteractionFrameCounter.tally(elapsed: 1.0, frameInterval: 0, actualFrames: 0))
    }

    // MARK: - Off switch & monitor cost

    func testDefaultEnabledWithNoSavedValue() {
        let suiteName = "boss-stall-default-\(UUID().uuidString)"
        let defaults = UserDefaults(suiteName: suiteName)!
        defer { defaults.removePersistentDomain(forName: suiteName) }

        XCTAssertNil(defaults.object(forKey: MainThreadStallMonitor.enabledKey))
        XCTAssertTrue(MainThreadStallMonitor.isEnabled(in: defaults))
        // Reading must never write or overwrite the absent preference.
        XCTAssertNil(defaults.object(forKey: MainThreadStallMonitor.enabledKey))
    }

    func testSavedOffKeepsTimersAndQueueFromStarting() {
        let suiteName = "boss-stall-off-\(UUID().uuidString)"
        let defaults = UserDefaults(suiteName: suiteName)!
        defer { defaults.removePersistentDomain(forName: suiteName) }

        defaults.set(false, forKey: MainThreadStallMonitor.enabledKey)
        let log = StallLog(directory: nil)
        let monitor = MainThreadStallMonitor(config: .init(minuteIntervalSeconds: 0.05), log: log)
        monitor.applyEnabledFromDefaults(defaults)

        XCTAssertFalse(MainThreadStallMonitor.isEnabled(in: defaults))
        XCTAssertEqual(defaults.object(forKey: MainThreadStallMonitor.enabledKey) as? Bool, false)
        XCTAssertFalse(monitor.isRunning)
        XCTAssertFalse(monitor.hasHeartbeatTimer)
        XCTAssertFalse(monitor.hasWatchdogTimer)
        XCTAssertFalse(monitor.hasWatchdogQueue)
        XCTAssertTrue(log.minuteSnapshot().isEmpty)
    }

    func testToggleOffAndOnLiveAndClosesFreezeInProgress() throws {
        let suiteName = "boss-stall-live-\(UUID().uuidString)"
        let defaults = UserDefaults(suiteName: suiteName)!
        defer { defaults.removePersistentDomain(forName: suiteName) }

        let dir = try makeTestTempDirectory(prefix: "boss-stall-close")
        defer { try? FileManager.default.removeItem(at: dir) }

        let log = StallLog(directory: dir.path)
        let monitor = MainThreadStallMonitor(
            config: .init(
                heartbeatIntervalMs: 1000,
                thresholdMs: 50,
                pollIntervalMs: 1000,
                minRecordIntervalMs: 0,
                minuteIntervalSeconds: 0
            ),
            log: log
        )
        monitor.backtraceCapture = { _, _ in [0x1000, 0x2000] }

        // Default ON starts timers and queue.
        monitor.applyEnabledFromDefaults(defaults)
        XCTAssertTrue(monitor.isRunning)
        XCTAssertTrue(monitor.hasHeartbeatTimer)
        XCTAssertTrue(monitor.hasWatchdogTimer)
        XCTAssertTrue(monitor.hasWatchdogQueue)

        // Create an ongoing freeze episode.
        Thread.sleep(forTimeInterval: 0.08)
        monitor.tick()
        log.flushForTesting()
        let beforeStop = log.snapshot()
        XCTAssertEqual(beforeStop.count, 1)
        XCTAssertTrue(beforeStop[0].ongoing)
        XCTAssertEqual(beforeStop[0].phase, StallRecord.phaseOngoing)

        // Toggle OFF live: stops timers/queue and closes the freeze in the file.
        defaults.set(false, forKey: MainThreadStallMonitor.enabledKey)
        monitor.applyEnabledFromDefaults(defaults)
        log.flushForTesting()

        XCTAssertFalse(monitor.isRunning)
        XCTAssertFalse(monitor.hasHeartbeatTimer)
        XCTAssertFalse(monitor.hasWatchdogTimer)
        XCTAssertFalse(monitor.hasWatchdogQueue)

        let afterStop = log.snapshot()
        XCTAssertEqual(afterStop.count, 1)
        XCTAssertFalse(afterStop[0].ongoing)
        XCTAssertEqual(afterStop[0].phase, StallRecord.phaseResolved)

        // Verify the JSONL file on disk actually received the resolved closing line.
        let files = try FileManager.default.contentsOfDirectory(atPath: dir.path)
        let jsonl = try XCTUnwrap(files.first(where: { $0.hasSuffix(".jsonl") }))
        let text = try String(contentsOf: dir.appendingPathComponent(jsonl), encoding: .utf8)
        let decoder = JSONDecoder()
        let diskRecords = try text
            .split(separator: "\n")
            .map { try decoder.decode(StallRecord.self, from: Data($0.utf8)) }
        XCTAssertGreaterThanOrEqual(diskRecords.count, 2)
        XCTAssertTrue(diskRecords.contains(where: { $0.id == beforeStop[0].id && $0.ongoing }))
        XCTAssertTrue(diskRecords.contains(where: {
            $0.id == beforeStop[0].id && !$0.ongoing && $0.phase == StallRecord.phaseResolved
        }))

        // Toggle ON live again: restarts cleanly.
        defaults.set(true, forKey: MainThreadStallMonitor.enabledKey)
        monitor.applyEnabledFromDefaults(defaults)
        XCTAssertTrue(monitor.isRunning)
        XCTAssertTrue(monitor.hasHeartbeatTimer)
        XCTAssertTrue(monitor.hasWatchdogTimer)
        XCTAssertTrue(monitor.hasWatchdogQueue)
        monitor.stop()
    }

    func testMinuteRecordIncludesMonitorCostAndRisesWithExpensiveWork() throws {
        let dir = try makeTestTempDirectory(prefix: "boss-stall-cost")
        defer { try? FileManager.default.removeItem(at: dir) }

        let log = StallLog(directory: dir.path)
        let monitor = MainThreadStallMonitor(
            config: .init(
                heartbeatIntervalMs: 10_000,
                thresholdMs: 50,
                pollIntervalMs: 10_000,
                minRecordIntervalMs: 0,
                minuteIntervalSeconds: 0.01,
                severeStallMs: 50,
                cpuBusyThresholdMs: 0
            ),
            log: log
        )
        let spinWork = { (ms: Double) in
            let start = MainThreadStallMonitor.currentThreadCpuNanos()
            let target = UInt64(ms * 1_000_000.0)
            var acc: UInt64 = 1
            while MainThreadStallMonitor.currentThreadCpuNanos() &- start < target {
                acc = acc &* 6364136223846793005 &+ 1
            }
            _ = acc
        }

        // First minute: cheap baseline.
        monitor.contextProvider = { _ in
            ResponsivenessContext(
                appVersion: "test", windowTitle: "Boss", screen: "work/kanban", panel: nil, counts: nil
            )
        }
        monitor.backtraceCapture = { _, _ in [0x1111, 0x2222] }
        monitor.start()
        monitor.beat()
        Thread.sleep(forTimeInterval: 0.02)
        monitor.tick()
        log.flushForTesting()

        let baseline = try XCTUnwrap(log.minuteSnapshot().last)
        let baseHb = try XCTUnwrap(baseline.monitorHeartbeatCpuMs)
        let baseWd = try XCTUnwrap(baseline.monitorWatchdogCpuMs)
        let baseMax = try XCTUnwrap(baseline.monitorHeartbeatMaxMs)
        XCTAssertGreaterThanOrEqual(baseHb, 0)
        XCTAssertGreaterThanOrEqual(baseWd, 0)
        XCTAssertGreaterThanOrEqual(baseMax, 0)

        // Second minute: deliberately expensive heartbeat + watchdog work.
        monitor.contextProvider = { _ in
            spinWork(25)
            return ResponsivenessContext(
                appVersion: "test", windowTitle: "Boss", screen: "work/kanban", panel: nil, counts: nil
            )
        }
        monitor.backtraceCapture = { _, _ in
            spinWork(25)
            return [0x3333, 0x4444]
        }
        monitor.beat()
        // Wait past threshold so watchdog invokes the expensive capture hook.
        Thread.sleep(forTimeInterval: 0.07)
        // First tick records the expensive capture AND emits a minute summary.
        // Wait briefly and call tick() again so the watchdog CPU from the
        // capture tick is flushed into the following minute summary.
        monitor.tick()
        log.flushForTesting()
        Thread.sleep(forTimeInterval: 0.02)
        monitor.tick()
        monitor.stop()

        let minutes = log.minuteSnapshot()
        XCTAssertGreaterThanOrEqual(minutes.count, 3)
        let expensiveHb = minutes.compactMap(\.monitorHeartbeatCpuMs).max() ?? 0
        let expensiveHbMax = minutes.compactMap(\.monitorHeartbeatMaxMs).max() ?? 0
        let expensiveWd = minutes.compactMap(\.monitorWatchdogCpuMs).max() ?? 0

        XCTAssertGreaterThan(expensiveHb, baseHb + 10.0)
        XCTAssertGreaterThan(expensiveHbMax, baseMax + 10.0)
        XCTAssertGreaterThan(expensiveWd, baseWd + 10.0)
    }

    func testLegacyMinuteRecordWithoutCostFieldsStillDecodesAsNil() throws {
        let legacy = """
        {"agents":2,"app_version":"1.2.3","chat_items":100,"freeze_max_ms":0,"freeze_total_ms":0,\
        "freezes":0,"id":"00000000-0000-0000-0000-000000000099","kind":"minute","load_avg_15m":1.0,\
        "load_avg_1m":1.2,"load_avg_5m":1.1,"main_cpu_ms":50,"main_cpu_pct":0.08,"mounted_chat_rows":12,\
        "open_windows":1,"panel":"kanban","processors":10,"screen":"work/kanban","stacks_captured":0,\
        "tasks":10,"ts_epoch_ms":1700000000000,"uptime_secs":60,"window_seconds":60}
        """
        let decoded = try JSONDecoder().decode(ResponsivenessMinuteRecord.self, from: Data(legacy.utf8))
        XCTAssertEqual(decoded.appVersion, "1.2.3")
        XCTAssertNil(decoded.monitorHeartbeatCpuMs)
        XCTAssertNil(decoded.monitorWatchdogCpuMs)
        XCTAssertNil(decoded.monitorHeartbeatMaxMs)
    }

    // MARK: - Helpers

    private func makeRecord(
        tsEpochMs: Int64,
        context: String,
        duration: Double = 300,
        frameAddresses: [UInt] = []
    ) -> StallRecord {
        StallRecord(
            tsEpochMs: tsEpochMs,
            durationMs: duration,
            heartbeatIntervalMs: 100,
            thresholdMs: 250,
            context: context,
            frameAddresses: frameAddresses
        )
    }
}
