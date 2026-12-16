import SwiftUI
#if canImport(Boss)
import Boss
#endif

/// Entry point for the full `Boss.app` bundle and SwiftPM executable.
///
/// Kept separate from `BossMacApp.swift` so Bazel can compile `boss_mac_app_lib`
/// once without a `_main` symbol and link it into both `Boss.app` and the
/// headless `component_capture` CLI harness.
@main
private enum BossAppMain {
    @MainActor
    static func main() {
        BossAppEntry.run()
    }
}
