import Darwin
import Foundation
import os

/// Per-key diagnostics for the idle test/capture, not the app's heartbeat monitor.
/// No stack capture or symbolication on the fast path. A phase must remain active
/// across capture; otherwise its stack could describe the next key or an idle loop.
final class AppIdleTypingWatchdog: @unchecked Sendable {
    struct Timing {
        let insertMs: Double
        let layoutMs: Double
    }

    private struct Phase {
        let key: Int
        let name: String
        let started: UInt64
        let cpuStarted: Double?
        var captures = 0
        var lastCapture: UInt64 = 0
    }

    private let state = OSAllocatedUnfairLock<Phase?>(initialState: nil)
    private let queue = DispatchQueue(label: "boss.idle.typing-watchdog", qos: .userInitiated)
    private let mainThread: AppIdleThreadCPU
    private let timer: DispatchSourceTimer
    private let emit: @Sendable (String) -> Void
    // Accessed only on queue; finish drains that queue before reading.
    private var lines: [String] = []

    @MainActor
    init(emit: @escaping @Sendable (String) -> Void = { print($0); fflush(stdout) }) {
        mainThread = AppIdleThreadCPU()
        self.emit = emit
        timer = DispatchSource.makeTimerSource(queue: queue)
        timer.schedule(deadline: .now() + .milliseconds(25), repeating: .milliseconds(25))
        // DispatchSource's handler type does not require Sendable. Spell it out
        // so this closure cannot inherit the initializer's main-actor isolation.
        timer.setEventHandler { @Sendable [weak self] in self?.tick() }
        timer.resume()
    }

    deinit { timer.cancel() }

    @MainActor
    func measure(key: Int, insert: () -> Void, layout: () -> Void) -> Timing {
        let started = DispatchTime.now().uptimeNanoseconds
        state.withLock { $0 = Phase(key: key, name: "insert", started: started,
                                    cpuStarted: try? mainThread.seconds()) }
        insert()
        let inserted = DispatchTime.now().uptimeNanoseconds
        let cpu = try? mainThread.seconds()
        state.withLock {
            let captures = $0?.captures ?? 0
            let last = $0?.lastCapture ?? 0
            $0 = Phase(key: key, name: "layout", started: inserted, cpuStarted: cpu,
                       captures: captures, lastCapture: last)
        }
        layout()
        let ended = DispatchTime.now().uptimeNanoseconds
        state.withLock { $0 = nil }
        return Timing(insertMs: Double(inserted - started) / 1_000_000,
                      layoutMs: Double(ended - inserted) / 1_000_000)
    }

    @MainActor
    func finish() -> [String] {
        state.withLock { $0 = nil }
        timer.cancel()
        return queue.sync { lines }
    }

    private func tick() {
        guard let phase = state.withLock({ $0 }), phase.captures < 3 else { return }
        // Snapshot before reading the clock: a key may start between those
        // operations, and unsigned subtraction must never see a future start.
        let now = DispatchTime.now().uptimeNanoseconds
        guard now - phase.started >= 100_000_000,
              phase.lastCapture == 0 || now - phase.lastCapture >= 250_000_000 else { return }
        // Query run state before capture suspends the thread itself.
        let status = try? mainThread.snapshot()
        let addresses = MainThreadBacktrace.capture(thread: mainThread.thread)
        let stillActive = state.withLock { current in
            guard current?.key == phase.key, current?.name == phase.name,
                  current?.started == phase.started else { return false }
            current?.captures += 1
            current?.lastCapture = now
            return true
        }
        guard stillActive else { return }
        // The target is resumed before dladdr/string allocation. Unlike the app
        // heartbeat monitor, this bounded test diagnostic must reach the test log.
        let frames = MainThreadBacktrace.symbolicatedStrings(addresses)
            .joined(separator: " | ").replacingOccurrences(of: "\n", with: " ")
        let elapsed = Double(now - phase.started) / 1_000_000
        let cpu = AppIdleThreadCPU.milliseconds(from: phase.cpuStarted, to: status?.seconds)
        let line = "APPIDLE_TYPING_STALL key=\(phase.key) phase=\(phase.name)"
            + " sample=\(phase.captures + 1) elapsed_ms=\(String(format: "%.2f", elapsed))"
            + " main_cpu_ms=\(String(format: "%.2f", cpu)) run_state=\(status?.runState ?? -1)"
            + " frames=\(frames.isEmpty ? "unavailable" : frames)"
        lines.append(line)
        emit(line)
    }
}
