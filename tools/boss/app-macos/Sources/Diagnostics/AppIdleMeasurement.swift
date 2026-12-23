import AppKit
import Darwin
import os
import SwiftUI

/// Opt-in attribution shared by the quiet app capture and the hosted CI guard.
/// Keeping these counters outside observed state prevents the probe itself
/// from scheduling SwiftUI work.
@MainActor
final class AppIdleMeasurement {
    static var active: AppIdleMeasurement?
    var work: [String: Int] = [:]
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

    private static func cpuSeconds() throws -> Double {
        let thread = mach_thread_self()
        defer { mach_port_deallocate(mach_task_self_, thread) }
        var info = thread_basic_info()
        var count = mach_msg_type_number_t(MemoryLayout<thread_basic_info>.size / MemoryLayout<integer_t>.size)
        let status = withUnsafeMutablePointer(to: &info) {
            $0.withMemoryRebound(to: integer_t.self, capacity: Int(count)) {
                thread_info(thread, thread_flavor_t(THREAD_BASIC_INFO), $0, &count)
            }
        }
        guard status == KERN_SUCCESS else { throw NSError(domain: "MainThreadCPU", code: Int(status)) }
        return Double(info.user_time.seconds + info.system_time.seconds)
            + Double(info.user_time.microseconds + info.system_time.microseconds) / 1_000_000
    }
}

/// Counts actual AppKit layout passes, not calls by a test to force layout.
final class AppIdleHostingView<Content: View>: NSHostingView<Content> {
    override func layout() {
        AppIdleMeasurement.active?.work["window_layout", default: 0] += 1
        super.layout()
    }
}
