import AppKit
import SwiftUI
#if canImport(DiffViewer)
import DiffViewer
#endif

@MainActor
enum PRDiffComponentScene {
    static let scene = ComponentCaptureScene(
        name: "pr-diff",
        summary: "Shared pull request diff surface and navigator tab",
        defaultSize: CGSize(width: 960, height: 760),
        states: ["files", "single", "empty", "error", "loading", "omitted", "oversized",
                 "moves", "moves-dest", "moves-reindent", "moves-edit"],
        prepareCapture: { host, context in
            #if canImport(DiffViewer)
            if context.arguments.contains("--legacy")
                || ["empty", "error", "loading"].contains(context.state ?? "files") {
                return
            }
            let deadline = Date().addingTimeInterval(8)
            while Date() < deadline {
                if let native = nativeView(host), native.isSettled { return }
                RunLoop.main.run(until: Date(timeIntervalSinceNow: 0.02))
            }
            throw NSError(domain: "PRDiffComponentScene", code: 1,
                          userInfo: [NSLocalizedDescriptionKey: "Native diff did not finish preparing"])
            #endif
        },
        makeView: { context in
            let model = ComponentCaptureContext.makeDisconnectedModel()
            let native = !context.arguments.contains("--legacy")
            model.featureFlags = [
                FeatureFlag(name: "native_diff_viewer", description: "", category: "app",
                            defaultEnabled: true, enabled: native, capabilityPresent: nil),
                FeatureFlag(name: "native_diff_moves", description: "", category: "app",
                            defaultEnabled: true,
                            enabled: native && !context.arguments.contains("--no-moves"),
                            capabilityPresent: nil),
            ]
            BossDefaults.store.set(context.arguments.contains("--side-by-side") ? "sideBySide" : "unified",
                                   forKey: PRDiffLayout.preferenceKey)
            let snapshot = snapshot(state: context.state ?? "files")
            let state: PRDiffReader.State
            switch context.state {
            case "error":
                state = .failed("GitHub requests are paused. Try again when GitHub traffic resumes.")
            case "loading":
                state = .loading
            default:
                state = .loaded(snapshot)
            }
            let selected = context.state == "moves-dest" ? "cost_runtime.rs" : nil
            return AnyView(PRDiffCaptureContent(model: model, url: snapshot.prUrl, state: state,
                                                tab: context.arguments.contains("--tab"),
                                                initialSelectedPath: selected))
        }
    )

    #if canImport(DiffViewer)
    private static func nativeView(_ view: NSView) -> DiffNSView? {
        if let native = view as? DiffNSView { return native }
        return view.subviews.lazy.compactMap(nativeView).first
    }
    #endif

    static func snapshot(state: String) -> PRDiffSnapshot {
        if let files = moveFiles(state: state) {
            return PRDiffSnapshot(prUrl: "https://github.com/spinyfin/mono/pull/4929",
                                  baseSha: "1234567890", headSha: "abcdef1234",
                                  fetchedAt: "2026-12-17T15:00:00Z", files: files)
        }
        let patch = "@@ -1,4 +1,4 @@\n struct Greeting {\n-    let message = \"Hello\"\n+    let message = \"Welcome\"\n     let count = 42\n }"
        var files = [PRDiffFile(path: "Sources/Greeting.swift", additions: 1, deletions: 1,
                               status: "modified", omissionReason: nil, patch: patch, previousPath: nil)]
        if state == "files" {
            files.append(PRDiffFile(path: "Sources/Welcome.swift", additions: 0, deletions: 0,
                                    status: "renamed", omissionReason: nil, patch: nil,
                                    previousPath: "Sources/Hello.swift"))
        }
        if state == "empty" { files = [] }
        if state == "omitted" || state == "oversized" {
            files = [PRDiffFile(path: state == "omitted" ? "assets/preview.png" : "generated/large.txt",
                                additions: 0, deletions: 0, status: "added",
                                omissionReason: state == "omitted" ? "binary" : "oversized",
                                patch: nil, previousPath: nil)]
        }
        return PRDiffSnapshot(prUrl: "https://github.com/spinyfin/mono/pull/4929",
                              baseSha: "1234567890", headSha: "abcdef1234",
                              fetchedAt: "2026-12-17T15:00:00Z", files: files)
    }

    private static func moveFiles(state: String) -> [PRDiffFile]? {
        switch state {
        case "moves", "moves-dest":
            return [
                PRDiffFile(path: "cost.rs", additions: 0, deletions: 4, status: "modified",
                           omissionReason: nil, patch: """
                               @@ -1,5 +1,1 @@
                                fn keep_cost() {}
                               -fn moved_cost_helper() {
                               -    let unique_cost_alpha = 1
                               -    let unique_cost_beta = 2
                               -}
                               """, previousPath: nil),
                PRDiffFile(path: "cost_runtime.rs", additions: 4, deletions: 0, status: "added",
                           omissionReason: nil, patch: """
                               @@ -0,0 +1,4 @@
                               +fn moved_cost_helper() {
                               +    let unique_cost_alpha = 1
                               +    let unique_cost_beta = 2
                               +}
                               """, previousPath: nil),
            ]
        case "moves-reindent":
            return [PRDiffFile(path: "indent.rs", additions: 4, deletions: 4, status: "modified",
                               omissionReason: nil, patch: """
                                   @@ -1,4 +1,4 @@
                                   -fn moved_indent_helper() {
                                   -    let unique_indent_alpha = 1
                                   -    let unique_indent_beta = 2
                                   -}
                                   +    fn moved_indent_helper() {
                                   +        let unique_indent_alpha = 1
                                   +        let unique_indent_beta = 2
                                   +    }
                                   """, previousPath: nil)]
        case "moves-edit":
            return [PRDiffFile(path: "edit.rs", additions: 5, deletions: 5, status: "modified",
                               omissionReason: nil, patch: """
                                   @@ -1,5 +1,5 @@
                                   -fn moved_edit_helper() {
                                   -    let unique_edit_alpha = 1
                                   -    let unique_edit_middle = 2
                                   -    let unique_edit_beta = 3
                                   -}
                                   +fn moved_edit_helper() {
                                   +    let unique_edit_alpha = 1
                                   +    let unique_edit_changed = 2
                                   +    let unique_edit_beta = 3
                                   +}
                                   """, previousPath: nil)]
        default:
            return nil
        }
    }
}

private struct PRDiffCaptureContent: View {
    let model: ChatViewModel
    let url: String
    let state: PRDiffReader.State
    let tab: Bool
    var initialSelectedPath: String? = nil

    var body: some View {
        VStack(spacing: 0) {
            if tab {
                NavigatorDetailTabBar(tabs: [.activity, .agent, .diff, .history],
                                      selection: .constant(.diff), actionCount: 0)
                    .padding(12)
            }
            PRDiffContent(url: url, state: state, nativeViewerEnabled: model.isNativeDiffViewerEnabled,
                          nativeMovesEnabled: model.isNativeDiffMovesEnabled,
                          initialSelectedPath: initialSelectedPath, refresh: {})
        }
        .background(Color(nsColor: .windowBackgroundColor))
    }
}
