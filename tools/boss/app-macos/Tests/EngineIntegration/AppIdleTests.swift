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
}

@MainActor
final class AppIdleTests: XCTestCase {
    func testKanbanBecomesIdle() async throws { try await check(.kanban) }
    func testNavigatorBecomesIdle() async throws { try await check(.navigator) }
    func testAgentsBecomeIdle() async throws { try await check(.agents) }
    func testCoordinatorBecomesIdle() async throws { try await check(.coordinator) }

    private func check(_ surface: BossIdleScenario.Surface) async throws {
        let scenario = BossIdleScenario()
        defer { scenario.close() }
        try await scenario.show(surface)
        for (phase, changing) in [("quiet", nil), ("unchanged", false), ("updates", true)] as [(String, Bool?)] {
            let result = try await scenario.measure(surface, changing: changing, seconds: IdleBudget.seconds)
            let label = "\(surface.rawValue)-\(phase)"
            print("IDLE_PERF \(label) \(result)")
            let updates = changing == true
            XCTAssertLessThanOrEqual(try XCTUnwrap(result["main_cpu_percent"]),
                updates ? IdleBudget.updateCPUPercent : IdleBudget.quietCPUPercent, label)
            XCTAssertLessThanOrEqual(try XCTUnwrap(result["main_awake_percent"]),
                updates ? IdleBudget.updateAwakePercent : IdleBudget.quietAwakePercent, label)
            if !updates {
                XCTAssertLessThanOrEqual(result["window_layout", default: 0],
                    changing == nil ? IdleBudget.quietLayouts : IdleBudget.unchangedLayouts, label)
                XCTAssertEqual(result["transcript_build", default: 0], 0, label)
                XCTAssertEqual(result["navigator_boardLayoutBuild", default: 0], 0, label)
            }
            if changing != nil {
                XCTAssertGreaterThanOrEqual(try XCTUnwrap(result["offered_batches"]), 20, label)
                XCTAssertEqual(result["engine_events"], result["offered_batches"].map { $0 * 3 }, label)
            }
        }
        var cpuByEvent: [Int: [Double]] = [:]
        for sample in 1...IdleBudget.eventSamples {
            for (index, result) in try await scenario.measureSingleUpdates(revision: sample).enumerated() {
                let label = "\(surface.rawValue) event \(index) sample \(sample)"
                print("IDLE_EVENT \(label) \(result)")
                XCTAssertEqual(result["engine_events"], 1, label)
                if index == 0 { XCTAssertEqual(result["grid_sync"], 1, label) }
                let cpuMilliseconds = try XCTUnwrap(result["main_cpu_percent"]) * XCTUnwrap(result["seconds"]) * 10
                cpuByEvent[index, default: []].append(cpuMilliseconds)
                XCTAssertLessThanOrEqual(result["window_layout", default: 0], IdleBudget.eventLayouts, label)
                for counter in ["window_body", "chat_body", "agents_body", "agent_slot_body", "card_body", "navigator_navigatorBody", "navigator_rowBody"] {
                    XCTAssertLessThanOrEqual(result[counter, default: 0], IdleBudget.eventBodies, "\(label) \(counter)")
                }
                XCTAssertEqual(result["transcript_build", default: 0], 0, label)
                XCTAssertEqual(result["grid_date_parse", default: 0], 0, label)
            }
        }
        for index in cpuByEvent.keys.sorted() {
            let samples = try XCTUnwrap(cpuByEvent[index]).sorted()
            let median = samples[samples.count / 2]
            print("IDLE_EVENT_MEDIAN \(surface.rawValue) event \(index) cpu_ms=\(median) samples=\(samples)")
            XCTAssertLessThanOrEqual(median, IdleBudget.eventCPUMilliseconds, "\(surface.rawValue) event \(index)")
        }
        if surface == .coordinator {
            let typing = try await scenario.measureTyping()
            print("IDLE_TYPING \(typing)")
            XCTAssertGreaterThanOrEqual(try XCTUnwrap(typing["inputs"]), 20)
            XCTAssertLessThanOrEqual(try XCTUnwrap(typing["p95_ms"]), IdleBudget.inputP95Milliseconds)
            XCTAssertLessThanOrEqual(try XCTUnwrap(typing["max_ms"]), IdleBudget.inputMaxMilliseconds)
        }
    }
}
