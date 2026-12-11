import AppKit
import Foundation
import SwiftUI
import UpdateCore

/// Quiet fixtures of the work-board search chrome: `--capture-reveal-state=
/// work-search-idle | work-search-filter | work-search-reveal |
/// work-search-agents | work-search-designs | work-search-ideas | work-search-find --capture-to`.
///
/// `work-search-idle` is the board with SwiftUI's toolbar search empty.
/// `work-search-filter` types a short id so the filter banner and matching
/// parent+revision cards are visible (the revision has no matching text).
/// `work-search-reveal` starts from that
/// hiding filter and reveals a non-matching card, which must clear search.
@MainActor
enum BossWorkSearchCapture {
    private static var window: NSWindow?

    static func start(path: String, state: String, updateModel: UpdateModel) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        let model = ChatViewModel(paths: BossEnginePaths.production())
        let now = "2026-05-26T00:00:00Z"
        let product = WorkProduct(
            id: "search-fixture", name: "Search verification", slug: "search-fixture",
            description: "", repoRemoteURL: nil, status: "active", createdAt: now, updatedAt: now
        )
        let project = WorkProject(
            id: "proj-search", productID: product.id, name: "Board search", slug: "board-search",
            description: "", goal: "", status: "active", priority: "medium", createdAt: now, updatedAt: now
        )
        func task(
            _ id: String, _ name: String, shortID: Int, status: String = "todo",
            kind: String = "task", parent: String? = nil
        ) -> WorkTask {
            var task = WorkTask(
                id: id, productID: product.id, projectID: project.id, kind: kind, name: name,
                description: "", status: status, priority: "medium", ordinal: shortID,
                prURL: nil, deletedAt: nil, createdAt: now, updatedAt: now
            )
            task.shortID = shortID
            task.parentTaskId = parent
            return task
        }
        let parent = task("task-parent", "Short-id parent", shortID: 2801, status: "active")
        let revision = task(
            "task-revision", "Improve search ranking", shortID: 2900, status: "active",
            kind: "revision", parent: parent.id
        )
        let unrelated = task("task-unrelated", "Unrelated banana", shortID: 3000, status: "todo")
        let extras = [
            task("task-todo-2", "Write ranking notes", shortID: 3001, status: "todo"),
            task("task-todo-3", "Document the Find shortcut", shortID: 3002, status: "todo"),
            task("task-active-2", "Tune synonym expansion", shortID: 3003, status: "active"),
            task("task-review", "Review the search chrome", shortID: 3004, status: "in_review"),
            task("task-done", "Ship the first filter banner", shortID: 3005, status: "done"),
        ]
        model.products = [product]
        model.selectWorkProduct(product.id)
        model.applyEventForTest(.workTree(
            product: product, projects: [project],
            tasks: [parent, revision, unrelated] + extras, chores: [],
            taskRuntimes: [], dependencies: [], ideas: []
        ))
        model.setNavigationMode(.work, refreshWorkOnEntry: false)
        switch state {
        case "work-search-idle", "work-search-find":
            model.workSearchText = ""
        case "work-search-filter":
            model.workSearchText = "2801"
            precondition(model.visibleWorkItems.contains { $0.id == revision.id })
            precondition(!model.visibleWorkItems.contains { $0.id == unrelated.id })
        case "work-search-reveal":
            model.workSearchText = "2801"
            precondition(!model.visibleWorkItems.contains { $0.id == unrelated.id })
            fputs("Reveal target absent before reveal under query 2801\n", stderr)
            model.revealWorkCard(unrelated.id, productID: product.id)
            precondition(model.workSearchText.isEmpty)
            precondition(model.visibleWorkItems.contains { $0.id == unrelated.id })
        case "work-search-agents", "work-search-designs", "work-search-ideas":
            model.workSearchText = "2801"
            let mode: NavigationMode = state == "work-search-agents" ? .agents
                : state == "work-search-designs" ? .designs : .ideas
            model.setNavigationMode(mode, refreshWorkOnEntry: false)
        default:
            fputs("unknown work-search capture state: \(state)\n", stderr)
            exit(1)
        }
        let captureWindow = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 1500, height: 800),
            styleMask: [.titled, .closable, .resizable], backing: .buffered, defer: false
        )
        captureWindow.title = "Boss [agent capture]"
        captureWindow.contentView = NSHostingView(
            rootView: ContentView().environmentObject(model).environmentObject(updateModel)
        )
        window = captureWindow
        captureWindow.contentView?.layoutSubtreeIfNeeded()
        DispatchQueue.main.asyncAfter(deadline: .now() + max(BossCaptureArgs.shared.captureAfter, 1.0)) {
            captureWindow.contentView?.layoutSubtreeIfNeeded()
            if state == "work-search-find" {
                let event = NSEvent.keyEvent(
                    with: .keyDown, location: .zero, modifierFlags: .command,
                    timestamp: 0, windowNumber: captureWindow.windowNumber,
                    context: nil, characters: "f", charactersIgnoringModifiers: "f",
                    isARepeat: false, keyCode: 3
                )!
                precondition(captureWindow.performKeyEquivalent(with: event), "Find shortcut was not handled")
            }
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.5) {
                finishCapture(captureWindow, path: path, state: state)
            }
        }
    }

    static func verifyToolbar(_ window: NSWindow, mode: NavigationMode) {
        let identifiers = window.toolbar?.items.map(\.itemIdentifier.rawValue) ?? []
        let toggles = identifiers.filter { $0.contains("boss.sidebarToggle") }
        precondition(toggles.count == 1,
                     "Unexpected sidebar toggle count on \(mode): \(identifiers)")
        precondition(!identifiers.contains("com.apple.SwiftUI.navigationSplitView.toggleSidebar"),
                     "Automatic duplicate sidebar toggle remains")
        let items = window.toolbar!.items
        let toggleIndex = items.firstIndex { $0.itemIdentifier.rawValue.contains("boss.sidebarToggle") }!
        precondition(items[..<toggleIndex].allSatisfy {
            $0.itemIdentifier == .space || $0.itemIdentifier == .flexibleSpace
                || $0.itemIdentifier.rawValue.contains("trackingSeparator")
        }, "Sidebar toggle must be the first toolbar control: \(identifiers)")
        precondition(identifiers.contains("com.apple.SwiftUI.search") == (mode == .work),
                     "Work search must appear only on Work")
        fputs("Verified \(mode) toolbar: \(toggles.count) sidebar toggles; search \(mode == .work)\n", stderr)
    }

    static func pressSidebarToggle(_ window: NSWindow) {
        let item = window.toolbar!.items.first { $0.itemIdentifier.rawValue.contains("boss.sidebarToggle") }!
        func property(_ name: String, of node: NSObject) -> Any? {
            let selector = NSSelectorFromString(name)
            return node.responds(to: selector) ? node.perform(selector)?.takeUnretainedValue() : nil
        }
        func button(in element: Any) -> NSObject? {
            guard let node = element as? NSObject else { return nil }
            if property("accessibilityRole", of: node) as? String == NSAccessibility.Role.button.rawValue {
                return node
            }
            let children = (property("accessibilityChildren", of: node) as? [Any] ?? [])
                + ((node as? NSView)?.subviews ?? [])
            return children.lazy.compactMap { button(in: $0) }.first
        }
        guard let control = item.view.flatMap({ button(in: $0) }) else {
            fputs("Sidebar toolbar target: \(String(describing: item.target)); action: \(String(describing: item.action)); children: \(String(describing: item.view?.accessibilityChildren()))\n", stderr)
            preconditionFailure("Sidebar toolbar item must expose an accessible button")
        }
        let press = NSSelectorFromString("accessibilityPerformPress")
        precondition(control.responds(to: press))
        typealias Press = @convention(c) (AnyObject, Selector) -> Bool
        let performPress = unsafeBitCast(control.method(for: press), to: Press.self)
        precondition(performPress(control, press))
    }

    private static func finishCapture(_ captureWindow: NSWindow, path: String, state: String) {
        let mode: NavigationMode = state == "work-search-agents" ? .agents
            : state == "work-search-designs" ? .designs : state == "work-search-ideas" ? .ideas : .work
        verifyToolbar(captureWindow, mode: mode)
        if state == "work-search-find" {
            guard let editor = captureWindow.firstResponder as? NSTextView,
                  let field = editor.delegate as? NSSearchField,
                  field.placeholderString == "Search tasks…" else {
                fputs("Find did not focus the toolbar search field\n", stderr)
                exit(1)
            }
            fputs("Command-F focused the toolbar search field\n", stderr)
        }
        do {
            try BossWindowCapture.captureWindow(captureWindow, to: path)
            NSApp.terminate(nil)
        } catch {
            fputs("work-search capture failed: \(error)\n", stderr)
            exit(1)
        }
    }
}
