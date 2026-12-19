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
    private let uiStarted = UIUpdateCounters.shared.currentCounts()

    init() throws {
        cpuStarted = try Self.cpuSeconds()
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
        let ui = UIUpdateCounters.shared.currentCounts()
        result["engine_events"] = Double(ui.engineEventsMainActor - uiStarted.engineEventsMainActor)
        result["window_body"] = Double(ui.windowBodyEvaluations - uiStarted.windowBodyEvaluations)
        result["card_body"] = Double(ui.cardBodyEvaluations - uiStarted.cardBodyEvaluations)
        for (key, value) in NavigatorWorkCounters.shared.drain() {
            result["navigator_\(key)"] = Double(value)
        }
        return result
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
