import SwiftUI

enum CaptureScrollPosition: Equatable, Sendable {
    case middle
    case end
    case screenshots
    case planChoices
    case planPassages
    case planFindings
}

/// Presentation overrides the views read. Only Simulator screenshot fixtures
/// change them from their defaults.
struct SimulatorCaptureFlags: Equatable, Sendable {
    var chatTaskReference: String?
    var presentLargeMessage = false
    var presentQRScanner = false
    var presentSessionSheet = false
    var presentUnpairConfirmation = false
    var presentMergeConfirmation = false
    var presentBackgroundAgentsSheet = false
    var expandedAgentSessionIDs: Set<String> = []
    var triggerMergeSubmission = false
    var presentAnswerConfirmation = false
    var triggerAnswerSubmission = false
    var answerCapturePhase: AnswerOwnerQuestionController.Phase?
    var perItemComplete = false
    var expandPlanPassages = false
    var initialScrollPosition: CaptureScrollPosition?
    var presentScreenshotViewer = false
    var scrollScreenshots = false
    var selectedTab: ShellTab = .chat
    var colorScheme: ColorScheme?
    var dynamicTypeSize: DynamicTypeSize?
    /// When set, the work-item detail sheet opens on this root id.
    var presentWorkItemRootID: String?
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

extension View {
    @ViewBuilder
    func captureDynamicType(_ size: DynamicTypeSize?) -> some View {
        if let size {
            self.dynamicTypeSize(size)
        } else {
            self
        }
    }
}
