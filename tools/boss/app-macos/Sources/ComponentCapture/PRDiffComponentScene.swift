import AppKit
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
        states: ["files", "single", "empty", "error", "loading", "omitted", "oversized", "computed",
                 "moves", "moves-dest", "moves-reindent", "moves-edit", "markdown", "markdown-anchor", "markdown-resize", "code-resize", "mixed-resize",
                 "proto-full", "proto-hunk",
                 "wrap-docstring", "wrap-raw-string", "wrap-shell"],
        prepareCapture: { host, context in
            #if canImport(DiffViewer)
            if context.arguments.contains("--legacy")
                || ["empty", "error", "loading"].contains(context.state ?? "files") {
                return
            }
            let deadline = Date().addingTimeInterval(8)
            while Date() < deadline {
                if let native = nativeView(host), native.isSettled { break }
                RunLoop.main.run(until: Date(timeIntervalSinceNow: 0.02))
            }
            guard nativeView(host)?.isSettled == true else {
                throw NSError(domain: "PRDiffComponentScene", code: 1,
                              userInfo: [NSLocalizedDescriptionKey: "Native diff did not finish preparing"])
            }
            if let native = nativeView(host), context.state == "markdown-anchor",
               let scroll = native.subviews.compactMap({ $0 as? NSScrollView }).first {
                scroll.contentView.scroll(to: CGPoint(x: 0, y: 180))
                scroll.reflectScrolledClipView(scroll.contentView)
                native.wrapsLines = false
                native.layoutSubtreeIfNeeded()
            }
            if let native = nativeView(host), ["markdown-resize", "code-resize", "mixed-resize"].contains(context.state ?? "") {
                native.viewWillStartLiveResize()
                native.frame.size.width += context.arguments.contains("--grow") ? 160 : -160
                native.layoutSubtreeIfNeeded()
            }
            if context.state == "computed" {
                let computedDeadline = Date().addingTimeInterval(2)
                while Date() < computedDeadline {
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
            let native = !context.arguments.contains("--legacy")
            model.featureFlags = [
                FeatureFlag(name: "native_diff_viewer", description: "", category: "app",
                            defaultEnabled: true, enabled: native, capabilityPresent: nil),
                FeatureFlag(name: "native_diff_moves", description: "", category: "app",
                            defaultEnabled: true,
                            enabled: native && !context.arguments.contains("--no-moves"),
                            capabilityPresent: nil),
                FeatureFlag(name: "native_diff_proto_highlighting", description: "", category: "app",
                            defaultEnabled: true,
                            enabled: !context.arguments.contains("--no-proto-highlighting"),
                            capabilityPresent: nil),
            ]
            BossDefaults.store.set(context.arguments.contains("--side-by-side") ? "sideBySide" : "unified",
                                   forKey: PRDiffLayout.preferenceKey)
            BossDefaults.store.set(!context.arguments.contains("--no-wrap"),
                                   forKey: PRDiffLayout.wrapLinesPreferenceKey)
            let snapshot: PRDiffSnapshot
            if let fixture = context.fixtureFile {
                let data = try Data(contentsOf: URL(fileURLWithPath: fixture))
                snapshot = try PRDiffSnapshot.decode(JSONSerialization.jsonObject(with: data))
            } else {
                snapshot = PRDiffComponentScene.snapshot(
                    state: context.state ?? "files",
                    longPath: context.arguments.contains("--long-path")
                )
            }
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
                                                contentsState: context.state,
                                                initialSelectedPath: selected))
        }
    )

    #if canImport(DiffViewer)
    static func contentsOverride(state: String?) -> (any DiffContentProvider)? {
        switch state {
        case "computed": ComputedFixtureContents()
        case "proto-full": ProtoFixtureContents()
        case "wrap-docstring", "wrap-raw-string", "wrap-shell":
            ProseWrapFixture.contents(for: state ?? "")
        default: nil
        }
    }

    private static func nativeView(_ view: NSView) -> DiffNSView? {
        if let native = view as? DiffNSView { return native }
        return view.subviews.lazy.compactMap(nativeView).first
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
        if let file = ProseWrapFixture.file(for: state) {
            return PRDiffSnapshot(prUrl: "https://github.com/spinyfin/mono/pull/4929",
                                  baseSha: "1234567890", headSha: "abcdef1234",
                                  fetchedAt: "2026-12-17T15:00:00Z",
                                  files: [PRDiffFile(path: file.path, additions: UInt64(file.lines.count),
                                                     deletions: 0, status: "added", omissionReason: nil,
                                                     patch: file.patch, previousPath: nil)])
        }
        if ["markdown-anchor", "markdown-resize", "code-resize", "mixed-resize"].contains(state) {
            let lines = [String(repeating: "Reader anchor paragraph with wrapped words. ", count: state == "mixed-resize" ? 2 : 40)]
                + (0..<(state == "mixed-resize" ? 2 : 80)).map { "Following source line \($0)" }
            let patch = "@@ -0,0 +1,\(lines.count) @@\n" + lines.map { "+\($0)\n" }.joined()
            return PRDiffSnapshot(prUrl: "https://github.com/spinyfin/mono/pull/4929",
                                  baseSha: "1234567890", headSha: "abcdef1234",
                                  fetchedAt: "2026-12-17T15:00:00Z",
                                  files: [PRDiffFile(path: state == "code-resize" ? "main.swift" : "README.md",
                                                     additions: UInt64(lines.count), deletions: 0, status: "added",
                                                     omissionReason: nil, patch: patch, previousPath: nil)]
                                    + (state == "mixed-resize" ? [PRDiffFile(path: "main.swift", additions: 2, deletions: 0,
                                        status: "added", omissionReason: nil,
                                        patch: "@@ -0,0 +1,2 @@\n+let message = \"Welcome\"\n+let count = 42\n", previousPath: nil)] : []))
        }
        if state == "markdown" {
            let old = "Every host runs NativeLink **1.8.5** (hub plus workers), and the hub and the worker share that version so CAS and AC stay compatible across the fleet during a rollout window that can last several hours."
            let new = "Every host runs NativeLink **1.8.6** (hub plus workers), and the hub and the worker share that version so CAS and AC stay compatible across the fleet during a rollout window that can last several hours."
            let patch = "@@ -1,5 +1,5 @@\n # NativeLink release\n \n-\(old)\n+\(new)\n \n Run the side-by-side canary before review.\n"
            return PRDiffSnapshot(prUrl: "https://github.com/spinyfin/mono/pull/4929",
                                  baseSha: "1234567890", headSha: "abcdef1234",
                                  fetchedAt: "2026-12-17T15:00:00Z",
                                  files: [PRDiffFile(path: "tools/remote-execution/nativelink/release/README.md",
                                                     additions: 1, deletions: 1, status: "modified",
                                                     omissionReason: nil, patch: patch, previousPath: nil)])
        }
        if let files = moveFiles(state: state) ?? protoFiles(state: state) {
            return PRDiffSnapshot(prUrl: "https://github.com/spinyfin/mono/pull/4929",
                                  baseSha: "1234567890", headSha: "abcdef1234",
                                  fetchedAt: "2026-12-17T15:00:00Z", files: files)
        }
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

    private static func protoFiles(state: String) -> [PRDiffFile]? {
        switch state {
        case "proto-full":
            let service = ProtoFixture.boardService.split(separator: "\n", omittingEmptySubsequences: false).dropLast()
            return [
                PRDiffFile(path: "proto/board_service.proto", additions: UInt64(service.count), deletions: 0,
                           status: "added", omissionReason: nil,
                           patch: "@@ -0,0 +1,\(service.count) @@\n" + service.map { "+\($0)\n" }.joined(),
                           previousPath: nil),
                PRDiffFile(path: "proto/card.proto", additions: 2, deletions: 1, status: "modified",
                           omissionReason: nil, patch: ProtoFixture.cardPatch, previousPath: nil),
            ]
        case "proto-hunk":
            return [PRDiffFile(path: "proto/card.proto", additions: 5, deletions: 1, status: "modified",
                               omissionReason: nil, patch: ProtoFixture.partialPatch, previousPath: nil)]
        default:
            return nil
        }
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
    var contentsState: String? = nil
    var initialSelectedPath: String? = nil

    var body: some View {
        VStack(spacing: 0) {
            if tab {
                NavigatorDetailTabBar(tabs: [.activity, .agent, .diff, .history],
                                      selection: .constant(.diff), actionCount: 0)
                    .padding(12)
            }
            #if canImport(DiffViewer)
            PRDiffContent(url: url, state: state, nativeViewerEnabled: model.isNativeDiffViewerEnabled,
                          contentsOverride: PRDiffComponentScene.contentsOverride(state: contentsState),
                          nativeMovesEnabled: model.isNativeDiffMovesEnabled,
                          nativeProtoHighlightingEnabled: model.isNativeDiffProtoHighlightingEnabled,
                          initialSelectedPath: initialSelectedPath, refresh: {})
            #else
            PRDiffContent(url: url, state: state, nativeViewerEnabled: model.isNativeDiffViewerEnabled,
                          nativeMovesEnabled: model.isNativeDiffMovesEnabled,
                          nativeProtoHighlightingEnabled: model.isNativeDiffProtoHighlightingEnabled,
                          initialSelectedPath: initialSelectedPath, refresh: {})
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

private enum ProseWrapFixture {
    struct File {
        let path: String
        let lines: [String]

        var source: String { lines.joined(separator: "\n") + "\n" }
        var patch: String {
            "@@ -0,0 +1,\(lines.count) @@\n" + lines.map { "+\($0)\n" }.joined()
        }
    }

    static func file(for state: String) -> File? {
        switch state {
        case "wrap-docstring":
            return File(path: "scripts/report.py", lines: [
                "def build_report(name):",
                "    \"\"\"Long summary sentence explaining how the recovery procedure preserves every original source line for later review.",
                "    A second paragraph continues the explanation for reviewers who have not seen the surrounding code or its history.",
                "    Closing sentence that finishes the summary on the same line as the delimiter.\"\"\"",
                "    return name",
            ])
        case "wrap-raw-string":
            return File(path: "Sources/Prompt.swift", lines: [
                "let prompt = #\"\"\"",
                "    This paragraph inside a Swift raw multi-line string explains the whole recovery procedure in plain English sentences for reviewers.",
                "    Value is \\#(currentValue) and this interpolated line should never wrap even though it reads like prose in the source.",
                "    \"\"\"#",
            ])
        case "wrap-shell":
            return File(path: "deploy/release.yaml", lines: [
                "run: |",
                "  #!/bin/bash",
                "  set -euo pipefail",
                "  echo \"Building the release bundle for all supported targets now\"",
                "  echo \"Packaging the artifacts into the output directory for upload\"",
            ])
        default:
            return nil
        }
    }

    #if canImport(DiffViewer)
    static func contents(for state: String) -> (any DiffContentProvider)? {
        guard let file = file(for: state) else { return nil }
        return ProseWrapContents(file: file)
    }

    private struct ProseWrapContents: DiffContentProvider {
        let file: File

        func contents(for _: DiffFileID, needing _: DiffSides) async throws -> DiffFileContents {
            DiffFileContents(old: nil, new: Data(file.source.utf8))
        }
    }
    #endif
}
