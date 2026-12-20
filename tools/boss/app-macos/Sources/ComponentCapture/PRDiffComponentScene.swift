import SwiftUI
#if canImport(DiffViewer)
import DiffModel
import DiffViewer
#endif

@MainActor
enum PRDiffComponentScene {
    static let scene = ComponentCaptureScene(
        name: "pr-diff",
        summary: "Shared pull request diff surface and navigator tab",
        defaultSize: CGSize(width: 960, height: 760),
        states: ["files", "single", "empty", "error", "loading", "omitted", "oversized", "computed"],
        prepareCapture: { host, context in
            #if canImport(DiffViewer)
            if !context.arguments.contains("--legacy"),
               !["empty", "error", "loading"].contains(context.state ?? "files"),
               !containsNativeView(host) {
                throw NSError(domain: "PRDiffComponentScene", code: 1,
                              userInfo: [NSLocalizedDescriptionKey: "Native diff did not finish preparing"])
            }
            if context.state == "computed" {
                let deadline = Date().addingTimeInterval(2)
                while Date() < deadline {
                    if containsComputedNote(host) { break }
                    RunLoop.current.run(until: Date().addingTimeInterval(0.03))
                }
                if !containsComputedNote(host) {
                    throw NSError(domain: "PRDiffComponentScene", code: 2,
                                  userInfo: [NSLocalizedDescriptionKey: "Computed diff header did not appear"])
                }
            }
            #endif
        },
        makeView: { context in
            let model = ComponentCaptureContext.makeDisconnectedModel()
            model.featureFlags = [FeatureFlag(name: "native_diff_viewer", description: "", category: "app",
                                              defaultEnabled: true,
                                              enabled: !context.arguments.contains("--legacy"), capabilityPresent: nil)]
            BossDefaults.store.set(context.arguments.contains("--side-by-side") ? "sideBySide" : "unified",
                                   forKey: PRDiffLayout.preferenceKey)
            let snapshot = snapshot(
                state: context.state ?? "files",
                longPath: context.arguments.contains("--long-path")
            )
            let state: PRDiffReader.State
            switch context.state {
            case "error":
                state = .failed("GitHub requests are paused. Try again when GitHub traffic resumes.")
            case "loading":
                state = .loading
            default:
                state = .loaded(snapshot)
            }
            return AnyView(PRDiffCaptureContent(model: model, url: snapshot.prUrl, state: state,
                                                tab: context.arguments.contains("--tab"),
                                                computed: context.state == "computed"))
        }
    )

    #if canImport(DiffViewer)
    private static func containsNativeView(_ view: NSView) -> Bool {
        view is DiffNSView || view.subviews.contains(where: containsNativeView)
    }

    private static func containsComputedNote(_ view: NSView) -> Bool {
        if accessibilityTreeContainsComputedNote(view) { return true }
        return view.subviews.contains(where: containsComputedNote)
    }

    private static func accessibilityTreeContainsComputedNote(_ node: NSObject) -> Bool {
        let label = (node as? NSView)?.accessibilityLabel()
            ?? (node as? NSAccessibilityElement)?.accessibilityLabel()
        if label?.contains("Computed from file contents") == true { return true }
        let children: [Any]
        if let view = node as? NSView {
            children = view.accessibilityChildren() ?? []
        } else if let element = node as? NSAccessibilityElement {
            children = element.accessibilityChildren() ?? []
        } else {
            children = []
        }
        return children.contains { child in
            guard let object = child as? NSObject else { return false }
            return accessibilityTreeContainsComputedNote(object)
        }
    }
    #endif

    static func snapshot(state: String, longPath: Bool = false) -> PRDiffSnapshot {
        let patch = "@@ -1,4 +1,4 @@\n struct Greeting {\n-    let message = \"Hello\"\n+    let message = \"Welcome\"\n     let count = 42\n }"
        let path = longPath
            ? "tools/boss/app-macos/Sources/Very/Deeply/Nested/Directory/Structure/Greeting.swift"
            : "Sources/Greeting.swift"
        var files = [PRDiffFile(path: path, additions: 1, deletions: 1,
                               status: "modified", omissionReason: nil, patch: patch, previousPath: nil)]
        if state == "files" {
            files.append(PRDiffFile(path: "Sources/Welcome.swift", additions: 0, deletions: 0,
                                    status: "renamed", omissionReason: nil, patch: nil,
                                    previousPath: "Sources/Hello.swift"))
        }
        if state == "empty" { files = [] }
        if state == "omitted" || state == "oversized" || state == "computed" {
            let computed = state == "computed"
            files = [PRDiffFile(path: computed ? "Sources/Greeting.swift" : state == "omitted" ? "assets/preview.png" : "generated/large.txt",
                                additions: computed ? 1 : 0, deletions: computed ? 1 : 0,
                                status: computed ? "modified" : "added",
                                omissionReason: state == "omitted" ? "binary" : "oversized",
                                patch: nil, previousPath: nil)]
        }
        return PRDiffSnapshot(prUrl: "https://github.com/spinyfin/mono/pull/4929",
                              baseSha: "1234567890", headSha: "abcdef1234",
                              fetchedAt: "2026-12-17T15:00:00Z", files: files)
    }
}

private struct PRDiffCaptureContent: View {
    let model: ChatViewModel
    let url: String
    let state: PRDiffReader.State
    let tab: Bool
    var computed = false

    var body: some View {
        VStack(spacing: 0) {
            if tab {
                NavigatorDetailTabBar(tabs: [.activity, .agent, .diff, .history],
                                      selection: .constant(.diff), actionCount: 0)
                    .padding(12)
            }
            #if canImport(DiffViewer)
            PRDiffContent(url: url, state: state, nativeViewerEnabled: model.isNativeDiffViewerEnabled,
                          contentsOverride: computed ? ComputedFixtureContents() : nil, refresh: {})
            #else
            PRDiffContent(url: url, state: state, nativeViewerEnabled: model.isNativeDiffViewerEnabled, refresh: {})
            #endif
        }
        .background(Color(nsColor: .windowBackgroundColor))
    }
}

#if canImport(DiffViewer)
private struct ComputedFixtureContents: DiffContentProvider {
    func contents(for _: DiffFileID, needing _: DiffSides) async throws -> DiffFileContents {
        DiffFileContents(
            old: Data("struct Greeting {\n    let message = \"Hello\"\n    let count = 42\n}\n".utf8),
            new: Data("struct Greeting {\n    let message = \"Welcome\"\n    let count = 42\n}\n".utf8)
        )
    }
}
#endif
