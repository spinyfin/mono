import BossClientProtocol
import Foundation
import Observation

/// Coordinates `GetWorkItem` loads and live owner-question refreshes for
/// `WorkItemDetailSheet`.
///
/// Guarantees:
/// - A change that arrives while a load or refresh is in flight sets a dirty
///   flag and triggers another fetch once the active fetch finishes.
/// - Results from an older fetch never overwrite state from a newer one.
/// - When a live, caught-up navigator stream drops a previously observed id,
///   that question is hidden as open and moved to the resolved notice even if
///   the detail fetch fails. Uncaught-up replacement streams never clear open
///   questions.
/// - Only a fetch issued after a question was resolved can reopen it, so a
///   response requested earlier cannot undo a live resolution.
@MainActor
@Observable
final class WorkItemDetailOwnerQuestionsModel {
    private(set) var workItem: Boss_Client_V1_WorkItem?
    private(set) var isLoading = true
    private(set) var errorMessage: String?
    private(set) var seenQuestions: [String: String] = [:]
    /// `resolvedAt` is the newest fetch generation issued when the question
    /// was resolved; only later fetches may reopen it.
    private(set) var resolvedQuestions: [(id: String, title: String, resolvedAt: UInt64)] = []

    @ObservationIgnored private let fetchWorkItem: @Sendable () async throws -> Boss_Client_V1_WorkItem
    @ObservationIgnored private let liveSummaries: @MainActor () -> [Boss_Client_V1_OwnerQuestionSummary]
    @ObservationIgnored private let isStreamLiveAndCaughtUp: @MainActor () -> Bool
    @ObservationIgnored private let isOwnerQuestionsEnabled: @MainActor () -> Bool

    @ObservationIgnored private var nextGeneration: UInt64 = 0
    @ObservationIgnored private var appliedGeneration: UInt64 = 0
    @ObservationIgnored private var inFlightFetch = false
    @ObservationIgnored private var refreshRequestedWhileInFlight = false
    @ObservationIgnored private var refreshTask: Task<Void, Never>?

    convenience init(board: WorkBoardViewModel, rootID: String) {
        self.init(
            fetchWorkItem: { try await board.loadWorkItem(workItemID: rootID) },
            liveSummaries: { board.liveOwnerQuestions(rootID: rootID) },
            isStreamLiveAndCaughtUp: { board.isStreamLiveAndCaughtUp },
            isOwnerQuestionsEnabled: { board.hasOwnerQuestions }
        )
    }

    init(
        fetchWorkItem: @escaping @Sendable () async throws -> Boss_Client_V1_WorkItem,
        liveSummaries: @escaping @MainActor () -> [Boss_Client_V1_OwnerQuestionSummary],
        isStreamLiveAndCaughtUp: @escaping @MainActor () -> Bool,
        isOwnerQuestionsEnabled: @escaping @MainActor () -> Bool
    ) {
        self.fetchWorkItem = fetchWorkItem
        self.liveSummaries = liveSummaries
        self.isStreamLiveAndCaughtUp = isStreamLiveAndCaughtUp
        self.isOwnerQuestionsEnabled = isOwnerQuestionsEnabled
    }

    /// `retained` questions stay on screen even once resolved or missing from
    /// the latest fetch, and are left out of the resolved notice.
    func displayedOwnerQuestions(
        capabilityConfirmed: Bool,
        retaining retained: [Boss_Client_V1_OwnerQuestion] = []
    ) -> [Boss_Client_V1_OwnerQuestion] {
        guard capabilityConfirmed && isOwnerQuestionsEnabled() else { return [] }
        let current = workItem?.ownerQuestions ?? []
        let retainedIDs = Set(retained.map(\.questionID))
        let hiddenIDs = Set(resolvedQuestions.map(\.id)).subtracting(retainedIDs)
        let currentIDs = Set(current.map(\.questionID))
        return current.filter { !hiddenIDs.contains($0.questionID) }
            + retained.filter { !currentIDs.contains($0.questionID) }
    }

    func displayedResolvedTitles(
        capabilityConfirmed: Bool,
        retaining retained: [Boss_Client_V1_OwnerQuestion] = []
    ) -> [String] {
        guard capabilityConfirmed && isOwnerQuestionsEnabled() else { return [] }
        let retainedIDs = Set(retained.map(\.questionID))
        return resolvedQuestions.filter { !retainedIDs.contains($0.id) }.map(\.title)
    }

    func clearOwnerQuestionsState() {
        seenQuestions = [:]
        resolvedQuestions = []
    }

    /// Reconciles `seenQuestions` / `resolvedQuestions` against the current
    /// live stream summaries when the stream is caught up.
    func reconcileWithLiveStream() {
        guard isOwnerQuestionsEnabled() else {
            clearOwnerQuestionsState()
            return
        }
        guard isStreamLiveAndCaughtUp() else { return }
        let live = liveSummaries()
        let liveIDs = Set(live.map(\.questionID))
        var stillSeen: [String: String] = [:]
        for (id, title) in seenQuestions {
            if liveIDs.contains(id) {
                stillSeen[id] = title
            } else {
                appendResolved(id: id, title: title)
            }
        }
        for summary in live {
            stillSeen[summary.questionID] = summary.text
            resolvedQuestions.removeAll { $0.id == summary.questionID }
        }
        seenQuestions = stillSeen
    }

    /// Runs the initial or retried `GetWorkItem` fetch, ordering it with any
    /// concurrent refresh so an older result can never overwrite a newer one.
    @discardableResult
    func load() async -> Boss_Client_V1_WorkItem? {
        isLoading = true
        errorMessage = nil
        // Record what is open now, so a resolution during the fetch is noticed.
        reconcileWithLiveStream()
        inFlightFetch = true
        let generation = issueGeneration()
        var loadedItem: Boss_Client_V1_WorkItem?
        do {
            let fetched = try await fetchWorkItem()
            if generation > appliedGeneration {
                appliedGeneration = generation
                workItem = fetched
                reconcileWithFetched(fetched.ownerQuestions, generation: generation)
                loadedItem = fetched
            }
        } catch {
            if generation >= appliedGeneration {
                errorMessage = WorkPresentation.describe(error)
            }
            reconcileWithLiveStream()
        }
        inFlightFetch = false
        isLoading = false
        if refreshRequestedWhileInFlight && isOwnerQuestionsEnabled() {
            refreshRequestedWhileInFlight = false
            await runRefreshLoop()
        }
        return loadedItem
    }

    /// Handles a live `ownerQuestionsSignature` update. Applies resolved state
    /// from the caught-up stream immediately and fetches full details, or
    /// queues a follow-up fetch if one is already running.
    func observeOwnerQuestionsUpdate() {
        reconcileWithLiveStream()
        guard isOwnerQuestionsEnabled() else { return }
        if inFlightFetch {
            refreshRequestedWhileInFlight = true
            return
        }
        if refreshTask == nil {
            refreshTask = Task { [weak self] in
                guard let self else { return }
                await self.runRefreshLoop()
                self.refreshTask = nil
            }
        }
    }

    /// Awaits any in-flight refresh queued by `observeOwnerQuestionsUpdate()`.
    func waitForPendingRefresh() async {
        await refreshTask?.value
    }

    /// Cancels an outstanding background refresh when the sheet disappears.
    func cancel() {
        refreshTask?.cancel()
        refreshTask = nil
        refreshRequestedWhileInFlight = false
    }

    /// Direct hook for tests verifying stale-response discarding across
    /// overlapping calls.
    func performRefreshNow() async {
        reconcileWithLiveStream()
        guard isOwnerQuestionsEnabled() else { return }
        if inFlightFetch {
            refreshRequestedWhileInFlight = true
            return
        }
        await runRefreshLoop()
    }

    private func runRefreshLoop() async {
        while !Task.isCancelled && isOwnerQuestionsEnabled() {
            inFlightFetch = true
            let generation = issueGeneration()
            do {
                let fetched = try await fetchWorkItem()
                if generation > appliedGeneration {
                    appliedGeneration = generation
                    workItem = fetched
                    reconcileWithFetched(fetched.ownerQuestions, generation: generation)
                }
            } catch {
                reconcileWithLiveStream()
            }
            inFlightFetch = false
            if refreshRequestedWhileInFlight && isOwnerQuestionsEnabled() {
                refreshRequestedWhileInFlight = false
                continue
            }
            break
        }
    }

    private func issueGeneration() -> UInt64 {
        nextGeneration += 1
        return nextGeneration
    }

    private func reconcileWithFetched(_ current: [Boss_Client_V1_OwnerQuestion], generation: UInt64) {
        guard isOwnerQuestionsEnabled() else {
            clearOwnerQuestionsState()
            return
        }
        // Fetches may lead or lag the stream. Only a live-stream transition
        // can resolve a question; fetched-only ids never enter seenQuestions.
        // A fetch can also re-raise an id before its next stream delta, but
        // only if it was issued after the id was resolved.
        for question in current {
            resolvedQuestions.removeAll { $0.id == question.questionID && generation > $0.resolvedAt }
        }
        reconcileWithLiveStream()
    }

    private func appendResolved(id: String, title: String) {
        if !resolvedQuestions.contains(where: { $0.id == id }) {
            resolvedQuestions.append((id: id, title: title, resolvedAt: nextGeneration))
        }
    }
}
