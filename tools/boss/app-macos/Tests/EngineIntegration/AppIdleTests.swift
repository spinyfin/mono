import os
import ThrownErrorReporting
import XCTest
@testable import Boss

/// Five seconds covers multiple animation cycles and 25 replay batches. Quiet or unchanged
/// input must leave at least 80% of a CPU and 70% of run-loop time idle; normal
/// update traffic must leave a majority idle. The slack accommodates timer
/// alignment and shared CI hosts, not a continuously updating layout graph.
private enum IdleBudget {
    static let seconds = 5.0
    static let quietCPUPercent = 20.0
    static let quietAwakePercent = 30.0
    static let updateCPUPercent = 35.0
    static let updateAwakePercent = 45.0
    static let quietLayouts = 12.0
    static let unchangedLayouts = 18.0
    // Input includes queueing behind replayed events and the resulting layout.
    // A typical key must paint within 50 ms; no key may stall for 250 ms.
    static let inputP95Milliseconds = 50.0
    static let inputMaxMilliseconds = 250.0
    // One worker/task/state notification may update its local presentation,
    // but cannot rebuild the transcript or reparse stable grid start times.
    // CPU is the median of five independently delivered, changing events of
    // each kind, each observed for 400 ms. This rejects sustained regressions
    // without letting a single noisy host interval decide the result. Every
    // sample must still pass all deterministic work counters below.
    static let eventSamples = 5
    static let eventCPUMilliseconds = 40.0
    static let eventLayouts = 3.0
    static let eventBodies = 2.0
    // One changing chat event or window activation may lay out the chat panel
    // and settle scroll position without looping or stalling keystrokes.
    static let chatEventLayouts = 4.0
    static let chatSingleLayoutMaxMilliseconds = 100.0
}

/// One budgeted event sample, kept so a CI log shows what was measured and on
/// what host. `cpu_ms` is main-thread CPU only; the `process_*` values cover
/// every thread of this test process and are never budgeted.
private struct IdleCPUSample {
    let cpuMilliseconds: Double
    let result: [String: Double]

    private var awakeMilliseconds: Double? {
        guard let percent = result["main_awake_percent"], let seconds = result["seconds"] else { return nil }
        return percent * seconds * 10
    }

    private static let processKeys = [
        "process_cpu_ms", "process_pcore_cpu_ms", "process_minstructions", "process_mcycles",
    ]

    /// The one line per surface and event to search a test log for.
    static func line(surface: String, event: Int, median: Double, samples: [IdleCPUSample]) -> String {
        func list(_ value: (IdleCPUSample) -> Double?) -> String {
            "[" + samples.map { value($0).map(format) ?? "unavailable" }.joined(separator: ",") + "]"
        }
        var host = [CChar](repeating: 0, count: 256)
        let named = gethostname(&host, host.count - 1) == 0
        var load = [Double](repeating: 0, count: 3)
        let loaded = getloadavg(&load, 3) == 3
        let process = ProcessInfo.processInfo
        let thermal = switch process.thermalState {
        case .nominal: "nominal"
        case .fair: "fair"
        case .serious: "serious"
        case .critical: "critical"
        @unknown default: "unknown"
        }
        var fields = [
            "APPIDLE_CPU_SAMPLE", "surface=\(surface)", "event=\(event)", "cpu_scope=main-thread",
            "median_cpu_ms=\(format(median))", "budget_ms=\(format(IdleBudget.eventCPUMilliseconds))",
            "cpu_ms=\(list { $0.cpuMilliseconds })",
            "wall_ms=\(list { $0.result["seconds"].map { $0 * 1000 } })",
            "awake_ms=\(list { $0.awakeMilliseconds })",
        ]
        fields += processKeys.map { key in "\(key)=\(list { $0.result[key] })" }
        fields += [
            "host=\(named ? String(cString: host) : "unavailable")",
            "active_processors=\(process.activeProcessorCount)",
            "thermal=\(thermal)",
            "load_avg=\(loaded ? "[" + load.map(format).joined(separator: ",") + "]" : "unavailable")",
        ]
        return fields.joined(separator: " ")
    }

    /// The nonzero deterministic work counters of each sample, on one line.
    static func counters(_ samples: [IdleCPUSample]) -> String {
        samples.enumerated().map { index, sample in "sample\(index + 1)\(counters(of: sample.result))" }
            .joined(separator: " ")
    }

    /// The nonzero deterministic work counters of one measurement. A failed
    /// count names the work that shared its window, such as a model publish
    /// that no engine event caused.
    static func counters(of result: [String: Double]) -> String {
        let measured = Set(processKeys + ["seconds", "main_cpu_percent", "main_awake_percent"])
        let work = result.filter { !measured.contains($0.key) && $0.value != 0 }
            .sorted { $0.key < $1.key }
            .map { "\($0.key)=\(format($0.value))" }
        return "{\(work.joined(separator: ","))}"
    }

    private static func format(_ value: Double) -> String { String(format: "%.2f", value) }
}

@MainActor
final class AppIdleTests: XCTestCase {
    func testKanbanBecomesIdle() async { await reportingThrownError { try await check(.kanban) } }
    func testNavigatorBecomesIdle() async { await reportingThrownError { try await check(.navigator) } }
    func testAgentsBecomeIdle() async { await reportingThrownError { try await check(.agents) } }
    func testCoordinatorBecomesIdle() async { await reportingThrownError { try await check(.coordinator) } }

    /// The connected window polls for critical-priority requests every five
    /// seconds, so a tick can land inside any event's window. A tick that
    /// changes nothing must add no work there: it used to publish the model,
    /// which rebuilt the navigator chrome and laid the window out once more
    /// than a worker update is allowed.
    func testAnUnchangedCriticalPriorityPollAddsNoWorkToAWorkerUpdate() async throws {
        let scenario = BossIdleScenario()
        defer { scenario.close() }
        try await scenario.show(.navigator)
        _ = try await scenario.measureSingleUpdates(revision: 1)
        let results = try await scenario.measureSingleUpdates(revision: 2) {
            scenario.model.pollCriticalPriorityRequests()
        }
        let worker = try XCTUnwrap(results.first)
        let counters = IdleCPUSample.counters(of: worker)
        print("IDLE_POLL navigator event 0 \(counters)")
        XCTAssertEqual(worker["navigator_modelPublish", default: 0], 0, "navigator_modelPublish counters: \(counters)")
        XCTAssertLessThanOrEqual(worker["window_layout", default: 0], IdleBudget.eventLayouts,
            "window_layout counters: \(counters)")
    }

    private func check(_ surface: BossIdleScenario.Surface) async throws {
        let scenario = BossIdleScenario()
        defer { scenario.close() }
        try await scenario.show(surface)
        for (phase, changing) in [("quiet", nil), ("unchanged", false), ("updates", true)] as [(String, Bool?)] {
            let result = try await scenario.measure(surface, changing: changing, seconds: IdleBudget.seconds)
            let label = "\(surface.rawValue)-\(phase)"
            print("IDLE_PERF \(label) \(result)")
            // Every message names its metric and lists the window's other work.
            let named = { (metric: String) in "\(label) \(metric) counters: \(IdleCPUSample.counters(of: result))" }
            let updates = changing == true
            XCTAssertLessThanOrEqual(try XCTUnwrap(result["main_cpu_percent"]),
                updates ? IdleBudget.updateCPUPercent : IdleBudget.quietCPUPercent, named("main_cpu_percent"))
            XCTAssertLessThanOrEqual(try XCTUnwrap(result["main_awake_percent"]),
                updates ? IdleBudget.updateAwakePercent : IdleBudget.quietAwakePercent, named("main_awake_percent"))
            if !updates {
                XCTAssertLessThanOrEqual(result["window_layout", default: 0],
                    changing == nil ? IdleBudget.quietLayouts : IdleBudget.unchangedLayouts, named("window_layout"))
                XCTAssertEqual(result["transcript_build", default: 0], 0, named("transcript_build"))
                XCTAssertEqual(result["navigator_boardLayoutBuild", default: 0], 0, named("navigator_boardLayoutBuild"))
            }
            if changing == nil {
                // Nothing reaches a quiet app, so nothing may publish its model.
                // A periodic publish seen here will sooner or later land in one
                // event's window below and be counted against that event.
                XCTAssertEqual(result["navigator_modelPublish", default: 0], 0, named("navigator_modelPublish"))
            }
            if changing != nil {
                XCTAssertGreaterThanOrEqual(try XCTUnwrap(result["offered_batches"]), 20, named("offered_batches"))
                XCTAssertEqual(result["engine_events"], result["offered_batches"].map { $0 * 3 }, named("engine_events"))
            }
        }
        var samplesByEvent: [Int: [IdleCPUSample]] = [:]
        for sample in 1...IdleBudget.eventSamples {
            for (index, result) in try await scenario.measureSingleUpdates(revision: sample).enumerated() {
                let label = "\(surface.rawValue) event \(index) sample \(sample)"
                print("IDLE_EVENT \(label) \(result)")
                let named = { (metric: String) in "\(label) \(metric) counters: \(IdleCPUSample.counters(of: result))" }
                XCTAssertEqual(result["engine_events"], 1, named("engine_events"))
                if index == 0 { XCTAssertEqual(result["grid_sync"], 1, named("grid_sync")) }
                let cpuMilliseconds = try XCTUnwrap(result["main_cpu_percent"]) * XCTUnwrap(result["seconds"]) * 10
                samplesByEvent[index, default: []].append(
                    IdleCPUSample(cpuMilliseconds: cpuMilliseconds, result: result))
                XCTAssertLessThanOrEqual(result["window_layout", default: 0], IdleBudget.eventLayouts, named("window_layout"))
                for counter in ["window_body", "chat_body", "agents_body", "agent_slot_body", "card_body", "navigator_navigatorBody", "navigator_rowBody"] {
                    XCTAssertLessThanOrEqual(result[counter, default: 0], IdleBudget.eventBodies, named(counter))
                }
                XCTAssertEqual(result["transcript_build", default: 0], 0, named("transcript_build"))
                XCTAssertEqual(result["grid_date_parse", default: 0], 0, named("grid_date_parse"))
            }
        }
        for index in samplesByEvent.keys.sorted() {
            let samples = try XCTUnwrap(samplesByEvent[index])
            let sorted = samples.map(\.cpuMilliseconds).sorted()
            let median = sorted[sorted.count / 2]
            let line = IdleCPUSample.line(surface: surface.rawValue, event: index, median: median, samples: samples)
            print(line)
            XCTAssertLessThanOrEqual(median, IdleBudget.eventCPUMilliseconds,
                "\(line) counters: \(IdleCPUSample.counters(samples))")
        }
        if surface == .coordinator {
            let largeMessages = scenario.model.coordinatorChat.items.compactMap { item -> CoordinatorChatMessageItem? in
                if case let .message(message) = item.kind, message.text.utf8.count > 4 * 1024 { return message }
                return nil
            }
            XCTAssertGreaterThanOrEqual(largeMessages.count, 25, "Expected many >4 KB messages in coordinator transcript")
            let chatEvents = try await scenario.measureChatLayoutEvents()
            for event in chatEvents {
                let detail = "\(event.line) counters: \(IdleCPUSample.counters(of: event.result))"
                XCTAssertEqual(event.scrollInLayout, 0, detail)
                XCTAssertLessThanOrEqual(event.chatLayouts, IdleBudget.chatEventLayouts, detail)
                XCTAssertLessThanOrEqual(event.chatLayoutMaxMs, IdleBudget.chatSingleLayoutMaxMilliseconds, detail)
            }
            // Opt-in reproduction inputs (see the app README). CI sets neither.
            let environment = ProcessInfo.processInfo.environment
            let forceQueued = environment["BOSS_IDLE_FORCE_QUEUED"] == "1"
            let hogs = CPUHogs(count: environment["BOSS_IDLE_CPU_HOGS"].flatMap(Int.init) ?? 0)
            defer { hogs.stop() }
            print("APPIDLE_EXPERIMENT force_queued=\(forceQueued) cpu_hogs=\(hogs.count)")
            let typing = try await scenario.measureTyping(forceQueued: forceQueued)
            hogs.stop()
            print("IDLE_TYPING \(typing.metrics)")
            print("IDLE_TYPING_COUNTERS \(IdleCPUSample.counters(of: typing.counters))")
            let typingDetails = "\(typing.failureDetails)\ncounters: \(IdleCPUSample.counters(of: typing.counters))"
            XCTAssertGreaterThanOrEqual(Double(typing.inputs), 20, typingDetails)
            XCTAssertEqual(typing.counters["chat_scroll_in_layout", default: 0], 0, typingDetails)
            XCTAssertLessThanOrEqual(typing.p95Ms, IdleBudget.inputP95Milliseconds, typingDetails)
            XCTAssertLessThanOrEqual(typing.maxMs, IdleBudget.inputMaxMilliseconds, typingDetails)
            XCTAssertLessThanOrEqual(typing.chatLayoutMaxMs, IdleBudget.chatSingleLayoutMaxMilliseconds, typingDetails)
        }
    }
}

/// Controlled CPU contention: spinning threads at the main thread's priority.
private final class CPUHogs: Sendable {
    let count: Int
    private let stopped = OSAllocatedUnfairLock(initialState: false)

    init(count: Int) {
        self.count = count
        for _ in 0..<count {
            let thread = Thread { [stopped] in
                var value: UInt64 = 1
                while !stopped.withLock({ $0 }) {
                    for _ in 0..<1_000_000 { value = value &* 6_364_136_223_846_793_005 &+ 1 }
                }
                withExtendedLifetime(value) {}
            }
            thread.qualityOfService = .userInteractive
            thread.start()
        }
    }

    func stop() { stopped.withLock { $0 = true } }
}
