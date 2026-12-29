import Combine
import Foundation
import Observation

/// The conversations of the runs whose panes show one, keyed by run id, and
/// which of them are on screen. Only watched runs are subscribed.
@MainActor
@Observable
final class WorkerConversationStore {
    /// Conversations kept after their panes go away. Those holding unsent
    /// input are kept beyond it.
    static let retainedModelLimit = 24

    /// Runs the engine has said are shown as a conversation. Kept after the
    /// run's live state is released, so a finished pane keeps its view.
    private(set) var conversationRuns: Set<String> = []
    /// Mirrors `coordinator_chat_agent_status_clock` for the panes' subagent
    /// rows. Observed, so an open pane follows a toggle.
    var usesAgentStatusClock = true

    @ObservationIgnored var transport = WorkerConversationTransport()
    @ObservationIgnored private var models: [String: WorkerConversationModel] = [:]
    /// Least recently watched first.
    @ObservationIgnored private var recency: [String] = []
    @ObservationIgnored private var watchedByOwner: [UUID: String] = [:]
    @ObservationIgnored private var liveStatesObservation: AnyCancellable?

    static func topic(_ runId: String) -> String { "worker_conversation.\(runId)" }

    private var watchedRuns: Set<String> { Set(watchedByOwner.values) }

    func model(runId: String) -> WorkerConversationModel {
        if let model = models[runId] { return model }
        let model = WorkerConversationModel(runId: runId, transport: transport)
        models[runId] = model
        return model
    }

    /// `owner` now shows `runId`, or nothing. The first watcher of a run
    /// subscribes and then asks for its history; the last one unsubscribes.
    func watch(_ runId: String?, owner: UUID) {
        let previous = watchedByOwner[owner]
        guard previous != runId else { return }
        watchedByOwner[owner] = runId
        if let previous, !watchedRuns.contains(previous) {
            transport.unsubscribe([Self.topic(previous)])
        }
        guard let runId else { return }
        recency.removeAll { $0 == runId }
        recency.append(runId)
        if watchedByOwner.filter({ $0.value == runId }).count == 1 {
            open(runId)
        }
        evict()
    }

    func reload(runId: String) {
        open(runId)
    }

    /// Subscribe before asking: history is not replayed on subscribe, so this
    /// order leaves no gap between the page and the pushes.
    private func open(_ runId: String) {
        transport.subscribe([Self.topic(runId)])
        model(runId: runId).load()
    }

    private func evict() {
        let watched = watchedRuns
        var excess = models.count - Self.retainedModelLimit
        for runId in recency where excess > 0 && !watched.contains(runId) && models[runId]?.holdsUnsentInput != true {
            models[runId] = nil
            recency.removeAll { $0 == runId }
            excess -= 1
        }
    }

    // MARK: - Which runs are conversations

    func observe(_ liveStates: LiveWorkerStateStore) {
        liveStatesObservation = liveStates.$byRunID.sink { [weak self] byRunID in
            self?.note(byRunID)
        }
    }

    func note(_ byRunID: [String: WorkerLiveState]) {
        var runs = conversationRuns
        for (runId, live) in byRunID {
            if live.conversationFeed {
                runs.insert(runId)
            } else {
                runs.remove(runId)
            }
        }
        if runs != conversationRuns { conversationRuns = runs }
    }

    /// Whether a run's pane shows its conversation: the engine's live word
    /// while the run has live state, and the last word once it does not.
    func isConversationRun(_ runId: String, live: WorkerSlotLiveSlice?) -> Bool {
        live?.conversationFeed ?? conversationRuns.contains(runId)
    }

    // MARK: - Engine

    func handle(_ event: WorkerConversationEvent) {
        switch event {
        case let .page(runId, snapshot, requestId):
            models[runId]?.receivePage(snapshot, requestId: requestId)
        case let .update(runId, snapshot):
            models[runId]?.receiveUpdate(snapshot)
        case let .probe(runId, outcome, requestId):
            models[runId]?.receiveProbe(outcome, requestId: requestId)
        case let .interrupted(runId):
            models[runId]?.receiveInterrupted()
        }
    }

    /// Route an engine error to the pane whose request it answers.
    func handleRequestError(_ message: String, requestId: String?) -> Bool {
        guard let requestId else { return false }
        return models.values.contains { $0.handleRequestError(message, requestId: requestId) }
    }

    func connectionLost() {
        let watched = watchedRuns
        for (runId, model) in models where watched.contains(runId) || model.holdsUnsentInput {
            model.connectionLost()
        }
    }

    /// A new session is registered: it has no subscriptions, and conversations
    /// held for unwatched runs may be behind. Those are dropped unless they
    /// hold unsent input; watching one again reloads it.
    func connectionRestored() {
        let watched = watchedRuns
        models = models.filter { watched.contains($0.key) || $0.value.holdsUnsentInput }
        recency.removeAll { models[$0] == nil }
        for runId in watched.sorted() { open(runId) }
    }
}
