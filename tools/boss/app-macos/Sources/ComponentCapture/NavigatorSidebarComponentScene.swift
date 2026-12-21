import SwiftUI

/// Isolated component captures for Navigator and Kanban sidebar chrome
/// (default 280pt width) and the shared product/project switcher menu.
@MainActor
enum NavigatorSidebarComponentScene {
    static let scene = ComponentCaptureScene(
        name: "navigator-sidebar",
        summary: "Navigator and Kanban sidebars plus the shared product/project switcher",
        defaultSize: CGSize(width: 280, height: 620),
        states: [
            "navigator-list",
            "kanban-sidebar",
            "switcher-button",
            "switcher-menu",
            "products-only-menu",
        ]
    ) { context in
        switch context.state ?? "navigator-list" {
        case "kanban-sidebar":
            return AnyView(KanbanSidebarCaptureHost(model: makeKanbanModel()))
        case "switcher-button":
            return AnyView(SwitcherButtonCaptureHost(model: makeSwitcherModel()))
        case "switcher-menu":
            return AnyView(SwitcherMenuCaptureHost(model: makeSwitcherModel(), productsOnly: false))
        case "products-only-menu":
            return AnyView(SwitcherMenuCaptureHost(model: makeSwitcherModel(), productsOnly: true))
        default:
            return AnyView(NavigatorListCaptureHost(model: makeNavigatorModel()))
        }
    }

    private static func makeNavigatorModel() -> ChatViewModel {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        let now = "2026-12-01T00:00:00Z"
        let product = WorkProduct(
            id: "prod-mono", name: "Mono", slug: "mono", description: "",
            repoRemoteURL: nil, status: "active", createdAt: now, updatedAt: now
        )
        let projects = [
            WorkProject(
                id: "proj-lint", productID: product.id, name: "Lint", slug: "lint",
                description: "", goal: "", status: "active", priority: "medium",
                createdAt: now, updatedAt: now
            ),
            WorkProject(
                id: "proj-cache", productID: product.id, name: "Cache", slug: "cache",
                description: "", goal: "", status: "active", priority: "medium",
                createdAt: now, updatedAt: now
            ),
        ]
        let specs: [(id: String, name: String, status: String, section: String, openRevs: Int)] = [
            ("ready-1", "Cache the file list between checks", "in_review", "ready", 2),
            ("ready-2", "Report the slowest rule in summary", "in_review", "ready", 0),
            ("working-1", "Add a retry around artifact upload", "active", "working", 1),
            ("attention-1", "Repair cache invalidation on Linux", "in_review", "needs_attention", 0),
            ("backlog-1", "Document the remote cache settings", "todo", "backlog", 0),
            ("backlog-2", "Remove the unused compatibility shim", "todo", "backlog", 0),
        ]
        let tasks = specs.enumerated().map { index, spec -> WorkTask in
            var task = WorkTask(
                id: spec.id, productID: product.id, projectID: projects[index % projects.count].id,
                kind: "task", name: spec.name, description: "Brief for \(spec.name).",
                status: spec.status, priority: "medium", ordinal: index, prURL: nil, deletedAt: nil,
                createdAt: now, updatedAt: now
            )
            task.shortID = 4100 + index
            task.navigator = NavigatorProjection.parse([
                "version": 1, "root_task_id": spec.id, "root": [
                    "section": spec.section, "sort_key": "\(index)", "default_detail": "description",
                    "reason": ["type": "active"], "reason_label": "Ready",
                    "revisions": ["open": spec.openRevs, "total": spec.openRevs],
                ] as [String: Any],
            ])
            return task
        }
        model.isConnected = true
        model.products = [product]
        model.selectWorkProduct(product.id)
        model.applyEventForTest(.workTree(
            product: product, projects: projects, tasks: tasks, chores: [],
            taskRuntimes: [], dependencies: [], ideas: []
        ))
        model.setWorkViewMode(.navigator)
        model.selectWorkCard("ready-1")
        model.selectNavigatorRoot("ready-1")
        model.presentationUpdates.flush()
        return model
    }

    private static func makeSwitcherModel() -> ChatViewModel {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        let now = "2026-12-01T00:00:00Z"
        let products = (1...9).map { index in
            WorkProduct(
                id: "prod-\(index)", name: "Product \(index)", slug: "product-\(index)",
                description: "", repoRemoteURL: nil, status: "active",
                createdAt: now, updatedAt: now
            )
        }
        var project = WorkProject(
            id: "proj-1", productID: "prod-1", name: "Navigator Polish", slug: "navigator-polish",
            description: "", goal: "", status: "active", priority: "medium",
            createdAt: now, updatedAt: now
        )
        project.designDocPath = "docs/designs/navigator.md"
        model.isConnected = true
        model.products = products
        model.selectWorkProduct("prod-1")
        model.projectsByProductID["prod-1"] = [project]
        model.selectedProjectFilterIDs = [project.id]
        model.setWorkViewMode(.navigator)
        model.presentationUpdates.flush()
        return model
    }

    private static func makeKanbanModel() -> ChatViewModel {
        let model = makeSwitcherModel()
        let now = "2026-12-01T00:00:00Z"
        let projects = [
            WorkProject(
                id: "proj-1", productID: "prod-1", name: "Navigator Polish", slug: "navigator-polish",
                description: "", goal: "", status: "active", priority: "medium",
                createdAt: now, updatedAt: now
            ),
            WorkProject(
                id: "proj-2", productID: "prod-1", name: "Board Performance", slug: "board-performance",
                description: "", goal: "", status: "active", priority: "medium",
                createdAt: now, updatedAt: now
            ),
            WorkProject(
                id: "proj-3", productID: "prod-1", name: "Review Workflow", slug: "review-workflow",
                description: "", goal: "", status: "active", priority: "medium",
                createdAt: now, updatedAt: now
            ),
        ]
        model.projectsByProductID["prod-1"] = projects
        model.selectedProjectFilterIDs = [projects[0].id]
        model.setWorkViewMode(.kanban)
        model.presentationUpdates.flush()
        return model
    }
}

private struct NavigatorListCaptureHost: View {
    let model: ChatViewModel
    @FocusState private var focus: NavigatorFocus?

    var body: some View {
        WorkNavigatorSidebar(model: model, focus: $focus)
            .equatable()
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .background(Color(nsColor: .windowBackgroundColor))
    }
}

private struct SwitcherMenuCaptureHost: View {
    let model: ChatViewModel
    var productsOnly: Bool = false

    var body: some View {
        WorkSwitcherMenu(model: model, productsOnly: productsOnly) {}
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .top)
            .background(Color(nsColor: .windowBackgroundColor))
    }
}

private struct SwitcherButtonCaptureHost: View {
    let model: ChatViewModel

    var body: some View {
        HStack {
            WorkSwitcherToolbar(model: model)
            Spacer()
        }
        .padding(12)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .background(Color(nsColor: .windowBackgroundColor))
    }
}

private struct KanbanSidebarCaptureHost: View {
    let model: ChatViewModel

    var body: some View {
        WorkSidebarView(model: model)
            .equatable()
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .background(Color(nsColor: .windowBackgroundColor))
    }
}
