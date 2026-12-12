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
        if BossCoordinatorChatLiveCapture.enabled {
            self.init(chat: BossCoordinatorChatLiveCapture.model)
        } else if BossTooltipCapture.enabled {
            self.init(chat: BossTooltipCapture.model)
        } else if BossMetricsCapture.enabled {
            self.init(chat: BossMetricsCapture.model)
        } else if TokenUsageCapture.enabled {
            self.init(chat: TokenUsageCapture.model)
        } else {
            self.init(chat: ChatViewModel(paths: BossEnginePaths.production()))
        }
    }
}
