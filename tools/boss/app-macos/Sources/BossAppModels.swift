import Combine

/// Own the shared models for the app's lifetime without forwarding their data
/// changes to the Scene graph. Each consuming view observes the model it needs.
/// Observing ChatViewModel directly in App invalidates every window's scene on
/// board events, including windows that do not display the changed card.
@MainActor
final class BossAppModels: ObservableObject {
    let chat: ChatViewModel

    init(chat: ChatViewModel) {
        self.chat = chat
    }

    convenience init() {
        let planModel: BossCapturePlan.AppModel?
        if let path = BossCaptureArgs.shared.capturePlan {
            do {
                planModel = try BossCapturePlan.load(path: path).appModel
            } catch {
                BossWindowCapture.failWithInvalidArguments([String(describing: error)])
            }
        } else {
            planModel = nil
        }
        if planModel == .coordinatorChatLive || BossCoordinatorChatLiveCapture.enabled {
            self.init(chat: BossCoordinatorChatLiveCapture.model)
        } else if planModel == .tooltipChurn || BossTooltipCapture.enabled {
            self.init(chat: BossTooltipCapture.model)
        } else if planModel == .metrics || BossMetricsCapture.enabled {
            self.init(chat: BossMetricsCapture.model)
        } else if planModel == .tokenUsage || TokenUsageCapture.enabled {
            self.init(chat: TokenUsageCapture.model)
        } else if BossRevealCapture.state == "idle-performance" {
            let model = ChatViewModel(paths: BossEnginePaths.production())
            model.engine.simulateConnectedForTesting = true
            self.init(chat: model)
        } else {
            self.init(chat: ChatViewModel(paths: BossEnginePaths.production()))
        }
    }
}
