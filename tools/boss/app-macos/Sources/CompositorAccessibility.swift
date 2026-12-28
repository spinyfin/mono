import SwiftUI

extension EnvironmentValues {
    /// Carries Reduce Motion across independent hosting graphs and lets headless
    /// fixtures exercise it without changing the user's system preference.
    @Entry var compositorReduceMotion = false
}
