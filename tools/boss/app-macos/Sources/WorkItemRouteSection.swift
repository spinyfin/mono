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
            model.executionRoutes[execution.id]?.loading == true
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
    }

    private var content: some View {
        VStack(alignment: .leading, spacing: 8) {
            header
            if let message = routeError {
                Label(message, systemImage: "exclamationmark.triangle.fill")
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
        .onAppear { request() }
        .onChange(of: workItemId) { _, _ in request() }
        .onChange(of: model.isConnected) { _, connected in
            if connected { request() }
        }
        .onChange(of: executions.map(\.id)) { _, _ in
            model.requestWorkItemRoutes(workItemId: workItemId)
        }
    }

    private var header: some View {
        FullRowDisclosureHeader(isExpanded: $detailsExpanded) {
            Text("Route").font(.headline)
            Text(compactSummary)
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
        if lines.count == 1 {
            if let note = lines[0].note {
                return "\(lines[0].text) · \(note)"
            }
            return lines[0].text
        }
        return "\(lines.count) executions"
    }

    @ViewBuilder
    private var expandedContent: some View {
        VStack(alignment: .leading, spacing: 6) {
            if lines.isEmpty, !anyLoading, routeError == nil {
                Text("No routing decisions recorded for these executions.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            ForEach(lines) { line in
                VStack(alignment: .leading, spacing: 2) {
                    Text(line.text)
                        .font(.callout)
                    if let note = line.note {
                        Text(note)
                            .font(.caption)
                            .foregroundStyle(.orange)
                    }
                }
                .accessibilityIdentifier("work-item-route-line-\(line.id)")
            }
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color.secondary.opacity(0.08), in: RoundedRectangle(cornerRadius: 8))
    }

    private func request() {
        model.requestWorkItemRoutes(workItemId: workItemId)
    }
}

struct WorkItemRouteLine: Equatable, Identifiable, Sendable {
    var id: String
    var text: String
    var note: String?

    static func lines(
        executions: [ExecutionVM],
        routes: [String: RouteDecisionSessionState]
    ) -> [WorkItemRouteLine] {
        executions.map { execution in
            let latest = routes[execution.id]?.report.flatMap { RouteFormatter.latestPerExecution($0).first }
            if let latest {
                let kind = RouteFormatter.executionKindLabel(execution.kind)
                return WorkItemRouteLine(
                    id: execution.id,
                    text: "\(kind): \(RouteFormatter.summaryLine(latest))",
                    note: RouteFormatter.disagreementNote(latest)
                )
            }
            if routes[execution.id]?.loading == true {
                return WorkItemRouteLine(id: execution.id, text: "\(RouteFormatter.executionKindLabel(execution.kind)): Loading", note: nil)
            }
            if let error = routes[execution.id]?.error {
                return WorkItemRouteLine(id: execution.id, text: "\(RouteFormatter.executionKindLabel(execution.kind)): \(error)", note: nil)
            }
            return WorkItemRouteLine(
                id: execution.id,
                text: "\(RouteFormatter.executionKindLabel(execution.kind)): No route recorded",
                note: nil
            )
        }
    }
}

private struct WorkItemRouteValue: Equatable {
    let executionCount: Int
    let lines: [WorkItemRouteLine]
    let loading: Bool
    let error: String?
    let connected: Bool
}
