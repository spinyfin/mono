import Combine

/// The slice of `ChatViewModel` the Token Usage window renders. The window
/// observes this instead of the whole model, so publishes about the board,
/// workers or chat do not re-evaluate its body. Values are still read from
/// `model`; this object only decides when the window is invalidated.
@MainActor
final class TokenUsageWindowStore: ObservableObject {
    let model: ChatViewModel
    private var subscriptions: Set<AnyCancellable> = []
    private var isVisible = true
    private var pending = false

    init(model: ChatViewModel) {
        self.model = model
        // Every model property the window reads must be listed here, or the
        // window will not redraw when it changes.
        observe(model.$isConnected)
        observe(model.$tokenUsage)
        observe(model.$tokenUsageSeries)
        observe(model.$tokenUsageStageBreakdown)
        observe(model.$experimentUsage)
        observe(model.$experimentOutcomes)
        observe(model.$experimentRegistry)
        observe(model.$solComparison)
        observe(model.$products)
        observe(model.$reviewYield)
        observe(model.$findingRejections)
        observe(model.$topRuns)
        observe(model.$tokenUsageFocus)
        observe(model.$routeDecisions)
        observe(model.$routerState)
    }

    private func observe<Value: Equatable>(_ publisher: Published<Value>.Publisher) {
        publisher
            .removeDuplicates()
            .dropFirst()
            .sink { [weak self] _ in self?.changed() }
            .store(in: &subscriptions)
    }

    private func changed() {
        if isVisible {
            objectWillChange.send()
        } else {
            pending = true
        }
    }

    func setWindowVisible(_ visible: Bool) {
        guard visible != isVisible else { return }
        isVisible = visible
        guard visible else { return }
        let deliver = pending
        pending = false
        if deliver { objectWillChange.send() }
    }
}
