import AppKit
import SwiftUI
import UpdateCore

/// Quiet rendering of both real diff surfaces from a saved RPC-shaped payload.
/// --capture-reveal-state=pr-diff-tab or pr-diff-window and --capture-diff-json=<path>.
/// Optional --capture-diff-state=empty|error|loading|omitted|oversized|single exercises edge states.
@MainActor
enum BossPRDiffCapture {
    private static var window: NSWindow?
    private static var reader: PRDiffReader?
    private static var pending: [(path: String, surface: String, mode: String?)] = []

    static func start(path: String, state: String, updateModel: UpdateModel) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        if CommandLine.arguments.contains("--capture-diff-suite") {
            let prefix = String(path.dropLast(4))
            pending = ["tab", "window"].flatMap { surface in
                [nil, "single", "empty", "error", "loading", "omitted", "oversized"].map { mode in
                    ("\(prefix)-\(surface)-\(mode ?? "files").png", "pr-diff-\(surface)", mode)
                }
            }
            captureNext(updateModel: updateModel)
        } else {
            let mode = CommandLine.arguments.first { $0.hasPrefix("--capture-diff-state=") }
                .map { String($0.dropFirst("--capture-diff-state=".count)) }
            render(path: path, state: state, mode: mode, updateModel: updateModel)
        }
    }

    private static func captureNext(updateModel: UpdateModel) {
        guard !pending.isEmpty else { NSApp.terminate(nil); return }
        let next = pending.removeFirst()
        render(path: next.path, state: next.surface, mode: next.mode, updateModel: updateModel)
    }

    private static func render(path: String, state: String, mode: String?, updateModel: UpdateModel) {
        do {
            guard let input = CommandLine.arguments.first(where: { $0.hasPrefix("--capture-diff-json=") }) else {
                throw CocoaError(.fileReadNoSuchFile)
            }
            let data = try Data(contentsOf: URL(fileURLWithPath: String(input.dropFirst("--capture-diff-json=".count))))
            let object = try JSONSerialization.jsonObject(with: data)
            let diff = try PRDiffSnapshot.decode(object)
            let model = ChatViewModel(paths: BossEnginePaths.production())
            model.featureFlags = [FeatureFlag(name: "native_diff_viewer", description: "", category: "app",
                                              defaultEnabled: true,
                                              enabled: !CommandLine.arguments.contains("--capture-diff-legacy"),
                                              capabilityPresent: nil)]
            BossDefaults.store.set(CommandLine.arguments.contains("--capture-diff-side-by-side") ? "sideBySide" : "unified",
                                   forKey: PRDiffLayout.preferenceKey)
            model.engine.onEvent = nil
            model.engine.simulateConnectedForTesting = true
            model.isConnected = true
            let product = WorkProduct(id: "diff-capture", name: "Pull request diff", slug: "diff-capture",
                                      description: "", repoRemoteURL: nil, status: "active", createdAt: "", updatedAt: "")
            var root = WorkTask(id: "diff-root", productID: product.id, projectID: nil, kind: "task",
                                name: "Clear zero-share driver post-start failure streaks at engine startup",
                                description: "Inspect the pull request changes.", status: "in_review", priority: "medium",
                                ordinal: 0, prURL: diff.prUrl, deletedAt: nil, createdAt: "", updatedAt: "")
            root.navigator = NavigatorProjection.parse([
                "version": 1, "root_task_id": root.id,
                "root": ["section": "ready", "sort_key": "0", "default_detail": "review",
                         "reason": ["type": "wait"], "reason_label": "Ready for review",
                         "revisions": ["open": 0, "total": 0]],
            ])
            model.products = [product]
            model.selectWorkProduct(product.id)
            model.applyWorkTree(product: product, projects: [], tasks: [root], chores: [], taskRuntimes: [],
                                dependencies: [], ideas: [], attentionItems: [], attentionGroups: [], attentionMembers: [])
            model.setNavigationMode(.work, refreshWorkOnEntry: false)
            model.selectWorkCard(root.id)
            model.setWorkViewMode(.navigator)
            model.navigator.tab = .diff
            let reader = model.prDiffs.reader(for: diff.prUrl)
            self.reader = reader
            let isTab = state == "pr-diff-tab"
            let compact = !isTab && ["empty", "error", "loading", "omitted", "oversized"].contains(mode ?? "")
            let size = NSSize(width: isTab ? 1380 : compact ? 640 : 960, height: compact ? 320 : 760)
            let captureWindow = NSWindow(contentRect: NSRect(origin: .zero, size: size),
                                         styleMask: [.titled, .closable, .resizable], backing: .buffered, defer: false)
            captureWindow.title = isTab ? "Boss — Diff tab" : "PR Diff"
            let content: AnyView = isTab
                ? AnyView(WorkNavigatorView(model: model).environmentObject(model).environmentObject(updateModel))
                : AnyView(PRDiffView(model: model, url: diff.prUrl))
            captureWindow.contentView = NSHostingView(rootView: content.frame(width: size.width, height: size.height))
            captureWindow.isReleasedWhenClosed = false
            window = captureWindow
            if CommandLine.arguments.contains("--capture-diff-scroll-check") {
                captureWindow.orderFront(nil)
            }
            captureWindow.contentView?.layoutSubtreeIfNeeded()
            DispatchQueue.main.asyncAfter(deadline: .now() + 1) {
                model.isConnected = true
                if reader.requestID == nil { reader.load(refresh: false) { _, _ in "capture" } }
                guard let requestID = reader.requestID else { exit(1) }
                if mode == "error" {
                    reader.fail("GitHub requests are paused. Try again when GitHub traffic resumes.", requestID: requestID)
                } else if mode != "loading" {
                    var files = diff.files
                    if mode == "empty" { files = [] }
                    if mode == "single" { files = Array(files.filter { $0.deletions > 0 }.prefix(1)) }
                    if mode == "omitted" || mode == "oversized" {
                        let large = mode == "oversized"
                        files = [PRDiffFile(path: large ? "generated/large.txt" : "assets/preview.png",
                                            additions: large ? 10000 : 0, deletions: 0, status: "added",
                                            omissionReason: large ? "oversized" : "binary", patch: nil, previousPath: nil)]
                    }
                    reader.receive(PRDiffSnapshot(prUrl: diff.prUrl, baseSha: diff.baseSha, headSha: diff.headSha,
                                                  fetchedAt: diff.fetchedAt, files: files), requestID: requestID)
                }
            }
            DispatchQueue.main.asyncAfter(deadline: .now() + max(3, BossCaptureArgs.shared.captureAfter)) {
                do {
                    captureWindow.contentView?.layoutSubtreeIfNeeded()
                    if CommandLine.arguments.contains("--capture-diff-scroll-check") {
                        try BossPRDiffScrollProbe.run(in: captureWindow)
                    }
                    try BossWindowCapture.captureWindow(captureWindow, to: path)
                    captureWindow.close()
                    captureNext(updateModel: updateModel)
                } catch {
                    fputs("diff capture failed: \(error)\n", stderr)
                    exit(1)
                }
            }
        } catch {
            fputs("diff capture input failed: \(error)\n", stderr)
            exit(1)
        }
    }
}
