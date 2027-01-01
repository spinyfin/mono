import SwiftUI

enum NavigatorActivityVariant: Equatable {
    case working
    case starting
    case failed
    case backlog
    case landed
}

struct WorkNavigatorActivity: View {
    let context: NavigatorDetailContext
    @Environment(\.openWindow) private var openWindow

    private var model: ChatViewModel { context.model }
    private var root: WorkTask { context.root }
    private var projection: NavigatorRoot? { root.navigator?.root }
    private var liveActivities: [NavigatorActivity] { projection?.activities ?? [] }

    var body: some View {
        let _ = NavigatorWorkCounters.shared.record(.activityBody)
        VStack(alignment: .leading, spacing: 10) {
            if variant == .working {
                workingBody
            } else {
                restingBody
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .accessibilityIdentifier("navigator-activity")
    }

    var variant: NavigatorActivityVariant {
        let wait = projection?.reason.wait?.kind
        let section = model.navigatorSection(for: root)
        if section == .landed { return .landed }
        if wait == "failed" || wait == "interrupted" || root.dispatchFailedReason != nil {
            return .failed
        }
        if section == .working, !liveActivities.isEmpty { return .working }
        if wait == "starting" { return .starting }
        return .backlog
    }

    struct FailureTarget {
        let task: WorkTask
        let executionID: String?
    }

    /// Execution statuses that mean a run did not complete. Shared with the
    /// Agent tab so both tabs agree on whether the last run failed.
    static func isFailedStatus(_ status: String?) -> Bool {
        ["failed", "abandoned", "cancelled", "orphaned"].contains(status ?? "")
    }

    private func failedStatus(_ status: String?) -> Bool { Self.isFailedStatus(status) }

    var failureTarget: FailureTarget {
        let family = model.navigatorFamily(of: root)
        let currentID = projection?.revisions.currentTaskId
        let candidates = family.compactMap { task -> (FailureTarget, Date)? in
            let runtime = model.taskRuntimesByID[task.id]
            let last = model.executionsByTaskID[task.id]?.filter { failedStatus($0.status) }
                .max { ($0.endedDate ?? $0.startedDate ?? .distantPast)
                    < ($1.endedDate ?? $1.startedDate ?? .distantPast) }
            let failedRuntime = failedStatus(runtime?.executionStatus)
            let dispatchFailure = task.dispatchFailedReason != nil || runtime?.dispatchFailures.isEmpty == false
            guard failedRuntime || dispatchFailure || last != nil else { return nil }
            let executionID = failedRuntime || dispatchFailure ? runtime?.executionID : last?.id
            return (FailureTarget(task: task, executionID: executionID),
                    last?.endedDate ?? last?.startedDate
                        ?? runtime?.dispatchFailures.last.flatMap { BackgroundWorkElapsed.parse($0.happenedAt) }
                        ?? BackgroundWorkElapsed.parse(task.updatedAt) ?? .distantPast)
        }
        if let current = candidates.first(where: { $0.0.task.id == currentID }) { return current.0 }
        return candidates.max { $0.1 < $1.1 }?.0
            ?? FailureTarget(task: root, executionID: nil)
    }

    var failingTask: WorkTask { failureTarget.task }

    var failureTranscript: TranscriptViewerRef {
        TranscriptViewerRef(taskId: failureTarget.task.id, preselectExecutionId: failureTarget.executionID)
    }

    /// Latest recorded dispatch failure text for the failing member, falling
    /// back to the root's when the member's list is empty.
    var failureText: String? {
        let failing = failingTask
        if let last = model.taskRuntimesByID[failing.id]?.dispatchFailures.last { return last.errorText }
        if let text = failing.dispatchFailedError { return text }
        return model.taskRuntimesByID[root.id]?.dispatchFailures.last?.errorText ?? root.dispatchFailedError
    }

    /// The agent pane lives in the Agent tab; Activity is the brief.
    @ViewBuilder
    private var workingBody: some View {
        WorkNavigatorBrief(context: context)
            .frame(maxHeight: .infinity)
    }

    @ViewBuilder
    private var restingBody: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 12) {
                reasonBanner
                if variant == .failed { failureBody }
                if variant == .landed {
                    landedBody
                }
                WorkNavigatorBrief(context: context)
                    .frame(minHeight: 160)
                WorkDependenciesSection(model: model, taskID: root.id) { row in
                    model.navigateNavigatorDependency(row)
                }
                commandRow
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    @ViewBuilder
    private var reasonBanner: some View {
        if let wait = projection?.reason.wait {
            if let at = wait.at {
                Text("Not before \(FriendlyDate.display(at))")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .help(FriendlyDate.absolute(at) ?? "")
            }
            if let blocker = wait.blocker, let task = model.task(withID: blocker) {
                Button("Blocked by \(task.name)") {
                    model.navigateNavigatorDependency(WorkDependencyRow(
                        id: task.id, title: task.name, status: task.status, kind: .task
                    ))
                }
                .buttonStyle(.link)
            }
        }
    }

    @ViewBuilder
    private var failureBody: some View {
        let failing = failingTask
        if let reason = failing.dispatchFailedReason {
            WorkDispatchFailureBanner(reason: reason, errorText: failing.dispatchFailedError)
        }
        if let text = failureText {
            EngineText(text).font(.caption).foregroundStyle(.secondary)
        }
        HStack {
            Button("Open last transcript") {
                openWindow(id: "transcript-viewer", value: failureTranscript)
            }
            .buttonStyle(.link)
        }
    }

    @ViewBuilder
    private var landedBody: some View {
        if let evidence = projection?.mergeEvidence {
            let timestamp = evidence.mergedAt ?? evidence.observedAt
            let label = evidence.mergedAt != nil ? "Merged" : "Merge observed"
            Text("\(label) \(FriendlyDate.display(timestamp))")
                .font(.callout)
                .help(FriendlyDate.absolute(timestamp) ?? "")
        }
        Text("This attempt is complete. File a follow-up for new work.")
            .font(.caption)
            .foregroundStyle(.secondary)
    }

    @ViewBuilder
    private var commandRow: some View {
        let canMarkDone = root.humanDriven && !["done", "archived"].contains(root.status)
        let commands = (projection?.commands ?? []).filter { ["start", "retry", "park", "edit_brief"].contains($0.kind) }
        if canMarkDone || !commands.isEmpty {
            HStack {
                if canMarkDone {
                    Button {
                        model.moveTask(root.id, to: .done)
                    } label: {
                        Label("Mark Done", systemImage: "checkmark.circle")
                    }
                    .buttonStyle(.borderedProminent)
                    .disabled(context.isReadOnly)
                    .accessibilityIdentifier("navigator-mark-done")
                }
                ForEach(commands, id: \.self) { command in
                    Button(command.kind == "edit_brief" ? "Edit brief" : command.kind.capitalized) {
                        model.performNavigatorCommand(command)
                    }
                    .disabled(context.isReadOnly)
                }
            }
        }
    }
}

extension NavigatorDetailRegistry {
    @MainActor
    static func navigator(workspace: WorkersWorkspaceModel?) -> NavigatorDetailRegistry {
        var registry = NavigatorDetailRegistry()
        registry.register(.activity) { context in
            AnyView(WorkNavigatorActivity(context: context))
        }
        registry.register(.agent) { context in
            AnyView(WorkNavigatorAgent(context: context, workspace: workspace))
        }
        registry.register(.history) { context in
            AnyView(WorkNavigatorHistory(context: context))
        }
        registry.register(.diff) { context in
            AnyView(Group {
                if let url = context.root.prURL {
                    PRDiffView(model: context.model, url: url).id(PRDiffIdentity.canonicalURL(url))
                }
            })
        }
        WorkNavigatorAttention.register(in: &registry)
        WorkNavigatorReview.register(in: &registry)
        return registry
    }
}
