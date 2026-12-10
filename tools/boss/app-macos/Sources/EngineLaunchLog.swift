import Foundation

/// Keep the prior engine's stderr (including Rust's panic hook) across launch.
enum EngineLaunchLog {
    static func preservePrevious(at current: URL) throws {
        let files = FileManager.default
        guard files.fileExists(atPath: current.path) else { return }
        let previous = current.appendingPathExtension("previous")
        if files.fileExists(atPath: previous.path) {
            try files.removeItem(at: previous)
        }
        // Move before the launch shell opens stderr.
        try files.moveItem(at: current, to: previous)
    }

    /// Rotate the log without ever blocking an engine launch: losing one
    /// diagnostics file costs far less than an engine outage, so a failure is
    /// reported and the launch proceeds (the new launch then truncates it).
    static func preservePreviousOrReport(at current: URL, report: (String) -> Void) {
        do {
            try preservePrevious(at: current)
        } catch {
            report("[engine launch] could not preserve previous \(current.lastPathComponent): \(error.localizedDescription); launching anyway")
        }
    }
}
