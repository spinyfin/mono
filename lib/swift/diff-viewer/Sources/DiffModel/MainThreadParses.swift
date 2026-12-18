import Foundation

/// Counts patch sections parsed on the main thread, so tests can check that
/// showing and browsing a diff parses nothing there.
package enum MainThreadParses {
    @MainActor package private(set) static var count = 0

    static func record() {
        guard Thread.isMainThread else { return }
        MainActor.assumeIsolated { count += 1 }
    }
}
