import SwiftUI

/// Headless component-capture scene for a kanban card whose prerequisite lives
/// in another product (not loaded in the local work tree).
///
/// Renders the real `WorkBoardCardView` (built via `ChatViewModel.workCardSnapshot`)
/// alongside the real `WorkDependenciesSection` in both `blocked` and `satisfied`
/// states so reviewers can inspect the card subtitle, chain badge, and
/// dependency status pills without building or launching `Boss.app`.
@MainActor
enum CrossProductDependencyComponentScene {
    static let defaultSize = CGSize(width: 420, height: 340)

    static let supportedStates = [
        "blocked",
        "satisfied",
    ]

    static let scene = ComponentCaptureScene(
        name: "cross-product-dependency",
        summary: "Kanban card with a prerequisite in another product (blocked and satisfied)",
        defaultSize: defaultSize,
        states: supportedStates,
        makeView: { context in
            let state = context.state ?? "blocked"
            return AnyView(makeView(state: state))
        }
    )

    static func makeView(state: String) -> some View {
        let isSatisfied = state == "satisfied"
        let model = ComponentCaptureContext.makeDisconnectedModel()

        let bossProduct = WorkProduct(
            id: "prod_boss",
            name: "Boss",
            slug: "boss",
            description: "Boss orchestrator",
            repoRemoteURL: "https://github.com/spinyfin/mono.git",
            status: "active",
            createdAt: "2026-12-01T00:00:00Z",
            updatedAt: "2026-12-01T00:00:00Z"
        )
        let project = WorkProject(
            id: "proj_cutover",
            productID: bossProduct.id,
            name: "Cache Cutover",
            slug: "cache-cutover",
            description: "",
            goal: "Switch workers to the new cache cluster",
            status: "active",
            priority: "high",
            createdAt: "2026-12-01T00:00:00Z",
            updatedAt: "2026-12-01T00:00:00Z",
            shortID: 7
        )
        // Dependent task in `boss`; its prerequisite lives in `nativelink`,
        // whose work tree is intentionally NOT loaded in `model`.
        var dependent = WorkTask(
            id: "task_boss_cutover",
            productID: bossProduct.id,
            projectID: project.id,
            kind: "project_task",
            name: "Cut over workers to new cache endpoint",
            description: "Point Boss build workers at the upgraded NativeLink endpoint.",
            status: isSatisfied ? "todo" : "blocked",
            priority: "high",
            ordinal: 1,
            prURL: nil,
            deletedAt: nil,
            createdAt: "2026-12-10T10:00:00Z",
            updatedAt: "2026-12-16T10:00:00Z",
            lastStatusActor: "engine",
            blockedReason: isSatisfied ? nil : "dependency",
            shortID: 14,
            autostart: true
        )
        dependent.blockedDetail = nil

        model.products = [bossProduct]
        model.selectedWorkProductID = bossProduct.id
        model.projectsByProductID = [bossProduct.id: [project]]
        model.tasksByProjectID = [project.id: [dependent]]

        // Parse through the real wire parser so before/after captures reflect
        // the exact decoding path used for live `work_tree` payloads.
        let wireEdge: [String: Any] = [
            "dependent_id": dependent.id,
            "prerequisite_id": "task_nativelink_cache",
            "relation": "blocks",
            "created_at": "2026-12-15T12:00:00Z",
            "prerequisite": [
                "id": "task_nativelink_cache",
                "short_id": 42,
                "product_slug": "nativelink",
                "kind": "chore",
                "name": "Upgrade cache deployment",
                "relation": "blocks",
                "status": isSatisfied ? "done" : "active",
            ],
        ]
        if let edge = model.engine.parseWorkItemDependency(wireEdge) {
            model.dependenciesByProductID = [bossProduct.id: [edge]]
        }
        model.invalidateWorkCache(.all)

        let snapshot = model.workCardSnapshot(
            for: dependent,
            column: .backlog,
            isSelected: false,
            isFrontierHighlighted: false,
            boardStyle: .elevated,
            liveState: nil
        )

        return VStack(alignment: .leading, spacing: 16) {
            Text(isSatisfied ? "Cross-product prerequisite satisfied" : "Blocked by cross-product prerequisite")
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)
                .textCase(.uppercase)

            WorkBoardCardView(
                snapshot: snapshot,
                onFocusAgent: { _ in },
                onOpenTerminal: {}
            )

            Divider()

            WorkDependenciesSection(model: model, taskID: dependent.id)
        }
        .padding(20)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .background(Color(nsColor: .windowBackgroundColor))
    }
}
