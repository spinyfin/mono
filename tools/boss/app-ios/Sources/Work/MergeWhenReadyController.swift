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

    let rootID: String
    private let initialCard: Boss_Client_V1_NavigatorCard
    private let board: WorkBoardViewModel

    private(set) var hasCapability = false
    private(set) var loadedWorkItem: Boss_Client_V1_WorkItem?
    private(set) var pendingConfirmation: PendingConfirmation?
    private(set) var isSubmitting = false
    private(set) var feedbackBanner: FeedbackBanner?

    /// Non-nil after `MergeWhenReady` returned `ACCEPTED` or `ALREADY_REQUESTED`
    /// while waiting for the board stream or refreshed item to reflect it.
    /// Never claims `MERGED`.
    private var submittedPendingDetail: String?
    /// Set only when `MergeWhenReady` returned `ALREADY_MERGED` before the
    /// refreshed card arrives.
    private var rpcConfirmedMergedDetail: String?
    /// Preserved across an unknown-outcome network drop so retrying for the
    /// same PR head reuses the exact `client_request_id`.
    private var retryToken: (clientRequestID: String, expectedHeadSHA: String)?
    private var preSubmissionMerge: Boss_Client_V1_WorkItemMerge?
    private var observedSubmittedActive = false
    private var latestMerge: Boss_Client_V1_WorkItemMerge?
    private var consumedConfirmationIDs: Set<UUID> = []
    private var sawLiveCardOnStream = false
    private var refreshingDisappearedCard = false

    init(card: Boss_Client_V1_NavigatorCard, board: WorkBoardViewModel) {
        self.rootID = card.rootID
        self.initialCard = card
        self.board = board
    }

    func applyLoaded(workItem: Boss_Client_V1_WorkItem?, hasCapability: Bool) {
        self.latestMerge = workItem?.card.hasMerge == true ? workItem?.card.merge : nil
        self.loadedWorkItem = workItem
        self.hasCapability = hasCapability
        reconcileLocalStateWithEngine()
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
        guard hasCapability, !isSubmitting, submittedPendingDetail == nil, rpcConfirmedMergedDetail == nil else {
            return
        }
        guard let merge = effectiveMerge, merge.canMerge, merge.hasPrHeadSha else {
            return
        }
        let sha = merge.prHeadSha.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !sha.isEmpty else { return }
        let card = effectiveCard
        let title = effectiveTitle
        let shortID = effectiveShortID
        let copy = WorkPresentation.mergeConfirmationCopy(
            title: title,
            shortID: shortID,
            prURL: card.hasPrURL ? card.prURL : nil
        )
        pendingConfirmation = PendingConfirmation(
            id: UUID(),
            dialogTitle: copy.dialogTitle,
            message: copy.message,
            expectedHeadSHA: sha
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
        guard hasCapability, !isSubmitting, submittedPendingDetail == nil, rpcConfirmedMergedDetail == nil else {
            return
        }
        guard let confirmation = explicitConfirmation ?? pendingConfirmation else {
            return
        }
        guard !consumedConfirmationIDs.contains(confirmation.id) else {
            return
        }
        consumedConfirmationIDs.insert(confirmation.id)
        if pendingConfirmation?.id == confirmation.id {
            pendingConfirmation = nil
        }
        preSubmissionMerge = effectiveMerge
        observedSubmittedActive = false
        isSubmitting = true
        feedbackBanner = nil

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
            let response = try await board.mergeWhenReady(
                workItemID: targetID,
                clientRequestID: clientRequestID,
                expectedHeadSHA: confirmation.expectedHeadSHA
            )
            isSubmitting = false
            retryToken = nil
            switch response.outcome {
            case .accepted, .alreadyRequested:
                let detail = response.detail.trimmingCharacters(in: .whitespacesAndNewlines)
                submittedPendingDetail = detail.isEmpty
                    ? "Merge requested; Boss will merge once required checks pass."
                    : detail
                await refreshWorkItem()
            case .alreadyMerged:
                let detail = response.detail.trimmingCharacters(in: .whitespacesAndNewlines)
                rpcConfirmedMergedDetail = detail.isEmpty ? "The pull request has been merged." : detail
                submittedPendingDetail = nil
                await refreshWorkItem()
            case .refused:
                submittedPendingDetail = nil
                let detail = response.detail.trimmingCharacters(in: .whitespacesAndNewlines)
                let text = detail.isEmpty
                    ? WorkPresentation.mergeRefusalFallback(response.refusalReason)
                    : detail
                feedbackBanner = .refused(text)
                await refreshWorkItem()
            case .unspecified, .UNRECOGNIZED:
                submittedPendingDetail = nil
                feedbackBanner = .unknownOutcome(
                    "Received an unrecognized merge reply from Boss. Refreshing status…"
                )
                await refreshAfterUnknownOutcome()
            }
        } catch {
            isSubmitting = false
            if WorkPresentation.isUnknownMergeOutcomeError(error) {
                feedbackBanner = .unknownOutcome(
                    "Connection lost before Boss confirmed the merge request. Refreshing status…"
                )
                await refreshAfterUnknownOutcome()
            } else {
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
            let detail = nonEmpty(merge.detail) ?? "The previous merge request ended before merging."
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

    private func makeButton(for merge: Boss_Client_V1_WorkItemMerge) -> ButtonState {
        let headReady = merge.hasPrHeadSha && !merge.prHeadSha.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        if merge.canMerge && headReady {
            return ButtonState(
                title: "Merge When Ready",
                isEnabled: true,
                isSubmitting: false,
                disabledReason: nil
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

    private func reconcileLocalStateWithEngine() {
        guard let merge = effectiveMerge else { return }
        switch merge.state {
        case .requested, .waiting, .inQueue:
            retryToken = nil
            observedSubmittedActive = true
            submittedPendingDetail = nil
            if case .unknownOutcome = feedbackBanner {
                feedbackBanner = nil
            }
        case .merged:
            retryToken = nil
            submittedPendingDetail = nil
            rpcConfirmedMergedDetail = nil
            feedbackBanner = nil
        case .droppedOut:
            // A prior ended request may still be in the stream while the RPC
            // is running. Only a new attempt or a witnessed active request
            // makes this dropout authoritative for the submitted attempt.
            if observedSubmittedActive
                || (!merge.attemptID.isEmpty && merge.attemptID != preSubmissionMerge?.attemptID)
                || (preSubmissionMerge != nil && preSubmissionMerge?.state != .droppedOut)
            {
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

/// Detail-sheet section rendering the engine's Merge When Ready state and action.
struct MergeWhenReadySectionView: View {
    let viewState: MergeWhenReadyController.ViewState
    let onTapMerge: () -> Void

    var body: some View {
        Section {
            VStack(alignment: .leading, spacing: 10) {
                if let statusBanner = viewState.statusBanner {
                    statusRow(statusBanner)
                }
                if let button = viewState.button {
                    VStack(alignment: .leading, spacing: 6) {
                        Button(action: onTapMerge) {
                            HStack(spacing: 8) {
                                if button.isSubmitting {
                                    ProgressView()
                                        .controlSize(.small)
                                } else {
                                    Image(systemName: "arrow.triangle.merge")
                                }
                                Text(button.title)
                                    .font(.body.weight(.semibold))
                            }
                            .frame(maxWidth: .infinity)
                        }
                        .buttonStyle(.borderedProminent)
                        .disabled(!button.isEnabled)

                        if let reason = button.disabledReason, !reason.isEmpty {
                            Text(reason)
                                .font(.footnote)
                                .foregroundStyle(.secondary)
                                .fixedSize(horizontal: false, vertical: true)
                        }
                    }
                }
                if let feedback = viewState.feedbackBanner {
                    feedbackRow(feedback)
                }
            }
            .padding(.vertical, 4)
        }
    }

    @ViewBuilder
    private func statusRow(_ banner: MergeWhenReadyController.StatusBanner) -> some View {
        switch banner {
        case let .inProgress(headline, detail):
            HStack(alignment: .top, spacing: 10) {
                ProgressView()
                    .controlSize(.small)
                    .padding(.top, 2)
                VStack(alignment: .leading, spacing: 2) {
                    Text(headline)
                        .font(.subheadline.weight(.semibold))
                    Text(detail)
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
        case let .merged(headline, detail):
            HStack(alignment: .top, spacing: 10) {
                Image(systemName: "checkmark.circle.fill")
                    .foregroundStyle(.green)
                    .padding(.top, 1)
                VStack(alignment: .leading, spacing: 2) {
                    Text(headline)
                        .font(.subheadline.weight(.semibold))
                    Text(detail)
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
        case let .droppedOut(headline, detail):
            HStack(alignment: .top, spacing: 10) {
                Image(systemName: "exclamationmark.triangle.fill")
                    .foregroundStyle(.orange)
                    .padding(.top, 1)
                VStack(alignment: .leading, spacing: 2) {
                    Text(headline)
                        .font(.subheadline.weight(.semibold))
                    Text(detail)
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
        }
    }

    @ViewBuilder
    private func feedbackRow(_ feedback: MergeWhenReadyController.FeedbackBanner) -> some View {
        switch feedback {
        case let .unknownOutcome(message):
            Label {
                Text(message)
                    .font(.footnote)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            } icon: {
                Image(systemName: "wifi.exclamationmark")
                    .foregroundStyle(.orange)
            }
        case let .refused(message), let .error(message):
            Label {
                Text(message)
                    .font(.footnote)
                    .foregroundStyle(.red)
                    .fixedSize(horizontal: false, vertical: true)
            } icon: {
                Image(systemName: "exclamationmark.circle.fill")
                    .foregroundStyle(.red)
            }
        }
    }
}
