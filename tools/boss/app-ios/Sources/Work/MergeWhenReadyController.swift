import BossClientKit
import BossClientProtocol
import Foundation
import GRPCCore
import Observation
import SwiftUI

/// Coordinates capability gating, confirmation, idempotent submission, unknown-outcome
/// recovery, and live board-stream tracking for "Merge When Ready" on a work item.
@MainActor
@Observable
final class MergeWhenReadyController {
    struct PendingConfirmation: Equatable, Sendable {
        let id: UUID
        let dialogTitle: String
        let message: String
        let expectedHeadSHA: String
        let designPlanConsent: WorkDesignPlanSignoff.Consent?
    }

    enum StatusBanner: Equatable, Sendable {
        case inProgress(headline: String, detail: String)
        case merged(headline: String, detail: String)
        case droppedOut(headline: String, detail: String)
    }

    struct ButtonState: Equatable, Sendable {
        let title: String
        let isEnabled: Bool
        let isSubmitting: Bool
        let disabledReason: String?

        /// The full disabled reason. The view shows short reasons in the bottom
        /// bar and routes long or multi-paragraph reasons to scrolling details.
        var disabledSummary: String? {
            guard let disabledReason, !disabledReason.isEmpty else { return nil }
            return disabledReason
        }
    }

    enum FeedbackBanner: Equatable, Sendable {
        case unknownOutcome(String)
        case refused(String)
        case error(String)
    }

    struct ViewState: Equatable, Sendable {
        let statusBanner: StatusBanner?
        let button: ButtonState?
        let feedbackBanner: FeedbackBanner?
    }

    enum Presentation: Equatable, Sendable {
        case hidden
        case visible(ViewState)
    }

    struct CloseRequest: Equatable, Sendable {
        let id: UUID
        let presentationID: UUID
        let rootID: String
        let announcement: String
    }

    let rootID: String
    /// Matches macOS's `reviewGuideViewerPresentationID` / `mergeViewerPresentationIDsByTaskID`
    /// pattern: only a reply for the user's own tap on this active presentation may close it.
    let presentationID: UUID
    private let initialCard: Boss_Client_V1_NavigatorCard
    private let board: WorkBoardViewModel
    private let now: () -> Date
    private var submittedIdentity: (prURL: String, head: String, expiresAt: Date)?

    private(set) var hasCapability = false
    private(set) var loadedWorkItem: Boss_Client_V1_WorkItem?
    private(set) var pendingConfirmation: PendingConfirmation?
    private(set) var isSubmitting = false
    private(set) var feedbackBanner: FeedbackBanner?
    private(set) var closeRequest: CloseRequest?
    private(set) var isPresentationActive = true

    /// Non-nil after `MergeWhenReady` returned `ACCEPTED` or `ALREADY_REQUESTED`
    /// while waiting for the board stream or refreshed item to reflect it.
    /// Never claims `MERGED`.
    private var submittedPendingDetail: String?
    /// Set only when `MergeWhenReady` returned `ALREADY_MERGED` before the
    /// refreshed card arrives.
    private var rpcConfirmedMergedDetail: String?
    /// Set when the user confirms a merge RPC on this presentation; cleared on
    /// cancel, definite refusal/error, close request, or presentation invalidation.
    private var awaitingOwnMergePresentationID: UUID?
    /// Set only after the user's own merge RPC ended with an unknown outcome, so
    /// a later refresh/stream confirming an active or merged state can close the sheet.
    private var awaitingUnknownOutcomeConfirmation = false
    /// Preserved across an unknown-outcome network drop so retrying for the
    /// same PR head reuses the exact `client_request_id`.
    private var retryToken: (clientRequestID: String, expectedHeadSHA: String)?
    private var preSubmissionMerge: Boss_Client_V1_WorkItemMerge?
    private var observedSubmittedActive = false
    private var reviewedHeadSHA: String?
    /// The work item whose guide and document last landed on screen. Unpinning
    /// for a reload clears `loadedWorkItem` without forgetting this, so a failed
    /// fetch can pin the head still shown instead of a background-refreshed item.
    private(set) var lastLoadedWorkItem: Boss_Client_V1_WorkItem?
    private var latestMerge: Boss_Client_V1_WorkItemMerge?
    private var consumedConfirmationIDs: Set<UUID> = []
    private var sawLiveCardOnStream = false
    private var refreshingDisappearedCard = false

    init(card: Boss_Client_V1_NavigatorCard, board: WorkBoardViewModel, presentationID: UUID = UUID(), now: @escaping () -> Date = Date.init) {
        self.rootID = card.rootID
        self.presentationID = presentationID
        self.initialCard = card
        self.board = board
        self.now = now
    }

    /// Marks this sheet presentation inactive so a late reply cannot close a
    /// sheet dismissed or replaced in the meantime.
    func invalidatePresentation() {
        isPresentationActive = false
        awaitingOwnMergePresentationID = nil
        awaitingUnknownOutcomeConfirmation = false
        pendingConfirmation = nil
    }

    func applyLoaded(workItem: Boss_Client_V1_WorkItem?, hasCapability: Bool) {
        self.latestMerge = workItem?.card.hasMerge == true ? workItem?.card.merge : nil
        self.reviewedHeadSHA = workItem?.card.hasMerge == true
            ? nonEmpty(workItem?.card.merge.prHeadSha ?? "") : nil
        self.pendingConfirmation = nil
        self.loadedWorkItem = workItem
        if let workItem {
            lastLoadedWorkItem = workItem
        }
        self.hasCapability = hasCapability
        reconcileLocalStateWithEngine()
    }

    /// Ends a sheet load: brings the sheet's document up to date, then pins the
    /// head of `workItem`. Pinning is what enables the merge button, so it must
    /// not happen while the document on screen is older than that head.
    func applyLoaded(
        workItem: Boss_Client_V1_WorkItem?,
        hasCapability: Bool,
        after document: WorkItemDocumentLoader,
        lead: WorkPresentation.DetailLead
    ) async {
        await document.loadForSheet(lead)
        applyLoaded(workItem: workItem, hasCapability: hasCapability)
        observeStreamState()
    }

    /// Observe stream transitions; if a watched active-merge item leaves the
    /// stream (for example when it finishes merging and transitions to Done),
    /// refresh `GetWorkItem` once so the detail sheet reflects `MERGED`.
    func observeStreamState() {
        if let live = board.liveCard(rootID: rootID) {
            latestMerge = live.hasMerge ? live.merge : nil
            sawLiveCardOnStream = true
            reconcileLocalStateWithEngine()
            return
        }
        guard hasCapability,
            !refreshingDisappearedCard,
            board.status == .live,
            sawLiveCardOnStream || submittedPendingDetail != nil || hasActiveEngineMerge
        else { return }
        sawLiveCardOnStream = false
        refreshingDisappearedCard = true
        Task {
            await refreshWorkItem()
            refreshingDisappearedCard = false
        }
    }

    var isShowingConfirmation: Bool {
        get { pendingConfirmation != nil }
        set {
            if !newValue {
                cancelConfirmation()
            }
        }
    }

    var confirmationTitle: String {
        pendingConfirmation?.dialogTitle ?? "Merge when ready?"
    }

    var confirmationMessage: String {
        pendingConfirmation?.message ?? ""
    }

    /// Opens the confirmation dialog naming the work item and pull request.
    func requestConfirmation() {
        observeStreamState()
        guard hasCapability, !isSubmitting, submittedPendingDetail == nil, rpcConfirmedMergedDetail == nil else {
            return
        }
        guard let merge = effectiveMerge, merge.canMerge, merge.hasPrHeadSha else {
            return
        }
        guard let sha = reviewedHeadSHA, !requiresDetailReload else { return }
        let card = effectiveCard
        let title = effectiveTitle
        let shortID = effectiveShortID
        let copy = WorkPresentation.mergeConfirmationCopy(
            title: title,
            shortID: shortID,
            prURL: card.hasPrURL ? card.prURL : nil
        )
        let signoff = loadedDesignPlanSignoff
        let message = signoff.map { "\(copy.message) \($0.confirmationSummary)" } ?? copy.message
        pendingConfirmation = PendingConfirmation(
            id: UUID(),
            dialogTitle: copy.dialogTitle,
            message: message,
            expectedHeadSHA: sha,
            designPlanConsent: signoff?.consent
        )
    }

    /// Dismisses confirmation without sending any request.
    func cancelConfirmation() {
        pendingConfirmation = nil
    }

    /// Submits `BoardService.MergeWhenReady` once for the confirmed head.
    ///
    /// Accepts an explicit `PendingConfirmation` captured by SwiftUI's
    /// `confirmationDialog(..., presenting:)` so sheet dismissal clearing
    /// `pendingConfirmation` before the button closure's `Task` runs cannot
    /// drop a deliberate confirmation.
    func confirmMerge(_ explicitConfirmation: PendingConfirmation? = nil) async {
        observeStreamState()
        guard hasCapability, !isSubmitting, submittedPendingDetail == nil, rpcConfirmedMergedDetail == nil else {
            return
        }
        guard let confirmation = explicitConfirmation ?? pendingConfirmation else {
            return
        }
        guard !requiresDetailReload, confirmation.expectedHeadSHA == reviewedHeadSHA else {
            pendingConfirmation = nil
            return
        }
        guard !consumedConfirmationIDs.contains(confirmation.id) else {
            return
        }
        consumedConfirmationIDs.insert(confirmation.id)
        if pendingConfirmation?.id == confirmation.id {
            pendingConfirmation = nil
        }
        submittedIdentity = (effectiveCard.prURL, confirmation.expectedHeadSHA, now().addingTimeInterval(120))
        preSubmissionMerge = effectiveMerge
        observedSubmittedActive = false
        isSubmitting = true
        feedbackBanner = nil
        awaitingUnknownOutcomeConfirmation = false
        awaitingOwnMergePresentationID = isPresentationActive ? presentationID : nil

        let clientRequestID: String
        if let existing = retryToken, existing.expectedHeadSHA == confirmation.expectedHeadSHA {
            clientRequestID = existing.clientRequestID
        } else {
            let fresh = UUID().uuidString.lowercased()
            retryToken = (fresh, confirmation.expectedHeadSHA)
            clientRequestID = fresh
        }

        let targetID = loadedWorkItem?.workItemID.isEmpty == false ? loadedWorkItem!.workItemID : rootID
        do {
            let consent = confirmation.designPlanConsent.map { captured in
                var proto = Boss_Client_V1_DesignPlanMergeConsent()
                proto.proposalID = captured.proposalID
                proto.prURL = captured.prURL
                proto.reviewedHeadSha = captured.reviewedHeadSHA
                return proto
            }
            let response = try await board.mergeWhenReady(
                workItemID: targetID,
                clientRequestID: clientRequestID,
                expectedHeadSHA: confirmation.expectedHeadSHA,
                designPlanConsent: consent
            )
            isSubmitting = false
            retryToken = nil
            switch response.outcome {
            case .accepted:
                let detail = response.detail.trimmingCharacters(in: .whitespacesAndNewlines)
                submittedPendingDetail = detail.isEmpty
                    ? "Merge requested; Boss will merge once required checks pass."
                    : detail
                requestCloseIfOwned(announcement: "Merge requested")
                await refreshWorkItem()
            case .alreadyRequested:
                let detail = response.detail.trimmingCharacters(in: .whitespacesAndNewlines)
                submittedPendingDetail = detail.isEmpty
                    ? "Merge requested; Boss will merge once required checks pass."
                    : detail
                requestCloseIfOwned(announcement: "Merge already requested")
                await refreshWorkItem()
            case .alreadyMerged:
                let detail = response.detail.trimmingCharacters(in: .whitespacesAndNewlines)
                rpcConfirmedMergedDetail = detail.isEmpty ? "The pull request has been merged." : detail
                submittedPendingDetail = nil
                requestCloseIfOwned(announcement: "Already merged")
                await refreshWorkItem()
            case .refused:
                awaitingOwnMergePresentationID = nil
                awaitingUnknownOutcomeConfirmation = false
                submittedPendingDetail = nil
                let detail = response.detail.trimmingCharacters(in: .whitespacesAndNewlines)
                let text = detail.isEmpty
                    ? WorkPresentation.mergeRefusalFallback(response.refusalReason)
                    : detail
                feedbackBanner = .refused(text)
                await refreshWorkItem()
            case .unspecified, .UNRECOGNIZED:
                submittedPendingDetail = nil
                awaitingUnknownOutcomeConfirmation = isPresentationActive && awaitingOwnMergePresentationID == presentationID
                feedbackBanner = .unknownOutcome(
                    "Received an unrecognized merge reply from Boss. Refreshing status…"
                )
                await refreshAfterUnknownOutcome()
            }
        } catch {
            isSubmitting = false
            if WorkPresentation.isUnknownMergeOutcomeError(error) {
                awaitingUnknownOutcomeConfirmation = isPresentationActive && awaitingOwnMergePresentationID == presentationID
                feedbackBanner = .unknownOutcome(
                    "Connection lost before Boss confirmed the merge request. Refreshing status…"
                )
                await refreshAfterUnknownOutcome()
            } else {
                awaitingOwnMergePresentationID = nil
                awaitingUnknownOutcomeConfirmation = false
                retryToken = nil
                feedbackBanner = .error(WorkPresentation.describeDefiniteMergeError(error))
                if let rpc = error as? RPCError, rpc.code == .alreadyExists {
                    await refreshWorkItem()
                }
            }
        }
    }

    var presentation: Presentation {
        guard hasCapability else { return .hidden }
        let card = effectiveCard
        let merge = effectiveMerge
        let isReadyOrigin = initialCard.section == .ready || card.section == .ready
        let hasActiveOrHistoricalMerge = merge.map { $0.state != .none && $0.state != .unspecified } ?? false
        let hasLocalActivity = isSubmitting
            || submittedPendingDetail != nil
            || rpcConfirmedMergedDetail != nil
            || feedbackBanner != nil

        guard isReadyOrigin || hasActiveOrHistoricalMerge || hasLocalActivity else {
            return .hidden
        }

        if let rpcMerged = rpcConfirmedMergedDetail {
            return .visible(
                ViewState(
                    statusBanner: .merged(headline: "Merged", detail: rpcMerged),
                    button: nil,
                    feedbackBanner: feedbackBanner
                )
            )
        }

        if isSubmitting {
            return .visible(
                ViewState(
                    statusBanner: .inProgress(
                        headline: "Requesting merge…",
                        detail: "Sending merge request to Boss."
                    ),
                    button: ButtonState(
                        title: "Requesting merge…",
                        isEnabled: false,
                        isSubmitting: true,
                        disabledReason: nil
                    ),
                    feedbackBanner: feedbackBanner
                )
            )
        }

        guard let merge else {
            if let pendingDetail = submittedPendingDetail {
                return .visible(
                    ViewState(
                        statusBanner: .inProgress(headline: "Merge requested", detail: pendingDetail),
                        button: nil,
                        feedbackBanner: feedbackBanner
                    )
                )
            }
            return .hidden
        }

        switch merge.state {
        case .merged:
            let detail = nonEmpty(merge.detail) ?? "The pull request has been merged."
            return .visible(
                ViewState(
                    statusBanner: .merged(headline: "Merged", detail: detail),
                    button: nil,
                    feedbackBanner: nil
                )
            )

        case .inQueue:
            let detail = nonEmpty(merge.detail) ?? "The pull request is in the merge queue."
            return .visible(
                ViewState(
                    statusBanner: .inProgress(headline: "In merge queue", detail: detail),
                    button: nil,
                    feedbackBanner: feedbackBanner
                )
            )

        case .waiting:
            let headline = WorkPresentation.mergeWaitHeadline(merge.waitingOn)
            let detail = nonEmpty(merge.detail) ?? headline
            let retryButton: ButtonState? = merge.canMerge
                ? makeButton(for: merge)
                : nil
            return .visible(
                ViewState(
                    statusBanner: .inProgress(headline: headline, detail: detail),
                    button: retryButton,
                    feedbackBanner: feedbackBanner
                )
            )

        case .requested:
            let detail = nonEmpty(merge.detail) ?? "Merge requested; Boss is checking merge readiness."
            return .visible(
                ViewState(
                    statusBanner: .inProgress(headline: "Merge requested", detail: detail),
                    button: nil,
                    feedbackBanner: feedbackBanner
                )
            )

        case .droppedOut:
            if let pendingDetail = submittedPendingDetail {
                return .visible(
                    ViewState(
                        statusBanner: .inProgress(headline: "Merge requested", detail: pendingDetail),
                        button: nil,
                        feedbackBanner: feedbackBanner
                    )
                )
            }
            let headline = WorkPresentation.mergeDropHeadline(merge.dropReason)
            let detail = nonEmpty(merge.detail)
                ?? (merge.canMerge ? "The previous merge request ended before merging." : headline)
            return .visible(
                ViewState(
                    statusBanner: .droppedOut(headline: headline, detail: detail),
                    button: makeButton(for: merge),
                    feedbackBanner: feedbackBanner
                )
            )

        case .none, .unspecified, .UNRECOGNIZED:
            if let pendingDetail = submittedPendingDetail {
                return .visible(
                    ViewState(
                        statusBanner: .inProgress(headline: "Merge requested", detail: pendingDetail),
                        button: nil,
                        feedbackBanner: feedbackBanner
                    )
                )
            }
            return .visible(
                ViewState(
                    statusBanner: nil,
                    button: makeButton(for: merge),
                    feedbackBanner: feedbackBanner
                )
            )
        }
    }

    // MARK: - Private helpers

    private var loadedDesignPlanSignoff: WorkDesignPlanSignoff? {
        guard let loadedWorkItem, loadedWorkItem.hasDesignPlanSignoff else { return nil }
        return WorkDesignPlanSignoff(loadedWorkItem.designPlanSignoff)
    }

    private var effectiveCard: Boss_Client_V1_NavigatorCard {
        if let live = board.liveCard(rootID: rootID) {
            return live
        }
        if let loadedWorkItem, loadedWorkItem.hasCard {
            return loadedWorkItem.card
        }
        return initialCard
    }

    private var effectiveMerge: Boss_Client_V1_WorkItemMerge? {
        if let latestMerge { return latestMerge }
        let card = effectiveCard
        if card.hasMerge {
            return card.merge
        }
        if let loadedWorkItem, loadedWorkItem.hasCard, loadedWorkItem.card.hasMerge {
            return loadedWorkItem.card.merge
        }
        return initialCard.hasMerge ? initialCard.merge : nil
    }

    private var effectiveTitle: String {
        if let loadedWorkItem, !loadedWorkItem.title.isEmpty {
            return loadedWorkItem.title
        }
        let card = effectiveCard
        return card.title.isEmpty ? "Untitled" : card.title
    }

    private var effectiveShortID: UInt64? {
        if let loadedWorkItem, loadedWorkItem.hasShortID {
            return loadedWorkItem.shortID
        }
        let card = effectiveCard
        return card.hasShortID ? card.shortID : nil
    }

    private var hasActiveEngineMerge: Bool {
        guard let state = effectiveMerge?.state else { return false }
        return state == .requested || state == .waiting || state == .inQueue
    }

    var requiresDetailReload: Bool {
        guard let reviewedHeadSHA else {
            guard loadedWorkItem != nil else { return false }
            return effectiveMerge.flatMap { nonEmpty($0.prHeadSha) } != nil
        }
        return effectiveMerge?.prHeadSha != reviewedHeadSHA
    }

    private func makeButton(for merge: Boss_Client_V1_WorkItemMerge) -> ButtonState {
        let headReady = merge.hasPrHeadSha && !merge.prHeadSha.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        if requiresDetailReload {
            let reason = reviewedHeadSHA == nil
                ? "This pull request now has a commit to review. Reload its details before merging."
                : "This pull request changed. Reload its details and review the latest commit before merging."
            return ButtonState(
                title: "Merge When Ready",
                isEnabled: false,
                isSubmitting: false,
                disabledReason: reason
            )
        }
        if merge.canMerge && headReady {
            if reviewedHeadSHA != nil {
                return ButtonState(
                    title: "Merge When Ready",
                    isEnabled: true,
                    isSubmitting: false,
                    disabledReason: nil
                )
            }
            return ButtonState(
                title: "Merge When Ready",
                isEnabled: false,
                isSubmitting: false,
                disabledReason: "Loading details…"
            )
        }
        let reason = nonEmpty(merge.refusalDetail)
            ?? WorkPresentation.mergeRefusalFallback(
                !headReady && merge.refusalReason == .unspecified ? .headUnknown : merge.refusalReason
            )
        return ButtonState(
            title: "Merge When Ready",
            isEnabled: false,
            isSubmitting: false,
            disabledReason: reason
        )
    }

    /// Ends unknown-outcome recovery for the submitted attempt. The tap's
    /// ownership of this presentation stays, so a direct reply to an RPC still
    /// in flight can close the sheet.
    private func retireUnknownOutcomeRecovery() {
        submittedIdentity = nil
        awaitingUnknownOutcomeConfirmation = false
    }

    private func requestCloseIfOwned(announcement: String) {
        guard isPresentationActive,
            awaitingOwnMergePresentationID == presentationID
        else { return }
        awaitingOwnMergePresentationID = nil
        awaitingUnknownOutcomeConfirmation = false
        closeRequest = CloseRequest(
            id: UUID(),
            presentationID: presentationID,
            rootID: rootID,
            announcement: announcement
        )
    }

    private func reconcileLocalStateWithEngine() {
        guard let merge = effectiveMerge else { return }
        if requiresDetailReload { pendingConfirmation = nil }
        if let submitted = submittedIdentity,
            now() >= submitted.expiresAt || effectiveCard.prURL != submitted.prURL || merge.prHeadSha != submitted.head
        {
            // `retryToken` is keyed by the expected head, so an expired window
            // or a moved head keeps it; only another pull request drops it.
            if effectiveCard.prURL != submitted.prURL {
                retryToken = nil
            }
            retireUnknownOutcomeRecovery()
        }
        let confirmsSubmittedAttempt = submittedIdentity != nil
            && !merge.attemptID.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            && merge.attemptID != preSubmissionMerge?.attemptID
        switch merge.state {
        case .requested, .waiting, .inQueue:
            retryToken = nil
            observedSubmittedActive = true
            submittedPendingDetail = nil
            if case .unknownOutcome = feedbackBanner {
                feedbackBanner = nil
            }
            if awaitingUnknownOutcomeConfirmation && !isSubmitting && confirmsSubmittedAttempt {
                requestCloseIfOwned(announcement: "Merge requested")
            }
        case .merged:
            retryToken = nil
            submittedPendingDetail = nil
            rpcConfirmedMergedDetail = nil
            feedbackBanner = nil
            if awaitingUnknownOutcomeConfirmation && !isSubmitting && confirmsSubmittedAttempt {
                requestCloseIfOwned(announcement: "Already merged")
            }
        case .droppedOut:
            // A prior ended request may still be in the stream while the RPC
            // is running. Only a new attempt or a witnessed active request
            // makes this dropout authoritative for the submitted attempt.
            if observedSubmittedActive
                || (!merge.attemptID.isEmpty && merge.attemptID != preSubmissionMerge?.attemptID)
                || (preSubmissionMerge != nil && preSubmissionMerge?.state != .droppedOut)
            {
                retireUnknownOutcomeRecovery()
                submittedPendingDetail = nil
                retryToken = nil
                feedbackBanner = nil
            }
        case .none, .unspecified, .UNRECOGNIZED:
            break
        }
    }

    private func refreshWorkItem() async {
        do {
            let latest = try await board.loadWorkItem(workItemID: rootID)
            loadedWorkItem = latest
            latestMerge = latest.hasCard && latest.card.hasMerge ? latest.card.merge : nil
            reconcileLocalStateWithEngine()
        } catch {
            // Keep existing projected state; stream recovery continues in background.
        }
    }

    private func refreshAfterUnknownOutcome() async {
        board.resume()
        do {
            let latest = try await board.loadWorkItem(workItemID: rootID)
            loadedWorkItem = latest
            latestMerge = latest.hasCard && latest.card.hasMerge ? latest.card.merge : nil
            reconcileLocalStateWithEngine()
            if feedbackBanner != nil, let state = effectiveMerge?.state,
                state == .none || state == .droppedOut || state == .unspecified
            {
                feedbackBanner = .unknownOutcome(
                    "Connection dropped before Boss replied, so the outcome could not be confirmed. Status refreshed: no active merge request yet."
                )
            }
        } catch {
            feedbackBanner = .unknownOutcome(
                "Connection dropped before Boss replied, so the outcome is unknown. Boss will refresh the status once reconnected."
            )
        }
    }

    private func nonEmpty(_ text: String) -> String? {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? nil : trimmed
    }
}

/// Detail-sheet section showing longer merge status explanations without
/// duplicating the action button from the fixed bottom bar.
struct MergeWhenReadyDetailSectionView: View {
    let viewState: MergeWhenReadyController.ViewState

    var body: some View {
        let explanations = Self.explanations(for: viewState)
        if !explanations.isEmpty {
            Section {
                ForEach(Array(explanations.enumerated()), id: \.offset) { _, text in
                    Text(text)
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                        .padding(.vertical, 4)
                }
            }
        }
    }

    static func explanations(for state: MergeWhenReadyController.ViewState) -> [String] {
        guard state.button?.isSubmitting != true else { return [] }
        var result: [String] = []
        if let banner = state.statusBanner, hasDetailBeyondHeadline(banner) {
            switch banner {
            case let .inProgress(_, detail), let .merged(_, detail), let .droppedOut(_, detail):
                result.append(detail)
            }
        }
        if let feedback = state.feedbackBanner {
            switch feedback {
            case let .unknownOutcome(text):
                result.append(text)
            case let .refused(text), let .error(text):
                if MergeWhenReadyBottomBarView.needsScrollingDetail(text) {
                    result.append(text)
                }
            }
        }
        if let reason = state.button?.disabledReason,
            !reason.isEmpty,
            MergeWhenReadyBottomBarView.needsScrollingDetail(reason),
            !result.contains(reason)
        {
            result.append(reason)
        }
        return result
    }

    static func hasDetailBeyondHeadline(_ banner: MergeWhenReadyController.StatusBanner) -> Bool {
        switch banner {
        case let .inProgress(headline, detail),
            let .merged(headline, detail),
            let .droppedOut(headline, detail):
            let trimmed = detail.trimmingCharacters(in: .whitespacesAndNewlines)
            return !trimmed.isEmpty && trimmed != headline
        }
    }
}

/// Bottom-docked bar keeping "Merge When Ready" (and short status, refusal, or
/// error text that explains it) reachable while scrolling a long review guide.
struct MergeWhenReadyBottomBarView: View {
    let viewState: MergeWhenReadyController.ViewState
    let onTapMerge: () -> Void

    /// Short, single-paragraph reasons fit in full in the bottom bar; multi-line
    /// or unusually long messages stay in the scrolling details section instead.
    static func needsScrollingDetail(_ text: String) -> Bool {
        text.count > 180 || text.contains("\n")
    }

    /// The disabled reason to show under the button, unless the feedback row
    /// above it or the scrolling details section already shows it.
    static func disabledSummary(for state: MergeWhenReadyController.ViewState) -> String? {
        guard let summary = state.button?.disabledSummary else { return nil }
        if let feedback = state.feedbackBanner {
            switch feedback {
            case let .refused(text), let .error(text), let .unknownOutcome(text):
                if text == summary { return nil }
            }
        }
        if needsScrollingDetail(summary) {
            return "See details above."
        }
        return summary
    }

    var body: some View {
        VStack(spacing: 0) {
            Divider()
            VStack(alignment: .leading, spacing: 8) {
                if let statusBanner = viewState.statusBanner, viewState.button?.isSubmitting != true {
                    MergeWhenReadyStatusRow(banner: statusBanner)
                }
                if let feedback = viewState.feedbackBanner {
                    MergeWhenReadyFeedbackRow(feedback: feedback)
                }
                if let button = viewState.button {
                    VStack(alignment: .leading, spacing: 4) {
                        Button(action: onTapMerge) {
                            buttonLabel(button)
                                .opacity(button.isEnabled ? 1 : 0)
                                .accessibilityHidden(true)
                        }
                        .accessibilityLabel(button.title)
                        .buttonStyle(.borderedProminent)
                        .controlSize(.large)
                        .disabled(!button.isEnabled)
                        .overlay {
                            if !button.isEnabled {
                                // The system disabled style can erase the label in dark mode.
                                // Draw it outside that style while retaining the disabled button.
                                buttonLabel(button)
                                    .foregroundStyle(.primary)
                                    .allowsHitTesting(false)
                                    .accessibilityHidden(true)
                            }
                        }

                        if let summary = Self.disabledSummary(for: viewState) {
                            Text(summary)
                                .font(.footnote)
                                .foregroundStyle(.secondary)
                                .fixedSize(horizontal: false, vertical: true)
                        }
                    }
                }
            }
            .padding(.horizontal, 16)
            .padding(.vertical, 10)
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .background(.bar)
    }

    private func buttonLabel(_ button: MergeWhenReadyController.ButtonState) -> some View {
        HStack(spacing: 8) {
            if button.isSubmitting {
                ProgressView().controlSize(.small).tint(.primary)
            } else {
                Image(systemName: "arrow.triangle.merge")
            }
            Text(button.title)
        }
        .font(.body.weight(.semibold))
        .frame(maxWidth: .infinity)
    }
}

private struct MergeWhenReadyStatusRow: View {
    let banner: MergeWhenReadyController.StatusBanner

    var body: some View {
        switch banner {
        case let .inProgress(headline, _):
            Label {
                Text(headline).lineLimit(2)
            } icon: {
                ProgressView().controlSize(.small)
            }
        case let .merged(headline, _):
            Label(headline, systemImage: "checkmark.circle.fill")
                .foregroundStyle(.green)
                .lineLimit(2)
        case let .droppedOut(headline, _):
            Label(headline, systemImage: "exclamationmark.triangle.fill")
                .foregroundStyle(.orange)
                .lineLimit(2)
        }
    }
}

struct MergeWhenReadyFeedbackRow: View {
    let feedback: MergeWhenReadyController.FeedbackBanner

    static func summary(for feedback: MergeWhenReadyController.FeedbackBanner) -> String {
        switch feedback {
        case .unknownOutcome: "Merge outcome unknown. See details above."
        case let .refused(text), let .error(text):
            MergeWhenReadyBottomBarView.needsScrollingDetail(text) ? "See details above." : text
        }
    }

    var body: some View {
        Label(Self.summary(for: feedback), systemImage: icon)
            .font(.footnote)
            .foregroundStyle(color)
            .fixedSize(horizontal: false, vertical: true)
    }

    private var icon: String {
        if case .unknownOutcome = feedback { return "wifi.exclamationmark" }
        return "exclamationmark.circle.fill"
    }

    private var color: Color {
        if case .unknownOutcome = feedback { return .orange }
        return .red
    }
}
