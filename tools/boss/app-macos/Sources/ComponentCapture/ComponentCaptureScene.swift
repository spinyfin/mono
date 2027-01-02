import AppKit
import SwiftUI

/// Appearance for a component capture entry.
enum ComponentCaptureAppearance: String, CaseIterable, Equatable, Sendable {
    case light
    case dark

    var nsAppearanceName: NSAppearance.Name {
        switch self {
        case .light: return .aqua
        case .dark: return .darkAqua
        }
    }

    var colorScheme: ColorScheme {
        switch self {
        case .light: return .light
        case .dark: return .dark
        }
    }

    static func parse(_ raw: String) -> ComponentCaptureAppearance? {
        switch raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() {
        case "light": return .light
        case "dark": return .dark
        default: return nil
        }
    }
}

/// Inputs passed to a registered component scene when building its SwiftUI view.
@MainActor
struct ComponentCaptureContext {
    let state: String?
    let fixtureFile: String?
    let arguments: [String]
    let size: CGSize
    let appearance: ComponentCaptureAppearance
    /// Names the step a `prepareCapture` hook has reached, for timeouts.
    var noteProgress: @MainActor (String) -> Void = { _ in }

    /// Construct a disconnected `ChatViewModel` backed by non-production
    /// placeholder paths so component fixtures never touch live sockets,
    /// production state, or XCTest production-path guards.
    ///
    /// Each model also gets its own `UserDefaults` suite. Scene builders
    /// call `selectWorkProduct` / `setWorkViewMode`, which persist board
    /// keys; writing those into the process `BossDefaults.store` would
    /// leave later XCTest cases in Navigator mode, where kanban
    /// `WorkCardRenderState` treats the row as hidden and stops
    /// refreshing.
    static func makeDisconnectedModel() -> ChatViewModel {
        let root = "/tmp/boss-component-capture-\(UUID().uuidString)"
        let paths = BossEnginePaths.forTest(
            socketPath: "\(root).sock",
            pidPath: "\(root).pid",
            controlTokenPath: "\(root).token"
        )
        let defaults = UserDefaults(suiteName: "dev.spinyfin.bossmacapp.component-capture.\(UUID().uuidString)")!
        let model = ChatViewModel(paths: paths, defaults: defaults, startupEnabled: false)
        model.engine.onEvent = nil
        return model
    }
}

/// A real SwiftUI component or view wired into the headless component-capture
/// harness (`//tools/boss/app-macos:component_capture`).
@MainActor
struct ComponentCaptureScene {
    let name: String
    let summary: String
    let defaultSize: CGSize
    let states: [String]
    /// Other spellings accepted for those states, not shown by `--list`.
    var stateAliases: [String] = []
    /// Native window fixtures for components that depend on window chrome.
    var makeWindow: (@MainActor (ComponentCaptureContext) -> NSWindow)? = nil
    /// Drive dynamic fixtures after initial layout, immediately before capture.
    /// Unlike the ordinary settle phase, this can preserve a transient state.
    var prepareCapture: (@MainActor (NSView, ComponentCaptureContext) throws -> Void)? = nil
    let makeView: @MainActor (ComponentCaptureContext) throws -> AnyView

    func supports(state: String) -> Bool {
        states.contains(state) || stateAliases.contains(state)
    }
}

/// Registry of components available to `//tools/boss/app-macos:component_capture`.
///
/// Add a new scene for a UI change by creating a `<Feature>ComponentScene.swift`
/// under `Sources/ComponentCapture/` and listing it in `scenes` below.
@MainActor
enum ComponentCaptureRegistry {
    static let scenes: [ComponentCaptureScene] = [
        PanelLayoutComponentScene.scene,
        CompositorStatusComponentScene.scene,
        CompositorControlsComponentScene.scene,
        CoordinatorDriverComponentScene.scene,
        CoordinatorStatusSummaryComponentScene.scene,
        PRDiffComponentScene.scene,
        SyntaxContextComponentScene.scene,
        WorkNoticeComponentScene.scene,
        MergeRequestErrorComponentScene.scene,
        RevealComponentScene.scene,
        EngineMergeComponentScene.scene,
        ReviewGuideHeaderComponentScene.scene,
        PlanReviewLimitComponentScene.scene,
        DesignReaderComponentScene.scene,
        CommentPanelComponentScene.scene,
        DesignPlanReviewComponentScene.scene,
        WorkHistoryComponentScene.scene,
        WorkItemRouteComponentScene.scene,
        ActivityFeedComponentScene.scene,
        DiagnosticsComponentScene.scene,
        WindowMenuComponentScene.scene,
        DoneHistoryComponentScene.scene,
        CIContinuationComponentScene.scene,
        FriendlyDatesComponentScene.scene,
        ParkUntilComponentScene.scene,
        FindingDecisionComponentScene.scene,
        ConditionsComponentScene.scene,
        EngineHealthBannerComponentScene.scene,
        CriticalPriorityComponentScene.scene,
        GatekeeperPriorityUpdateComponentScene.scene,
        DriverQuotaComponentScene.scene,
        TokenUsageWasteComponentScene.scene,
        TokenUsageRoutingComponentScene.scene,
        TokenUsageCapacityComponentScene.scene,
        TokenUsageByStageComponentScene.scene,
        TokenUsageOverTimeComponentScene.scene,
        TokenUsageTopRunsComponentScene.scene,
        ExperimentReadoutComponentScene.scene,
        ExperimentVerdictComponentScene.scene,
        CoordinatorChatComposerComponentScene.scene,
        CoordinatorChatWithdrawalComponentScene.scene,
        CoordinatorChatSteeringComponentScene.scene,
        DeclaredIncompleteComponentScene.scene,
        ForwardedDecisionComponentScene.scene,
        CrossProductDependencyComponentScene.scene,
        WorkOriginComponentScene.scene,
        WorkBoardCardComponentScene.scene,
        WorkCardMergeStatusComponentScene.scene,
        RunningRepairCardsComponentScene.scene,
        WaitBlockerComponentScene.scene,
        CiRepairStatusComponentScene.scene,
        ReviewColumnFindingsComponentScene.scene,
        FlagCleanupComponentScene.scene,
        CoordinatorChatSelectionQuoteComponentScene.scene,
        TokenUsageComponentScene.scene,
        TokenUsageBreakdownComponentScene.scene,
        TokenUsageKiroDerivedComponentScene.scene,
        OperatorQuestionKindsComponentScene.scene,
        HumanGateQuestionComponentScene.scene,
        CoordinatorChatGrowingRowsComponentScene.scene,
        CoordinatorChatHistoricalTailComponentScene.scene,
        CoordinatorChatBottomVisibilityComponentScene.scene,
        CoordinatorChatAutomaticMessagesComponentScene.scene,
        NavigatorBriefComponentScene.scene,
        NavigatorDescriptionDatesComponentScene.scene,
        NavigatorSidebarComponentScene.scene,
        HumanTasksNeedsAttentionComponentScene.scene,
        WorkSwitcherChromeComponentScene.scene,
        BedrockConcurrencyComponentScene.scene,
        DriverTrafficLevelsComponentScene.scene,
        OpenRouterSettingsComponentScene.scene,
        CoordinatorAgentModesComponentScene.scene,
        CoordinatorThreadNoticeComponentScene.scene,
        CoordinatorThreadsPaneComponentScene.scene,
        CoordinatorChatThreadFilterComponentScene.scene,
        CoordinatorIntSettingsComponentScene.scene,
        WorkerConversationComponentScene.scene,
        WorkerActivityComponentScene.scene,
        WorkerPaneHeaderComponentScene.scene,
        ToolRunComponentScene.scene,
        TaskChecklistComponentScene.scene,
    ]

    static func scene(named name: String) -> ComponentCaptureScene? {
        scenes.first { $0.name == name }
    }

    static func listDescription() -> String {
        scenes.map { scene in
            let stateList = scene.states.isEmpty ? "(default)" : scene.states.joined(separator: ", ")
            let w = Int(scene.defaultSize.width)
            let h = Int(scene.defaultSize.height)
            return "  \(scene.name) (\(w)x\(h)) — \(scene.summary)\n    states: \(stateList)"
        }.joined(separator: "\n")
    }
}
