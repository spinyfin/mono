import Darwin
import Foundation

/// Puts the calling thread in the real-time scheduling band, so other work on a
/// busy host cannot keep it waiting for a processor while typing is timed.
/// Running, blocking, and sleeping take as long as they did before, so the
/// typing budget still counts everything the app itself does.
///
/// macOS reports no per-thread "ready but waiting" time to an unprivileged
/// process, so the wait is removed here instead of subtracted afterwards.
struct AppIdleRealTimeThread {
    private let thread: thread_port_t
    private let originalPriority: Int

    /// The protection the typing budget is measured under. Returns nil only when
    /// `BOSS_IDLE_REALTIME=0` asks to reproduce the unprotected measurement.
    static func unlessDisabled() throws -> AppIdleRealTimeThread? {
        ProcessInfo.processInfo.environment["BOSS_IDLE_REALTIME"] == "0" ? nil : try AppIdleRealTimeThread()
    }

    /// Throws rather than measuring without the protection it was asked for.
    init() throws {
        thread = pthread_mach_thread_np(pthread_self())
        originalPriority = try Self.basePriority(thread)
        var timebase = mach_timebase_info_data_t()
        mach_timebase_info(&timebase)
        let ticks = { (milliseconds: UInt64) in
            UInt32(milliseconds * 1_000_000 * UInt64(timebase.denom) / UInt64(timebase.numer))
        }
        // No fixed period: keys arrive when replayed traffic does. The kernel
        // demotes a real-time thread that computes for about a second without
        // blocking, far beyond either typing limit.
        var policy = thread_time_constraint_policy_data_t(
            period: 0, computation: ticks(5), constraint: ticks(10), preemptible: 1)
        try Self.set(thread, THREAD_TIME_CONSTRAINT_POLICY, &policy)
    }

    /// Returns the thread to ordinary scheduling at its earlier priority. macOS
    /// does not let a thread take its quality-of-service class back.
    func restore() {
        do {
            var standard = thread_standard_policy_data_t()
            try Self.set(thread, THREAD_STANDARD_POLICY, &standard)
            var precedence = thread_precedence_policy_data_t(
                importance: integer_t(originalPriority - (try Self.basePriority(thread))))
            try Self.set(thread, THREAD_PRECEDENCE_POLICY, &precedence)
        } catch {
            print("APPIDLE_EXPERIMENT real_time_restore_failed=\(error)")
        }
    }

    private static func set<Policy>(_ thread: thread_port_t, _ flavor: Int32, _ policy: inout Policy) throws {
        let count = mach_msg_type_number_t(MemoryLayout<Policy>.size / MemoryLayout<integer_t>.size)
        let status = withUnsafeMutablePointer(to: &policy) {
            $0.withMemoryRebound(to: integer_t.self, capacity: Int(count)) {
                thread_policy_set(thread, thread_policy_flavor_t(flavor), $0, count)
            }
        }
        guard status == KERN_SUCCESS else { throw NSError(domain: "AppIdleThreadPolicy", code: Int(status)) }
    }

    private static func basePriority(_ thread: thread_port_t) throws -> Int {
        var info = thread_extended_info()
        var count = mach_msg_type_number_t(MemoryLayout<thread_extended_info>.size / MemoryLayout<integer_t>.size)
        let status = withUnsafeMutablePointer(to: &info) {
            $0.withMemoryRebound(to: integer_t.self, capacity: Int(count)) {
                thread_info(thread, thread_flavor_t(THREAD_EXTENDED_INFO), $0, &count)
            }
        }
        guard status == KERN_SUCCESS else { throw NSError(domain: "AppIdleThreadInfo", code: Int(status)) }
        return Int(info.pth_priority)
    }
}
