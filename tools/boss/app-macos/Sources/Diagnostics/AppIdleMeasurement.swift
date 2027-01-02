import AppKit
import Darwin
import os
import SwiftUI

/// Host contention sample shared by idle CPU and typing-latency diagnostics.
/// `hostName` can DNS-resolve, so capture this outside a timed window.
struct AppIdleHostEnvironment: Sendable {
    let host: String
    let processors: Int
    let loadAverage: (Double, Double, Double)

    static func current() -> Self {
        var load = [0.0, 0.0, 0.0]
        let count = getloadavg(&load, 3)
        let host = ProcessInfo.processInfo.hostName.replacingOccurrences(of: " ", with: "_")
        return Self(
            host: host.isEmpty ? "unknown" : host,
            processors: ProcessInfo.processInfo.activeProcessorCount,
            loadAverage: (
                count > 0 ? load[0] : -1,
                count > 1 ? load[1] : -1,
                count > 2 ? load[2] : -1
            )
        )
    }
}

/// Composer input-to-layout sample for the idle typing budget.
/// `line` is the greppable `APPIDLE_TYPING_SAMPLE` record; keep field names stable.
struct AppIdleTypingSample: Sendable {
    let latenciesMs: [Double]
    let scheduleMs: [Double]
    let scheduleCpuMs: [Double]
    let workMs: [Double]
    let workCpuMs: [Double]
    let insertMs: [Double]
    let layoutMs: [Double]
    let stalls: [String]
    let mainCPUMs: Double
    let wallMs: Double
    let replayedEvents: Int
    let host: String
    let processors: Int
    let loadAverage: (Double, Double, Double)
    var chatLayouts: Int = 0
    var chatLayoutMaxMs: Double = 0
    var chatLayoutMaxCpuMs: Double = 0
    var chatLayoutsPerEvent: [Int] = []
    var chatLayoutMaxMsPerEvent: [Double] = []
    var counters: [String: Double] = [:]

    var failureDetails: String { ([line] + stalls).joined(separator: "\n") }

    var inputs: Int { latenciesMs.count }
    var p95Ms: Double { Self.percentile(latenciesMs, 95) }
    var maxMs: Double { latenciesMs.max() ?? 0 }
    var scheduleP95Ms: Double { Self.percentile(scheduleMs, 95) }
    var scheduleMaxMs: Double { scheduleMs.max() ?? 0 }
    var workP95Ms: Double { Self.percentile(workMs, 95) }
    var workMaxMs: Double { workMs.max() ?? 0 }
    var workCpuP95Ms: Double { Self.percentile(workCpuMs, 95) }
    var workCpuMaxMs: Double { workCpuMs.max() ?? -1 }
    var maxChatLayoutsPerEvent: Int { chatLayoutsPerEvent.max() ?? 0 }

    /// Same nearest-rank index the idle budget has always used.
    static func percentile(_ values: [Double], _ percent: Int) -> Double {
        let sorted = values.filter { $0 >= 0 }.sorted()
        guard !sorted.isEmpty else { return -1 }
        return sorted[sorted.count * percent / 100]
    }

    var metrics: [String: Double] {
        [
            "inputs": Double(inputs),
            "p95_ms": p95Ms,
            "max_ms": maxMs,
            "main_cpu_ms": mainCPUMs,
            "wall_ms": wallMs,
            "replayed_events": Double(replayedEvents),
            "processors": Double(processors),
            "loadavg_1": loadAverage.0,
            "loadavg_5": loadAverage.1,
            "loadavg_15": loadAverage.2,
            "schedule_p95_ms": scheduleP95Ms,
            "schedule_max_ms": scheduleMaxMs,
            "schedule_cpu_p95_ms": Self.percentile(scheduleCpuMs, 95),
            "work_p95_ms": workP95Ms,
            "work_max_ms": workMaxMs,
            "work_cpu_p95_ms": workCpuP95Ms,
            "work_cpu_max_ms": workCpuMaxMs,
            "chat_layouts": Double(chatLayouts),
            "chat_layout_max_ms": chatLayoutMaxMs,
            "chat_layout_max_cpu_ms": chatLayoutMaxCpuMs,
            "event_chat_layouts_max": Double(maxChatLayoutsPerEvent),
        ]
    }

    var line: String {
        let latencies = latenciesMs.map(Self.field).joined(separator: ",")
        var fields = [
            "APPIDLE_TYPING_SAMPLE",
            "p95_ms=\(Self.field(p95Ms))",
            "max_ms=\(Self.field(maxMs))",
            "main_cpu_ms=\(Self.field(mainCPUMs))",
            "wall_ms=\(Self.field(wallMs))",
            "replayed_events=\(replayedEvents)",
            "host=\(host)",
            "processors=\(processors)",
            "loadavg=\(Self.field(loadAverage.0)),\(Self.field(loadAverage.1)),\(Self.field(loadAverage.2))",
            "inputs=\(inputs)",
            "latencies_ms=\(latencies)",
            "schedule_ms=\(scheduleMs.map(Self.field).joined(separator: ","))",
            "schedule_cpu_ms=\(scheduleCpuMs.map(Self.field).joined(separator: ","))",
            "work_ms=\(workMs.map(Self.field).joined(separator: ","))",
            "work_cpu_ms=\(workCpuMs.map(Self.field).joined(separator: ","))",
            "insert_ms=\(insertMs.map(Self.field).joined(separator: ","))",
            "layout_ms=\(layoutMs.map(Self.field).joined(separator: ","))",
            "schedule_p95_ms=\(Self.field(scheduleP95Ms))",
            "schedule_max_ms=\(Self.field(scheduleMaxMs))",
            "work_p95_ms=\(Self.field(workP95Ms))",
            "work_max_ms=\(Self.field(workMaxMs))",
            "work_cpu_p95_ms=\(Self.field(workCpuP95Ms))",
            "work_cpu_max_ms=\(Self.field(workCpuMaxMs))",
            "chat_layouts=\(chatLayouts)",
            "chat_layout_max_ms=\(Self.field(chatLayoutMaxMs))",
            "chat_layout_max_cpu_ms=\(Self.field(chatLayoutMaxCpuMs))",
        ]
        if !chatLayoutsPerEvent.isEmpty {
            fields.append("event_chat_layouts=\(chatLayoutsPerEvent.map(String.init).joined(separator: ","))")
            fields.append("event_chat_layout_max_ms=\(chatLayoutMaxMsPerEvent.map(Self.field).joined(separator: ","))")
        }
        return fields.joined(separator: " ")
    }

    private static func field(_ value: Double) -> String {
        String(format: "%.2f", value)
    }
}

/// Opt-in attribution shared by the quiet app capture and the hosted CI guard.
/// Keeping these counters outside observed state prevents the probe itself
/// from scheduling SwiftUI work.
@MainActor
final class AppIdleMeasurement {
    static var active: AppIdleMeasurement?
    var work: [String: Int] = [:]
    var durations: [String: Double] = [:]
    var maxima: [String: Double] = [:]
    private(set) var chatLayoutPassesMs: [Double] = []
    private(set) var chatLayoutPassesCpuMs: [Double] = []
    private var invalidationAddresses: [String: [[UInt]: Int]] = [:]
    var invalidationStacks: [String: [String]] {
        invalidationAddresses.flatMap { surface, stacks in
            stacks.enumerated().map { index, entry in
                ("\(surface)_\(index)_count_\(entry.value)", MainThreadBacktrace.symbolicatedStrings(entry.key))
            }
        }.reduce(into: [:]) { $0[$1.0] = $1.1 }
    }

    func recordMaximum(_ key: String, _ value: Double) {
        if value > maxima[key, default: 0] {
            maxima[key] = value
        }
    }

    func recordChatLayoutPass(wallMs: Double, cpuMs: Double) {
        chatLayoutPassesMs.append(wallMs)
        chatLayoutPassesCpuMs.append(cpuMs)
    }

    func chatLayoutSlice(since startIndex: Int) -> (passes: Int, maxMs: Double) {
        guard startIndex < chatLayoutPassesMs.count else { return (0, 0) }
        let slice = chatLayoutPassesMs[startIndex...]
        return (slice.count, slice.max() ?? 0)
    }

    func recordInvalidation(_ key: String) {
        guard captureInvalidationStacks, work[key, default: 0] <= 128 else { return }
        let addresses = Thread.callStackReturnAddresses.prefix(32).map(\.uintValue)
        invalidationAddresses[key, default: [:]][addresses, default: 0] += 1
    }
    var captureInvalidationStacks = false
    private var observers: [CFRunLoopObserver] = []
    private var awakeSince: Double?
    private var awakeSeconds = 0.0
    private let started = ProcessInfo.processInfo.systemUptime
    private let cpuStarted: Double
    private let processStarted: [String: Double]
    private let uiStarted = UIUpdateCounters.shared.currentCounts()

    init() throws {
        cpuStarted = try Self.cpuSeconds()
        processStarted = Self.processUsage()
        _ = NavigatorWorkCounters.shared.drain()
        awakeSince = started
        // Core Animation commits during beforeWaiting. End the busy interval
        // AFTER those observers, not at order zero (which miscounts layout as
        // sleep). Begin it before all afterWaiting observers for the same reason.
        for (activity, order) in [(CFRunLoopActivity.beforeWaiting, Int.max), (.afterWaiting, Int.min)] {
            let observer = CFRunLoopObserverCreateWithHandler(nil, activity.rawValue,
                true, order) { [weak self] _, activity in
                MainActor.assumeIsolated {
                    guard let self else { return }
                    let now = ProcessInfo.processInfo.systemUptime
                    if activity == .beforeWaiting {
                        if let awakeSince = self.awakeSince { self.awakeSeconds += now - awakeSince }
                        self.awakeSince = nil
                    } else if self.awakeSince == nil {
                        self.awakeSince = now
                    }
                }
            }
            if let observer {
                observers.append(observer)
                CFRunLoopAddObserver(CFRunLoopGetMain(), observer, .commonModes)
            }
        }
        Self.active = self
    }

    func finish() throws -> [String: Double] {
        let now = ProcessInfo.processInfo.systemUptime
        if let awakeSince { awakeSeconds += now - awakeSince }
        for observer in observers { CFRunLoopRemoveObserver(CFRunLoopGetMain(), observer, .commonModes) }
        observers.removeAll()
        Self.active = nil
        let seconds = now - started
        var result = work.mapValues(Double.init)
        result.merge(durations, uniquingKeysWith: +)
        for (key, value) in maxima { result[key] = value }
        result["seconds"] = seconds
        result["main_cpu_percent"] = 100 * (try Self.cpuSeconds() - cpuStarted) / seconds
        result["main_awake_percent"] = 100 * awakeSeconds / seconds
        for (key, value) in Self.processUsage() {
            if let start = processStarted[key] { result[key] = value - start }
        }
        let ui = UIUpdateCounters.shared.currentCounts()
        result["engine_events"] = Double(ui.engineEventsMainActor - uiStarted.engineEventsMainActor)
        result["window_body"] = Double(ui.windowBodyEvaluations - uiStarted.windowBodyEvaluations)
        result["card_body"] = Double(ui.cardBodyEvaluations - uiStarted.cardBodyEvaluations)
        for (key, value) in NavigatorWorkCounters.shared.drain() {
            result["navigator_\(key)"] = Double(value)
        }
        return result
    }

    /// Process-wide hardware counters, reported next to the main-thread CPU
    /// time and never used in a budget. CPU time for the same work grows on an
    /// efficiency core or a down-clocked one; instructions barely move. So a
    /// slow sample with unchanged instructions is the host, not the app.
    /// Empty when the kernel refuses the query.
    private static func processUsage() -> [String: Double] {
        var info = rusage_info_v6()
        let status = withUnsafeMutablePointer(to: &info) {
            $0.withMemoryRebound(to: rusage_info_t?.self, capacity: 1) {
                proc_pid_rusage(getpid(), RUSAGE_INFO_V6, $0)
            }
        }
        var timebase = mach_timebase_info_data_t()
        guard status == 0, mach_timebase_info(&timebase) == KERN_SUCCESS else { return [:] }
        let millisecondsPerTick = Double(timebase.numer) / Double(timebase.denom) / 1_000_000
        return [
            "process_cpu_ms": Double(info.ri_user_time + info.ri_system_time) * millisecondsPerTick,
            "process_pcore_cpu_ms": Double(info.ri_user_ptime + info.ri_system_ptime) * millisecondsPerTick,
            "process_minstructions": Double(info.ri_instructions) / 1_000_000,
            "process_mcycles": Double(info.ri_cycles) / 1_000_000,
        ]
    }

    static func cpuSeconds() throws -> Double {
        try AppIdleThreadCPU().seconds()
    }
}

/// Owns a send right for the measured thread, so the replay queue reads main
/// thread CPU rather than its own. Retained until the final input is drained.
final class AppIdleThreadCPU: @unchecked Sendable {
    let thread = mach_thread_self()

    deinit { mach_port_deallocate(mach_task_self_, thread) }

    static func milliseconds(from start: Double?, to end: Double?) -> Double {
        guard let start, let end, end >= start else { return -1 }
        return (end - start) * 1_000
    }

    func seconds() throws -> Double { try snapshot().seconds }

    func snapshot() throws -> (seconds: Double, runState: Int32) {
        var info = thread_basic_info()
        var count = mach_msg_type_number_t(MemoryLayout<thread_basic_info>.size / MemoryLayout<integer_t>.size)
        let status = withUnsafeMutablePointer(to: &info) {
            $0.withMemoryRebound(to: integer_t.self, capacity: Int(count)) {
                thread_info(thread, thread_flavor_t(THREAD_BASIC_INFO), $0, &count)
            }
        }
        guard status == KERN_SUCCESS else { throw NSError(domain: "MainThreadCPU", code: Int(status)) }
        let seconds = Double(info.user_time.seconds + info.system_time.seconds)
            + Double(info.user_time.microseconds + info.system_time.microseconds) / 1_000_000
        return (seconds, info.run_state)
    }
}

