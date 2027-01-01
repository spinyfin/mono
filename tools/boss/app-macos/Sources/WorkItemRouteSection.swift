import SwiftUI

enum WorkItemRouteDetailsPreference {
    static let key = "workItemRouteDetailsExpanded"
    static let defaultExpanded = false
}

/// One line per execution's latest routing decision, shown beside the work
/// item's cost section.
struct WorkItemRouteSection: View {
    let model: ChatViewModel
    let workItemId: String

    @AppStorage(WorkItemRouteDetailsPreference.key, store: BossDefaults.store)
    private var detailsExpanded = WorkItemRouteDetailsPreference.defaultExpanded

    @State private var consumer = WorkItemRouteConsumer()

    private var executions: [ExecutionVM] {
        model.executionsByTaskID[workItemId] ?? []
    }

    private var loadError: String? {
        model.executionsLoadFailureByTaskID[workItemId]
    }

    private var lines: [WorkItemRouteLine] {
        WorkItemRouteLine.lines(executions: executions, routes: model.executionRoutes)
    }

    private var anyLoading: Bool {
        let loadingRoutes = executions.contains { execution in
            let state = model.executionRoutes[execution.id]
            return state?.loading == true && state?.report == nil
        }
        let waitingForExecutions = model.executionsByTaskID[workItemId] == nil
            && loadError == nil
            && model.isConnected
        return loadingRoutes || waitingForExecutions
    }

    private var routeError: String? {
        if let loadError { return loadError }
        return executions.compactMap { model.executionRoutes[$0.id]?.error }.first
    }

    var body: some View {
        WorkPresentationContent(model: model, read: {
            WorkItemRouteValue(
                executionCount: executions.count,
                lines: lines,
                loading: anyLoading,
                error: routeError,
                connected: model.isConnected
            )
        }) { _ in content }
        .id(workItemId)
        .onAppear { consumer.update(workItemId: workItemId, model: model) }
        .onChange(of: workItemId) { _, next in consumer.update(workItemId: next, model: model) }
        .onDisappear { consumer.update(workItemId: nil, model: model) }
    }

    private var content: some View {
        VStack(alignment: .leading, spacing: 8) {
            header
            if let message = routeError {
                Label { EngineText(message) } icon: { Image(systemName: "exclamationmark.triangle.fill") }
                    .font(.caption)
                    .foregroundStyle(.orange)
                    .accessibilityIdentifier("work-item-route-error")
            }
            if detailsExpanded {
                expandedContent
            } else if anyLoading {
                ProgressView().controlSize(.small)
            } else if !model.isConnected, lines.isEmpty {
                Text("Waiting for engine connection…")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
        .accessibilityIdentifier("work-item-route-section")
        .onChange(of: model.isConnected) { _, connected in
            if connected { model.requestWorkItemRoutes(workItemId: workItemId) }
        }
    }

    private var header: some View {
        FullRowDisclosureHeader(isExpanded: $detailsExpanded) {
            Text("Route").font(.headline)
            EngineText(compactSummary, timestamp: lines.count == 1 ? lines.first?.nextEligibleAt : nil)
                .font(.callout)
                .foregroundStyle(.secondary)
                .lineLimit(1)
                .truncationMode(.tail)
        }
        .accessibilityLabel("Route details")
        .help(detailsExpanded ? "Hide route details" : "Show route details")
        .accessibilityIdentifier("work-item-route-disclosure")
    }

    private var compactSummary: String {
        if !model.isConnected, lines.isEmpty { return "Offline" }
        if anyLoading, lines.isEmpty { return "Loading" }
        if routeError != nil, lines.isEmpty { return "Could not load" }
        if lines.isEmpty { return "No decisions" }
        return WorkItemRouteLine.collapsedSummary(lines)
    }

    @ViewBuilder
    private var expandedContent: some View {
        CappedContentHeightLayout(maxHeight: 240) {
            ScrollView {
                VStack(alignment: .leading, spacing: 6) {
                    if lines.isEmpty, !anyLoading, routeError == nil {
                        Text("No routing decisions recorded for these executions.")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                    ForEach(lines) { line in
                        VStack(alignment: .leading, spacing: 2) {
                            EngineText(line.text, timestamp: line.nextEligibleAt)
                                .font(.callout)
                            if let note = line.note {
                                EngineText(note)
                                    .font(.caption)
                                    .foregroundStyle(.orange)
                            }
                        }
                        .accessibilityIdentifier("work-item-route-line-\(line.id)")
                    }
                }
            }
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color.secondary.opacity(0.08), in: RoundedRectangle(cornerRadius: 8))
    }
}

/// Gives a vertical scroll view the height of its content, up to `maxHeight`.
/// `.frame(maxHeight:)` would instead take all the height offered up to the
/// cap, leaving blank space under a short list.
private struct CappedContentHeightLayout: Layout {
    let maxHeight: CGFloat

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        guard let scrollView = subviews.first else { return .zero }
        // An unspecified height makes a scroll view report its content height.
        let content = scrollView.sizeThatFits(ProposedViewSize(width: proposal.width, height: nil))
        let height = min(content.height, maxHeight, proposal.height ?? maxHeight)
        return CGSize(width: proposal.width ?? content.width, height: height)
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        subviews.first?.place(at: bounds.origin, proposal: ProposedViewSize(bounds.size))
    }
}

struct WorkItemRouteLine: Equatable, Identifiable, Sendable {
    var id: String
    var text: String
    var note: String?
    /// The shown decision is a shadow one, which did not change the launch.
    var shadow = false
    var nextEligibleAt: Int64? = nil

    static func collapsedSummary(_ lines: [WorkItemRouteLine]) -> String {
        if lines.count == 1 {
            if let note = lines[0].note {
                return "\(lines[0].text) · \(note)"
            }
            return lines[0].text
        }
        let shadow = lines.filter(\.shadow).count
        if shadow == 0 { return "\(lines.count) executions" }
        if shadow == lines.count { return "\(lines.count) executions · shadow, not applied" }
        return "\(lines.count) executions · \(shadow) shadow, not applied"
    }

    static func lines(
        executions: [ExecutionVM],
        routes: [String: RouteDecisionSessionState]
    ) -> [WorkItemRouteLine] {
        executions.map { execution in
            let latest = routes[execution.id]?.report.flatMap { RouteFormatter.latestPerExecution($0).first }
            if let latest {
                let kind = execution.kindLabel
                let shadow = RouteFormatter.isShadow(latest)
                let head = shadow ? "\(kind) (shadow, not applied)" : kind
                return WorkItemRouteLine(
                    id: execution.id,
                    text: "\(head): \(RouteFormatter.summaryLine(latest))",
                    note: RouteFormatter.disagreementNote(latest),
                    shadow: shadow,
                    nextEligibleAt: latest.nextEligibleAt
                )
            }
            if routes[execution.id]?.loading == true, routes[execution.id]?.report == nil {
                return WorkItemRouteLine(id: execution.id, text: "\(execution.kindLabel): Loading", note: nil)
            }
            if let error = routes[execution.id]?.error {
                return WorkItemRouteLine(id: execution.id, text: "\(execution.kindLabel): \(error)", note: nil)
            }
            return WorkItemRouteLine(
                id: execution.id,
                text: "\(execution.kindLabel): No route recorded",
                note: nil
            )
        }
    }
}

/// Tracks which work item this section instance has registered.
@MainActor
final class WorkItemRouteConsumer {
    private let token = UUID()
    private var registered: String?

    func update(workItemId: String?, model: ChatViewModel) {
        guard workItemId != registered else { return }
        if let registered { model.endRouteConsumer(workItemId: registered, token: token) }
        registered = workItemId
        if let workItemId { model.beginRouteConsumer(workItemId: workItemId, token: token) }
    }
}

private struct WorkItemRouteValue: Equatable {
    let executionCount: Int
    let lines: [WorkItemRouteLine]
    let loading: Bool
    let error: String?
    let connected: Bool
}
