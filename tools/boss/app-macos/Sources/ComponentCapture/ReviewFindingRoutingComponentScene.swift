import SwiftUI

@MainActor
enum ReviewFindingRoutingComponentScene {
    static let scene = ComponentCaptureScene(
        name: "review-finding-routing",
        summary: "Non-blocking review findings popover and reader",
        defaultSize: CGSize(width: 1180, height: 800),
        states: ["single", "multiple", "empty", "partial", "followup", "revision", "error", "disabled", "loading"],
        makeView: { context in
            let count = context.state == "single" ? 1 : context.state == "empty" ? 0 : 4
            let markdown = (0..<count).map { index in
                "## Finding \(index + 1): Cover reconnect behavior\n\nSeverity: low · Confidence: high\n\nFile: Sources/Connection.swift\n\nAdd coverage for a connection dropping while an action is pending, so the control remains usable after reconnecting."
            }.joined(separator: "\n\n")
            var task = WorkTask(
                id: "review-fixture", productID: "fixture", projectID: nil, kind: "chore",
                name: "Keep review actions available", description: "", status: "in_review",
                priority: "medium", ordinal: 0, prURL: "https://github.com/spinyfin/mono/pull/4926",
                deletedAt: nil, createdAt: "", updatedAt: ""
            )
            task.aiReviewState = "reviewed_all_clear"
            task.aiReviewBadge = AIReviewBadgePresentation(
                label: "AI review", systemImage: "text.bubble",
                tooltip: "AI review reported findings but did not require a revision. Read the findings before merging.",
                findingsMarkdown: markdown, findingCount: count
            )
            let store = ReviewFindingRoutingStore()
            var findings = (0..<count).map { index in
                SelectableReviewFinding(id: "finding-\(index)", category: "coverage", confidence: "high",
                    detail: "Add coverage for a connection dropping while an action is pending, so the control remains usable after reconnecting.",
                    file: "Sources/Connection.swift", severity: "low", title: "Cover reconnect behavior \(index + 1)",
                    location: nil, route: nil)
            }
            var destinations: [ReviewFindingDestination] = []
            if ["partial", "followup", "revision"].contains(context.state ?? "") {
                let action: ReviewFindingAction = context.state == "revision" ? .fixInPr : .followUpAfterMerge
                let routedCount = context.state == "partial" ? 2 : count
                destinations = [.init(workItemId: "destination", action: action,
                    findingIds: Array(findings.prefix(routedCount).map(\.id)), kind: action == .fixInPr ? "revision" : "chore",
                    status: "todo", title: "Cover reconnect behavior")]
                for index in 0..<routedCount {
                    findings[index].route = .init(destinationTaskId: "destination", action: action,
                        destinationStatus: "todo", destinationTitle: "Cover reconnect behavior")
                }
                task.aiReviewBadge = AIReviewBadgePresentation(
                    label: context.state == "partial" ? "AI review: 2 remaining (2 routed)"
                        : action == .fixInPr ? "AI review: 4 findings sent to revision" : "AI review: 4 findings queued as follow-up",
                    systemImage: "checkmark.circle", tooltip: "Findings have been routed to work you can open below.",
                    findingCount: count,
                    nonBlockingRouting: .init(verdictId: "verdict", headSha: "head", remainingCount: count - routedCount,
                        routedCount: routedCount, totalCount: count, destinations: destinations)
                )
            }
            let snapshotData = ReviewFindingsSnapshot(workItemId: task.id, verdictId: "verdict", headSha: "head",
                prUrl: task.prURL, routingEnabled: context.state != "disabled", findings: findings, destinations: destinations)
            var session = ReviewFindingRoutingStore.Session(workItemId: task.id, productId: task.productID, snapshot: snapshotData)
            session.selected = session.eligibleIds
            if context.state == "error" {
                session.error = "The pull request changed since this review. Reload the findings before trying again."
                session.needsRefresh = true
            }
            if context.state == "loading" { session.requestId = "loading"; session.snapshot = nil }
            store.sessions[task.id] = session
            let snapshot = WorkCardSnapshot.build(task: task, context: WorkCardSnapshotContext(column: .review))
            return AnyView(HStack(alignment: .top, spacing: 16) {
                WorkCardStatusPopoverContent(status: snapshot.statuses.first { $0.id == .aiReview }!, onRevealFindings: {},
                    onRouteFindings: session.eligibleIds.isEmpty ? nil : { _ in })
                ReviewFindingSheet(store: store, workItemId: task.id, onRoute: { _ in }, onReload: {}, onOpenItem: { _ in }, onClose: {})
            }
            .padding(20)
            .frame(width: context.size.width, height: context.size.height)
            .background(Color(nsColor: .windowBackgroundColor)))
        }
    )
}
