import AppKit
import SwiftUI
import UpdateCore

/// The whole main window, to compare where the work navigator sits:
/// `--capture-reveal-state=navigator-sidebar-expanded |
/// navigator-sidebar-collapsed | navigator-sidebar-kanban |
/// navigator-sidebar-maximized | navigator-sidebar-kanban-maximized |
/// navigator-sidebar-maximized-open | navigator-sidebar-kanban-maximized-open --capture-to`.
@MainActor
enum BossNavigatorSidebarCapture {
    private static var window: NSWindow?

    static func start(path: String, state: String, updateModel: UpdateModel) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        let model = makeModel()
        let isKanban = state.contains("kanban")
        let isMaximized = state.contains("maximized")
        let showsOpenMenu = state.hasSuffix("-open")
        // The capture defaults suite is shared between runs, so set both
        // persisted layout choices explicitly.
        model.setWorkViewMode(isKanban ? .kanban : .navigator)
        model.isWorkSidebarHidden = false
        if model.navigator.mode == .navigator {
            model.selectWorkCard("ready-1")
            model.selectNavigatorRoot("ready-1")
        }
        model.presentationUpdates.flush()

        let args = BossCaptureArgs.shared
        args.applyAppearanceIfRequested()
        let size = args.captureSize ?? CGSize(width: 1500, height: 820)
        let captureWindow = NSWindow(
            contentRect: NSRect(origin: .zero, size: size),
            styleMask: [.titled, .closable, .resizable], backing: .buffered, defer: false
        )
        captureWindow.title = "Boss [agent capture]"
        if let appearance = args.nsAppearance { captureWindow.appearance = appearance }
        let baseContent = ContentView(isWindowFullScreenOverride: isMaximized)
            .environmentObject(model)
            .environmentObject(updateModel)
        // `cacheDisplay` cannot capture a separate AppKit popover window
        // without presenting it on screen, so `-open` states overlay the real
        // menu directly beneath the toolbar-strip picker.
        let content: AnyView
        if showsOpenMenu {
            content = AnyView(
                baseContent.overlay(alignment: .topLeading) {
                    WorkSwitcherMenu(model: model, productsOnly: isKanban, dismiss: {})
                        .background(Color(nsColor: .windowBackgroundColor), in: RoundedRectangle(cornerRadius: 10))
                        .overlay(RoundedRectangle(cornerRadius: 10).stroke(.gray.opacity(0.3)))
                        .shadow(radius: 8, y: 2)
                        .padding(.leading, 8)
                        .padding(.top, 52)
                }
            )
        } else {
            content = AnyView(baseContent)
        }
        captureWindow.contentView = NSHostingView(rootView: content)
        window = captureWindow
        captureWindow.contentView?.layoutSubtreeIfNeeded()
        DispatchQueue.main.asyncAfter(deadline: .now() + max(args.captureAfter, 1.5)) {
            // Mounting starts a connect attempt that cannot succeed here.
            model.isConnected = true
            model.presentationUpdates.flush()
            // AppKit may restore a narrower saved column width; pin the
            // project navigator's ideal width, without saving it anywhere.
            if let split = outermostSplitView(captureWindow.contentView) {
                split.autosaveName = nil
                split.setPosition(280, ofDividerAt: 0)
            }
            // Collapse through the toolbar button, the way a person does.
            if state == "navigator-sidebar-collapsed" {
                BossWorkSearchCapture.pressSidebarToggle(captureWindow)
                precondition(model.isWorkSidebarHidden, "Sidebar toggle did not collapse the sidebar")
            }
            DispatchQueue.main.asyncAfter(deadline: .now() + 1.0) {
                captureWindow.contentView?.layoutSubtreeIfNeeded()
                BossWorkSearchCapture.verifyToolbar(captureWindow, mode: .work)
                do {
                    try BossWindowCapture.captureWindow(captureWindow, to: path)
                    NSApp.terminate(nil)
                } catch {
                    fputs("navigator sidebar capture failed: \(error)\n", stderr)
                    exit(1)
                }
            }
        }
    }

    private static func outermostSplitView(_ view: NSView?) -> NSSplitView? {
        var queue = view.map { [$0] } ?? []
        while !queue.isEmpty {
            let next = queue.removeFirst()
            if let split = next as? NSSplitView, split.isVertical, split.arrangedSubviews.count > 1 {
                return split
            }
            queue.append(contentsOf: next.subviews)
        }
        return nil
    }

    private static func makeModel() -> ChatViewModel {
        let model = ChatViewModel(paths: BossEnginePaths.production())
        let now = "2026-12-01T00:00:00Z"
        let product = WorkProduct(
            id: "sidebar-fixture", name: "Mono", slug: "mono", description: "",
            repoRemoteURL: nil, status: "active", createdAt: now, updatedAt: now
        )
        let extraProducts = [
            WorkProduct(
                id: "sidebar-fixture-boss", name: "Boss", slug: "boss", description: "",
                repoRemoteURL: nil, status: "active", createdAt: now, updatedAt: now
            ),
            WorkProduct(
                id: "sidebar-fixture-cube", name: "Cube", slug: "cube", description: "",
                repoRemoteURL: nil, status: "active", createdAt: now, updatedAt: now
            ),
        ]
        let projects = [("proj-lint", "Faster lint checks"), ("proj-cache", "Remote cache health")].map {
            WorkProject(
                id: $0.0, productID: product.id, name: $0.1, slug: $0.0, description: "", goal: "",
                status: "active", priority: "medium", createdAt: now, updatedAt: now
            )
        }
        let specs: [(id: String, name: String, status: String, section: String)] = [
            ("ready-1", "Cache the file list between checks", "in_review", "ready"),
            ("ready-2", "Report the slowest rule in the summary", "in_review", "ready"),
            ("working-1", "Add a retry around artifact upload", "active", "working"),
            ("attention-1", "Repair cache invalidation on Linux", "in_review", "needs_attention"),
            ("backlog-1", "Document the remote cache settings", "todo", "backlog"),
            ("backlog-2", "Remove the unused compatibility shim", "todo", "backlog"),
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
                    "revisions": ["open": 0, "total": 0],
                ] as [String: Any],
            ])
            return task
        }
        model.products = [product] + extraProducts
        model.selectWorkProduct(product.id)
        model.applyEventForTest(.workTree(
            product: product, projects: projects, tasks: tasks, chores: [],
            taskRuntimes: [], dependencies: [], ideas: []
        ))
        model.setNavigationMode(.work, refreshWorkOnEntry: false)
        return model
    }
}
