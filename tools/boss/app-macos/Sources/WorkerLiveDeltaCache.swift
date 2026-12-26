import Foundation

/// Owned by the serial decode queue, like ParsedWorkTreeDeltaCache. Only changed
/// workers are decoded; the view model keeps its existing deduplicated apply path.
struct WorkerLiveDeltaCache {
    private var sequence: UInt64?
    private var states: [String: WorkerLiveState] = [:]
    private var sections: [String: DoingSection] = [:]
    private var dispatch: [String: QueuedDispatch] = [:]
    private var resyncPending = false
    private var connectionGeneration: Int?

    mutating func startConnection(_ generation: Int) {
        guard connectionGeneration != generation else { return }
        self = WorkerLiveDeltaCache()
        connectionGeneration = generation
    }

    mutating func snapshot(
        sequence: UInt64?, states: [WorkerLiveState],
        sections: [String: DoingSection], dispatch: [String: QueuedDispatch]
    ) {
        self.sequence = sequence
        self.states = Dictionary(uniqueKeysWithValues: states.map { ($0.runId, $0) })
        self.sections = sections
        self.dispatch = dispatch
        resyncPending = false
    }

    mutating func requestResync() -> Bool {
        sequence = nil
        guard !resyncPending else { return false }
        resyncPending = true
        return true
    }

    mutating func apply(_ update: [String: Any], parse: ([String: Any]) -> WorkerLiveState?) -> EngineEvent? {
        guard let base = update["base_sequence"] as? UInt64, sequence == base,
              let nextSequence = update["sequence"] as? UInt64, nextSequence == base + 1,
              let raw = update["upserts"] as? [[String: Any]],
              let removals = update["removals"] as? [String] else { return nil }
        let upserts = raw.compactMap(parse)
        guard upserts.count == raw.count, WorkerLiveState.hasUniqueIds(upserts),
              Set(removals).count == removals.count,
              Set(removals).isDisjoint(with: upserts.map(\.runId)) else { return nil }
        var next = states
        for id in removals { next.removeValue(forKey: id) }
        for state in upserts { next[state.runId] = state }
        let values = Array(next.values)
        guard WorkerLiveState.hasUniqueIds(values) else { return nil }
        var nextSections = sections
        var nextDispatch = dispatch
        if let value = update["doing_sections"] {
            guard let raw = value as? [String: String] else { return nil }
            nextSections = raw.compactMapValues(DoingSection.init(rawValue:))
            guard nextSections.count == raw.count else { return nil }
        }
        if let value = update["queued_dispatch"] {
            guard let raw = value as? [String: [String: Any]] else { return nil }
            nextDispatch = raw.compactMapValues(QueuedDispatch.init(payload:))
            guard nextDispatch.count == raw.count else { return nil }
        }
        states = next
        sections = nextSections
        dispatch = nextDispatch
        sequence = nextSequence
        return .workerLiveStatesList(states: values, doingSections: sections, queuedDispatch: dispatch, requestID: nil)
    }
}
