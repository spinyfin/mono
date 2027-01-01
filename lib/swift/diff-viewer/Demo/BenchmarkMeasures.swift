import AppKit

/// What `bench` writes. Times are in milliseconds and memory in megabytes
/// (2^20 bytes) of physical footprint.
struct BenchmarkReport: Encodable {
    struct Environment: Encodable {
        let processor: String
        let system: String
        let optimised: Bool
        /// The one-minute load average when the run started. A busy machine
        /// inflates every time.
        let loadAverage: Double
    }

    struct Viewport: Encodable {
        let width: Int
        let height: Int
        let scale: Int
        let mode: String
        let highlight: Bool
        let inlineContent: Int
    }

    struct Patch: Encodable {
        let name: String
        let bytes: Int
        let files: Int
    }

    struct Open: Encodable {
        /// Off the main thread.
        let parseMS: Double
        /// From having the patch bytes to having drawn the viewport.
        let firstFrameMS: Double
        let longestMainThreadBlockMS: Double
        let rowsDrawn: Int
        let linesLaidOut: Int
        /// From the first contents arriving to the visible rows coloured, when
        /// the run was given contents to ask for.
        let contentsColouredMS: Double?
        /// Off the main thread. Nil when `--moves off`.
        let moveDetectionMS: Double?
        /// Applying the overlay on the main thread. Nil when `--moves off`.
        let overlayApplyMS: Double?
        let showsMoves: Bool
    }

    struct Timings: Encodable {
        let count: Int
        let p95MS: Double
        let worstMS: Double
        let maxRowsDrawn: Int
        let maxLinesLaidOut: Int
    }

    struct Memory: Encodable {
        /// Before the patch is read.
        let baselineMB: Double
        /// Above the baseline once the first frame is complete.
        let openedMB: Double
        /// Above the baseline after all the scrolling and jumping.
        let addedMB: Double
        /// The process's high-water mark above the baseline, parsing included.
        let peakAddedMB: Double
        /// Above the baseline once AppKit has also drawn the view into its
        /// layers, as it does in a window on screen.
        let addedWithLayersMB: Double
    }

    let syntaxPhasesMS: [String: Double]
    let syntaxSpanBytes: Int
    let environment: Environment
    let viewport: Viewport
    let patch: Patch
    let open: Open
    /// Each step scrolls an eighth of the viewport and draws what that exposes.
    let scrollStep: Timings
    /// Each jump goes to another file and redraws the whole viewport.
    let jump: Timings
    let memory: Memory
}

func milliseconds(since start: ContinuousClock.Instant) -> Double {
    (ContinuousClock.now - start) / .milliseconds(1)
}

func rounded(_ value: Double) -> Double {
    (value * 100).rounded() / 100
}

struct Samples {
    private var times: [Double] = []
    private var rows = 0
    private var lines = 0

    mutating func add(_ milliseconds: Double, rows drawn: Int, lines laidOut: Int) {
        times.append(milliseconds)
        rows = max(rows, drawn)
        lines = max(lines, laidOut)
    }

    var timings: BenchmarkReport.Timings {
        let sorted = times.sorted()
        let p95 = sorted.isEmpty ? 0 : sorted[Int((Double(sorted.count) * 0.95).rounded(.up)) - 1]
        return .init(count: sorted.count, p95MS: rounded(p95), worstMS: rounded(sorted.last ?? 0),
                     maxRowsDrawn: rows, maxLinesLaidOut: lines)
    }
}

/// How long the main run loop is busy: everything between two of its stages
/// except sleeping and not running at all.
@MainActor
final class MainThreadWatch {
    private(set) var total = 0.0
    private(set) var longest = 0.0
    private var since: ContinuousClock.Instant?

    init() {
        let observer = CFRunLoopObserverCreateWithHandler(nil, CFRunLoopActivity.allActivities.rawValue, true, 0) {
            [weak self] _, activity in
            MainActor.assumeIsolated { self?.observe(activity) }
        }
        CFRunLoopAddObserver(CFRunLoopGetMain(), observer, .commonModes)
    }

    func reset() {
        total = 0
        longest = 0
        since = nil
    }

    private func observe(_ activity: CFRunLoopActivity) {
        if let since {
            let busy = milliseconds(since: since)
            total += busy
            longest = max(longest, busy)
        }
        since = activity == .beforeWaiting || activity == .exit ? nil : .now
    }
}

struct Footprint {
    let current: Double
    let peak: Double

    static func current() throws -> Footprint {
        var info = task_vm_info_data_t()
        var count = mach_msg_type_number_t(MemoryLayout<task_vm_info_data_t>.size / MemoryLayout<natural_t>.size)
        let result = withUnsafeMutablePointer(to: &info) { pointer in
            pointer.withMemoryRebound(to: integer_t.self, capacity: Int(count)) {
                task_info(mach_task_self_, task_flavor_t(TASK_VM_INFO), $0, &count)
            }
        }
        guard result == KERN_SUCCESS else { throw DemoError(message: "could not read the memory footprint") }
        let megabyte = 1_048_576.0
        return Footprint(current: Double(info.phys_footprint) / megabyte,
                         peak: Double(info.ledger_phys_footprint_peak) / megabyte)
    }
}
