import SwiftUI

/// Presentation overrides the views read. Only Simulator screenshot fixtures
/// change them from their defaults.
struct SimulatorCaptureFlags: Equatable, Sendable {
    var presentLargeMessage = false
    var presentQRScanner = false
    var presentSessionSheet = false
    var presentUnpairConfirmation = false
    var selectedTab: ShellTab = .chat
    var colorScheme: ColorScheme?
}

private struct SimulatorCaptureFlagsKey: EnvironmentKey {
    static let defaultValue = SimulatorCaptureFlags()
}

extension EnvironmentValues {
    var simulatorCaptureFlags: SimulatorCaptureFlags {
        get { self[SimulatorCaptureFlagsKey.self] }
        set { self[SimulatorCaptureFlagsKey.self] = newValue }
    }
}
