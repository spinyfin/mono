import BossClientKit
import BossClientProtocol
import Foundation
import GRPCCore
import Observation

/// State and actions for the In Progress, Ready and Merging tabs.
///
/// Follows one product's `BoardService.WatchNavigator` stream across both v1
/// sections (`working` and `ready`) so cards moving between tabs update
/// atomically from the same cursor.
@MainActor
@Observable
final class WorkBoardViewModel {
    private(set) var selectedProductID: String?
    private(set) var store: NavigatorStreamStore?
    private var mergeCapability = false
    private(set) var products: [Boss_Client_V1_ProductSummary] = []

    @ObservationIgnored private let transport: any BoardTransport
    @ObservationIgnored private let selectionStore: any ProductSelectionStore
    @ObservationIgnored private let screenshotCache: ScreenshotImageCache
    @ObservationIgnored private var preferredProductID: String?
    @ObservationIgnored private var streamTask: Task<Void, Never>?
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

    /// Working cards without an active merge, preserving engine sort order.
    var workingCards: [Boss_Client_V1_NavigatorCard] {
        cards(in: .inProgress)
    }

    /// Ready cards without an active merge, preserving engine sort order.
    var readyCards: [Boss_Client_V1_NavigatorCard] {
        cards(in: .ready)
    }

    var mergingCards: [Boss_Client_V1_NavigatorCard] {
        cards(in: .merging)
    }

    var hasMergeStatus: Bool {
        let cards = store?.projection.cards ?? []
        return cards.isEmpty ? mergeCapability : cards.contains { $0.hasMerge }
    }

    /// Merge progress takes precedence over a running repair's Working section.
    static func tab(for card: Boss_Client_V1_NavigatorCard) -> ShellTab? {
        if card.hasMerge {
            switch card.merge.state {
            case .requested, .waiting, .inQueue, .merged: return .merging
            default: break
            }
        }
        switch card.section {
        case .working: return .inProgress
        case .ready: return .ready
        default: return nil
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
        if let selectedProductID {
            subscribe(to: selectedProductID)
        }
    }

    /// Catches up from the cursor after foregrounding or a network path change.
    func resume() {
        guard isActive else { return }
        guard let store else {
            if let selectedProductID { subscribe(to: selectedProductID) }
            return
        }
        switch store.status {
        case .idle, .failed, .upgradeRequired:
            run(store)
        case .connecting, .live, .unauthorized:
            store.restart()
        }
    }

    func stop() {
        isActive = false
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

    /// Whether the current engine advertised `merge-when-ready/1` in Handshake.
    func hasMergeWhenReadyCapability() async -> Bool {
        await transport.hasCapability(BoardCapabilities.mergeWhenReady)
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

    /// Live card from the current stream projection across `working` and `ready`.
    func liveCard(rootID: String) -> Boss_Client_V1_NavigatorCard? {
        (store?.projection.cards ?? []).first { $0.rootID == rootID }
    }

    private func cards(in tab: ShellTab) -> [Boss_Client_V1_NavigatorCard] {
        (store?.projection.cards ?? []).filter { Self.tab(for: $0) == tab }.sorted {
            if !$0.sortKey.utf8.elementsEqual($1.sortKey.utf8) {
                return $0.sortKey.utf8.lexicographicallyPrecedes($1.sortKey.utf8)
            }
            return $0.rootID < $1.rootID
        }
    }

    private func subscribe(to productID: String) {
        let next = transport.navigator(productID: productID, sections: [.working, .ready])
        store = next
        run(next)
    }

    private func run(_ store: NavigatorStreamStore) {
        streamTask?.cancel()
        streamTask = Task {
            let capability = await hasMergeWhenReadyCapability()
            guard !Task.isCancelled else { return }
            mergeCapability = capability
            await store.run()
        }
    }

    private func tearDownStore() {
        streamTask?.cancel()
        streamTask = nil
        store = nil
        mergeCapability = false
    }
}
