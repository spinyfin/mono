import Foundation

/// CPU contention from other processes, which is what a shared CI host applies.
/// Each child spins until `stop()`, and ends itself after `lifetimeSeconds` if
/// the test process dies first, so a crashed run cannot leave load behind.
struct AppIdleLoadProcesses {
    private static let lifetimeSeconds = 60
    private let children: [Process]
    private let cpuSecondsAtStart: Double

    var count: Int { children.count }
    var isRunning: Bool { children.contains(where: \.isRunning) }

    init(count: Int) throws {
        var started: [Process] = []
        do {
            for _ in 0..<count {
                let child = Process()
                child.executableURL = URL(fileURLWithPath: "/usr/bin/perl")
                child.arguments = ["-e", "alarm \(Self.lifetimeSeconds); 1 while 1"]
                try child.run()
                started.append(child)
            }
        } catch {
            Self.terminate(started)
            throw error
        }
        children = started
        cpuSecondsAtStart = Self.reapedChildCPUSeconds()
    }

    /// Ends the load and returns the CPU time its processes used, which shows
    /// whether they really competed for processors.
    @discardableResult
    func stop() -> Double {
        Self.terminate(children)
        return Self.reapedChildCPUSeconds() - cpuSecondsAtStart
    }

    private static func reapedChildCPUSeconds() -> Double {
        var usage = rusage()
        guard getrusage(RUSAGE_CHILDREN, &usage) == 0 else { return 0 }
        return [usage.ru_utime, usage.ru_stime]
            .reduce(0) { $0 + Double($1.tv_sec) + Double($1.tv_usec) / 1_000_000 }
    }

    private static func terminate(_ children: [Process]) {
        for child in children where child.isRunning { child.terminate() }
        for child in children { child.waitUntilExit() }
    }
}
