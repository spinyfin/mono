import BossClientKit
import BossClientProtocol
import Foundation
import GRPCCore
import Observation

/// State and actions for the In Progress, Review and Merging tabs.
///
/// Follows one product's `BoardService.WatchNavigator` stream across `working`
/// and `ready`, and adds `needsAttention` only after Handshake advertises
/// `owner-questions/1` (resubscribing whenever that capability changes).
@MainActor
@Observable
final class WorkBoardViewModel {
    private(set) var selectedProductID: String?
    private(set) var store: NavigatorStreamStore?
    private var mergeCapability = false
    private(set) var ownerQuestionsCapability = false
    private var answerOwnerQuestionsCapability = false
    private var subscribedWithOwnerQuestions = false
    private(set) var products: [Boss_Client_V1_ProductSummary] = []

    @ObservationIgnored private let transport: any BoardTransport
    @ObservationIgnored private let selectionStore: any ProductSelectionStore
    @ObservationIgnored private let screenshotCache: ScreenshotImageCache
    @ObservationIgnored private var preferredProductID: String?
    @ObservationIgnored private var streamTask: Task<Void, Never>?
    @ObservationIgnored private var capabilityTask: Task<Void, Never>?
    @ObservationIgnored private var isActive = false

    init(
        selectionStore: any ProductSelectionStore,
        transport: any BoardTransport,
        screenshotCache: ScreenshotImageCache = .shared
    ) {
        self.selectionStore = selectionStore
        self.transport = transport
        self.screenshotCache = screenshotCache
        preferredProductID = selectionStore.load()
    }

    /// Working cards without an open question or active merge, preserving engine sort order.
    var workingCards: [Boss_Client_V1_NavigatorCard] {
        cards(in: .inProgress)
    }

    /// Tasks needing the owner's attention: open questions first (oldest
    /// question first, then id), then ready human-driven tasks, then waiting
    /// human-driven tasks, ordered by engine `sort_key`. Always empty when
    /// `owner-questions/1` is disabled or absent.
    var needsAttentionCards: [Boss_Client_V1_NavigatorCard] {
        guard ownerQuestionsCapability else { return [] }
        return sortedCards(
            (store?.projection.cards ?? []).filter {
                Self.hasOpenOwnerQuestion($0) || Self.isHumanTaskNeedsAttention($0)
            }
        )
    }

    /// Ready cards without an open question, human-driven task, or active merge,
    /// preserving engine sort order.
    var readyCards: [Boss_Client_V1_NavigatorCard] {
        sortedCards(
            (store?.projection.cards ?? []).filter {
                Self.tab(for: $0, ownerQuestionsEnabled: ownerQuestionsCapability) == .ready
                    && !(ownerQuestionsCapability
                        && (Self.hasOpenOwnerQuestion($0) || Self.isHumanTaskNeedsAttention($0)))
            }
        )
    }

    var mergingCards: [Boss_Client_V1_NavigatorCard] {
        cards(in: .merging)
    }

    var hasMergeStatus: Bool {
        let cards = store?.projection.cards ?? []
        return cards.isEmpty ? mergeCapability : cards.contains { $0.hasMerge }
    }

    var hasOwnerQuestions: Bool {
        ownerQuestionsCapability
    }

    /// Independent of `owner-questions/1`: questions stay visible when answering is off.
    var hasAnswerOwnerQuestions: Bool {
        answerOwnerQuestionsCapability
    }

    /// True only for cards carrying at least one real open owner question.
    /// Non-question `needsAttention` items (waiting input, parked, failed
    /// recoveries, exhausted CI, follow-up groups) stay excluded.
    static func hasOpenOwnerQuestion(_ card: Boss_Client_V1_NavigatorCard) -> Bool {
        card.section == .needsAttention && !card.ownerQuestions.isEmpty
    }

    /// True for unfinished, unparked human-driven tasks placed in Needs Attention
    /// by the engine.
    static func isHumanTaskNeedsAttention(_ card: Boss_Client_V1_NavigatorCard) -> Bool {
        card.section == .needsAttention && card.humanDriven
    }

    /// Open question or human-driven task wins over active merge; active merge
    /// wins over Working. Mirrors `engine/board-gesture/src/lib.rs` and
    /// `app-macos/Sources/Models.swift`.
    static func tab(
        for card: Boss_Client_V1_NavigatorCard,
        ownerQuestionsEnabled: Bool = true
    ) -> ShellTab? {
        if ownerQuestionsEnabled && (hasOpenOwnerQuestion(card) || isHumanTaskNeedsAttention(card)) {
            return .ready
        }
        if card.hasMerge {
            switch card.merge.state {
            case .requested, .waiting, .inQueue, .merged: return .merging
            default: break
            }
        }
        switch card.section {
        case .working: return .inProgress
        case .ready: return .ready
        case .needsAttention, .unspecified, .UNRECOGNIZED: return nil
        }
    }

    var status: StreamStatus {
        store?.status ?? .idle
    }

    /// Keeps the selected product valid against the latest `EngineStatus.products`.
    func syncProducts(_ next: [Boss_Client_V1_ProductSummary]) {
        products = next
        guard !next.isEmpty else {
            if selectedProductID != nil {
                selectedProductID = nil
                tearDownStore()
            }
            return
        }
        if let preferredProductID, next.contains(where: { $0.productID == preferredProductID }) {
            applySelection(preferredProductID)
        } else if let selectedProductID, next.contains(where: { $0.productID == selectedProductID }) {
            applySelection(selectedProductID)
        } else {
            applySelection(next[0].productID)
        }
    }

    /// Called by the picker only; automatic selection never changes the preference.
    func selectProduct(_ productID: String) {
        preferredProductID = productID
        selectionStore.save(productID)
        applySelection(productID)
    }

    private func applySelection(_ productID: String) {
        guard productID != selectedProductID || store == nil else { return }
        selectedProductID = productID
        if isActive {
            subscribe(to: productID)
        } else {
            tearDownStore()
        }
    }

    /// Starts following the selected product's Navigator stream. Nothing is
    /// dialed until a work tab appears.
    func activate() {
        guard !isActive else { return }
        isActive = true
        observeCapabilityUpdates()
        if let selectedProductID {
            subscribe(to: selectedProductID)
        }
    }

    /// Catches up from the cursor after foregrounding or a network path change,
    /// and re-checks capabilities so a restarted engine with changed flags
    /// resubscribes with the matching section list.
    func resume() {
        guard isActive else { return }
        observeCapabilityUpdates()
        guard let store else {
            if let selectedProductID { subscribe(to: selectedProductID) }
            return
        }
        Task {
            let changed = await refreshCapabilities()
            if changed || !isActive || self.store !== store { return }
            switch store.status {
            case .idle, .failed, .upgradeRequired:
                run(store)
            case .connecting, .live, .unauthorized:
                store.restart()
            }
        }
    }

    func stop() {
        isActive = false
        capabilityTask?.cancel()
        capabilityTask = nil
        tearDownStore()
    }

    /// Loads full read-only details for a work item from `BoardService.GetWorkItem`.
    func loadWorkItem(workItemID: String) async throws -> Boss_Client_V1_WorkItem {
        try await transport.getWorkItem(workItemID: workItemID)
    }

    /// Whether the current engine advertised `review-guide/1` in Handshake.
    func hasReviewGuideCapability() async -> Bool {
        await transport.hasCapability(BoardCapabilities.reviewGuide)
    }

    /// Loads a readable review-guide body via `GetReviewGuideStream`,
    /// falling back to unary `GetReviewGuide` on an older engine.
    /// Does not start generation.
    func loadReviewGuide(workItemID: String, onOpen: Bool) async throws -> Boss_Client_V1_GetReviewGuideResponse {
        try await transport.getReviewGuide(workItemID: workItemID, onOpen: onOpen)
    }

    /// Whether the current engine advertised `work-item-screenshots/1`.
    func hasWorkItemScreenshotsCapability() async -> Bool {
        await transport.hasCapability(BoardCapabilities.workItemScreenshots)
    }

    /// Lists screenshot metadata for a task's whole revision family.
    func loadWorkItemScreenshots(workItemID: String) async throws -> WorkScreenshotList {
        let response = try await transport.listWorkItemScreenshots(workItemID: workItemID)
        return WorkScreenshotList(
            rootID: response.rootID,
            currentRevisionSeq: response.hasCurrentRevisionSeq ? Int(response.currentRevisionSeq) : nil,
            screenshots: response.screenshots.map(WorkScreenshot.init)
        )
    }

    /// Lists screenshot metadata when both the engine capability and the
    /// work item's own availability flag allow it. Older engines therefore
    /// make no list call at all.
    func loadScreenshotsIfAvailable(
        workItemID: String,
        screenshotsAvailable: Bool,
        hasCapability: Bool
    ) async throws -> WorkScreenshotList? {
        guard WorkPresentation.screenshotLoadDecision(
            hasCapability: hasCapability,
            screenshotsAvailable: screenshotsAvailable
        ) == .load else {
            return nil
        }
        return try await loadWorkItemScreenshots(workItemID: workItemID)
    }

    /// Fetches one image, reusing the bounded session cache.
    /// Rejects results if the cache was invalidated (e.g. unpair) while in flight.
    func loadScreenshotData(for screenshot: WorkScreenshot) async throws -> Data {
        if let cached = screenshotCache.data(for: screenshot.cacheKey) {
            return cached
        }
        let generation = screenshotCache.generation
        let data = try await transport.workItemScreenshotData(
            workItemID: screenshot.workItemID,
            screenshotID: screenshot.id
        )
        try Task.checkCancellation()
        guard screenshotCache.insert(data, for: screenshot.cacheKey, ifGeneration: generation) || data.isEmpty else {
            throw CancellationError()
        }
        return data
    }

    func clearScreenshotCache() {
        screenshotCache.removeAll()
        ShareableScreenshot.clearTemporaryDirectory()
    }

    /// Whether the current engine advertised `work-item-document/1` in Handshake.
    func hasWorkItemDocumentCapability() async -> Bool {
        await transport.hasCapability(BoardCapabilities.workItemDocument)
    }

    /// The markdown of the item's document, which the engine reads on request.
    func loadWorkItemDocument(workItemID: String) async throws -> String {
        try await transport.getWorkItemDocument(workItemID: workItemID)
    }

    /// Whether the current engine advertised `merge-when-ready/1` in Handshake.
    func hasMergeWhenReadyCapability() async -> Bool {
        await transport.hasCapability(BoardCapabilities.mergeWhenReady)
    }

    /// Whether the current engine advertised `owner-questions/1` in Handshake.
    func hasOwnerQuestionsCapability() async -> Bool {
        await transport.hasCapability(BoardCapabilities.ownerQuestions)
    }

    /// Whether the current engine advertised `answer-owner-questions/1`.
    func hasAnswerOwnerQuestionsCapability() async -> Bool {
        await transport.hasCapability(BoardCapabilities.answerOwnerQuestions)
    }

    /// Records an answer for an open question by question id.
    func answerOwnerQuestion(
        questionID: String,
        answer: Boss_Client_V1_OwnerQuestionAnswer
    ) async throws -> Boss_Client_V1_AnswerOwnerQuestionResponse {
        try await transport.answerOwnerQuestion(questionID: questionID, answer: answer)
    }

    /// Requests "Merge When Ready" for `workItemID` pinned to `expectedHeadSHA`.
    func mergeWhenReady(
        workItemID: String,
        clientRequestID: String,
        expectedHeadSHA: String
    ) async throws -> Boss_Client_V1_MergeWhenReadyResponse {
        try await transport.mergeWhenReady(
            workItemID: workItemID,
            clientRequestID: clientRequestID,
            expectedHeadSHA: expectedHeadSHA
        )
    }

    /// Live card from the current stream projection.
    func liveCard(rootID: String) -> Boss_Client_V1_NavigatorCard? {
        (store?.projection.cards ?? []).first { $0.rootID == rootID }
    }

    /// Live owner-question summaries for `rootID`, checked per frame against
    /// `ownerQuestionsCapability` so cached frames never expose disabled data.
    func liveOwnerQuestions(rootID: String) -> [Boss_Client_V1_OwnerQuestionSummary] {
        guard ownerQuestionsCapability else { return [] }
        return liveCard(rootID: rootID)?.ownerQuestions ?? []
    }

    /// Only a live stream that has caught up can authoritatively remove questions.
    var isStreamLiveAndCaughtUp: Bool {
        store?.status == .live && store?.projection.hasCaughtUp == true
    }

    /// Changes whenever an open question arrives, resolves, finishes preparing,
    /// or is reworded in place under the same id.
    func ownerQuestionsSignature(rootID: String) -> String {
        liveOwnerQuestions(rootID: rootID)
            .map { "\($0.questionID):\($0.contentVersion):\($0.preparing):\($0.text)" }
            .joined(separator: "|")
    }

    /// Re-checks server capabilities and resubscribes if `owner-questions/1`
    /// changed. Returns `true` when a resubscription replaced the stream.
    /// Leaves last known capabilities unchanged when the handshake fails.
    @discardableResult
    func refreshCapabilities() async -> Bool {
        let merge = await transport.capabilityState(BoardCapabilities.mergeWhenReady)
        let questions = await transport.capabilityState(BoardCapabilities.ownerQuestions)
        let answers = await transport.capabilityState(BoardCapabilities.answerOwnerQuestions)
        guard !Task.isCancelled else { return false }
        guard merge != nil || questions != nil || answers != nil else { return false }
        return applyCapabilities(
            merge: merge ?? mergeCapability,
            ownerQuestions: questions ?? ownerQuestionsCapability,
            answerOwnerQuestions: answers ?? answerOwnerQuestionsCapability
        )
    }

    @discardableResult
    private func applyCapabilities(merge: Bool, ownerQuestions: Bool, answerOwnerQuestions: Bool) -> Bool {
        mergeCapability = merge
        answerOwnerQuestionsCapability = answerOwnerQuestions
        let changed = ownerQuestions != ownerQuestionsCapability
        ownerQuestionsCapability = ownerQuestions
        if isActive, let productID = selectedProductID, ownerQuestions != subscribedWithOwnerQuestions {
            subscribe(to: productID)
            return true
        }
        return changed && store == nil
    }

    private func observeCapabilityUpdates() {
        guard capabilityTask == nil, let updates = transport.capabilityUpdates() else { return }
        capabilityTask = Task { [weak self] in
            for await capabilities in updates {
                guard !Task.isCancelled, let self else { return }
                self.applyCapabilities(
                    merge: capabilities.contains(BoardCapabilities.mergeWhenReady),
                    ownerQuestions: capabilities.contains(BoardCapabilities.ownerQuestions),
                    answerOwnerQuestions: capabilities.contains(BoardCapabilities.answerOwnerQuestions)
                )
            }
        }
    }

    private func cards(in tab: ShellTab) -> [Boss_Client_V1_NavigatorCard] {
        sortedCards(
            (store?.projection.cards ?? []).filter {
                Self.tab(for: $0, ownerQuestionsEnabled: ownerQuestionsCapability) == tab
            }
        )
    }

    private func sortedCards(_ cards: [Boss_Client_V1_NavigatorCard]) -> [Boss_Client_V1_NavigatorCard] {
        cards.sorted {
            if !$0.sortKey.utf8.elementsEqual($1.sortKey.utf8) {
                return $0.sortKey.utf8.lexicographicallyPrecedes($1.sortKey.utf8)
            }
            return $0.rootID < $1.rootID
        }
    }

    private func subscribe(to productID: String) {
        let sections: [Boss_Client_V1_NavigatorSection] = ownerQuestionsCapability
            ? [.working, .ready, .needsAttention]
            : [.working, .ready]
        subscribedWithOwnerQuestions = ownerQuestionsCapability
        let next = transport.navigator(productID: productID, sections: sections)
        store = next
        run(next)
    }

    private func run(_ store: NavigatorStreamStore) {
        streamTask?.cancel()
        streamTask = Task {
            let changed = await refreshCapabilities()
            guard !Task.isCancelled, self.store === store, !changed else { return }
            await store.run()
        }
    }

    private func tearDownStore() {
        streamTask?.cancel()
        streamTask = nil
        store = nil
        mergeCapability = false
        ownerQuestionsCapability = false
        answerOwnerQuestionsCapability = false
        subscribedWithOwnerQuestions = false
    }
}
