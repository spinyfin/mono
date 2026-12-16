import Foundation

/// Isolation-aware `UserDefaults` for the macOS app.
///
/// Production uses `UserDefaults.standard` (bundle id
/// `dev.spinyfin.bossmacapp`). An isolated capture instance
/// (`BossEnginePaths.isIsolatedInstance`) uses a dedicated suite so
/// window frames, filters, and panel widths do not bleed into the
/// operator's live app. XCTest processes each use a unique suite so
/// persisted fixture values cannot leak between shards or repeated runs.
///
/// `@AppStorage` call sites pass `store: BossDefaults.store`. Direct
/// `UserDefaults` readers/writers use the same accessor.
enum BossDefaults {
    /// Suite name for isolated / agent-capture instances. Same bundle id
    /// as production (TCC identity stays put); only the defaults domain
    /// is split.
    static let captureSuiteName = "dev.spinyfin.bossmacapp.capture"

    /// Defaults store for the current process. Resolved once from the
    /// isolation signal so every call site shares the same suite.
    ///
    /// `nonisolated(unsafe)`: `UserDefaults` is not `Sendable`, but the
    /// process-wide suite is fixed at first access from the isolation
    /// signal (env var, immutable for the process lifetime) and is the
    /// same pattern AppKit itself uses for `.standard`.
    nonisolated(unsafe) static let store: UserDefaults = {
        // Preferences are served outside the test sandbox by cfprefsd. A
        // unique suite keeps shards and repeated runs out of each other’s
        // fixed board keys, even when their HOME directories differ.
        if BossEnginePaths.isRunningInTestContext {
            return UserDefaults(suiteName: "dev.spinyfin.bossmacapp.tests.\(UUID().uuidString)")!
        }
        if let suite = ProcessInfo.processInfo.environment["BOSS_COMPONENT_CAPTURE_DEFAULTS_SUITE"],
           !suite.isEmpty
        {
            return UserDefaults(suiteName: suite) ?? .standard
        }
        if BossEnginePaths.isIsolatedInstance {
            return UserDefaults(suiteName: captureSuiteName) ?? .standard
        }
        return .standard
    }()
}
