import SwiftUI

/// A focused observable boundary for shared detail components. Callers key
/// this view by the identity used in `read` so a new item gets a new reader.
struct WorkPresentationContent<Value: Equatable, Content: View>: View {
    @StateObject private var state: WorkPresentationValue<Value>
    let content: (Value) -> Content

    init(model: ChatViewModel, read: @escaping () -> Value,
         @ViewBuilder content: @escaping (Value) -> Content) {
        _state = StateObject(wrappedValue: WorkPresentationValue(updates: model.presentationUpdates, read: read))
        self.content = content
    }

    var body: some View {
        NavigatorWorkCounters.shared.record(.detailComponentBody)
        return content(state.value)
    }
}

struct ExecutionListValue: Equatable {
    let executions: [[ExecutionVM]?]
    let failures: [String?]

    @MainActor init(model: ChatViewModel, taskIDs: [String]) {
        executions = taskIDs.map { model.executionsByTaskID[$0] }
        failures = taskIDs.map { model.executionsLoadFailureByTaskID[$0] }
    }
}

struct WorkItemCostValue: Equatable {
    let state: WorkItemCostSessionState
    let connected: Bool
}

struct ReviewHeaderValue: Equatable {
    let task: WorkTask?
    let connected: Bool
    let merging: Bool
    let retrying: Bool
    let reviewGuideRequestError: String?
    let feedback: ChatViewModel.MergeFeedbackNotice?
    let error: String?
    let findings: ReviewGuideFindings?
    let version: String?
    let comparison: String?

    @MainActor init(model: ChatViewModel, rootID: String, seriesID: String?, inline: Bool) {
        task = model.task(withID: rootID)
        connected = model.isConnected
        merging = model.mergingWhenReadyIDs.contains(rootID)
        retrying = model.retryingReviewGuideRootTaskIDs.contains(rootID)
        reviewGuideRequestError = model.reviewGuideRequestErrors[rootID]
        feedback = model.mergeFeedbackNotice.flatMap { $0.taskID == rootID ? $0 : nil }
        error = model.mergeErrorNoticesByTaskID[rootID]
        findings = seriesID.flatMap { model.reviewGuideFindingsBySeriesID[$0] }
        version = inline ? nil : model.pendingReviewGuideVersionId
        comparison = inline ? nil : model.asyncMarkdownViewerVM.reviewGuideComparisonId
    }
}

struct ReviewAttachmentsValue: Equatable {
    let attachments: [AttachmentVM]?
    let failure: String?
}

struct AttentionGroupValue: Equatable {
    let members: [Attention]
    let error: String?
}
