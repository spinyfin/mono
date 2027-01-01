import AppKit
import SwiftUI
#if canImport(DiffViewer)
import DiffModel
import DiffViewer
#endif

@MainActor
enum SyntaxContextComponentScene {
    struct Fixture: Decodable {
        let path: String
        let old: String
        let patch: String

        var additions: Int { patch.split(separator: "\n").count { $0.hasPrefix("+") && !$0.hasPrefix("+++") } }
        var deletions: Int { patch.split(separator: "\n").count { $0.hasPrefix("-") && !$0.hasPrefix("---") } }
        var hunks: String { patch.range(of: "@@").map { String(patch[$0.lowerBound...]) } ?? patch }
    }

    static let scene = ComponentCaptureScene(
        name: "syntax-context",
        summary: "Initial code context, off screen first or as the first file of the diff",
        defaultSize: CGSize(width: 1060, height: 850),
        states: ["engine-meta", "long-function", "test", "fallback",
                 "engine-meta-first", "engine-meta-first-shown"],
        prepareCapture: { host, context in
            #if canImport(DiffViewer)
            let fixture = try load(context)
            let deadline = Date().addingTimeInterval(30)
            var view: DiffNSView?
            repeat {
                view = native(host)
                if view?.isSettled == true { break }
                RunLoop.main.run(until: Date(timeIntervalSinceNow: 0.02))
            } while Date() < deadline
            guard let view, view.isSettled else {
                throw NSError(domain: "SyntaxContextCapture", code: 1,
                              userInfo: [NSLocalizedDescriptionKey: "Diff did not finish preparing"])
            }
            // This is the same prefetch path as scrolling to the next file in
            // a review. The target has not appeared on screen before this point.
            // The "first" states stay at the top: the target is drawn before
            // its contents arrive.
            if context.state?.hasPrefix("engine-meta-first") != true {
                view.scroll(to: DiffFileID(oldPath: fixture.path, newPath: fixture.path))
            }
            view.layoutSubtreeIfNeeded()
            RunLoop.main.run(until: Date(timeIntervalSinceNow: 0.1))
            if context.state == "engine-meta-first-shown" {
                guard showCodeContext(in: view) else {
                    throw NSError(domain: "SyntaxContextCapture", code: 3,
                                  userInfo: [NSLocalizedDescriptionKey: "No \"Show code context\" control"])
                }
                view.layoutSubtreeIfNeeded()
                RunLoop.main.run(until: Date(timeIntervalSinceNow: 0.1))
            }
            #endif
        },
        makeView: { context in
            #if canImport(DiffViewer)
            let fixture = try load(context)
            BossDefaults.store.set("unified", forKey: PRDiffLayout.preferenceKey)
            BossDefaults.store.set(!context.arguments.contains("--no-code-context"), forKey: PRDiffLayout.syntaxContextPreferenceKey)
            let padding = (1...45).map { "+Review introduction line \($0)\n" }.joined()
            func neighbour(_ path: String) -> PRDiffFile {
                PRDiffFile(path: path, additions: 45, deletions: 0, status: "added", omissionReason: nil,
                           patch: "@@ -0,0 +1,45 @@\n" + padding, previousPath: nil)
            }
            let changed = PRDiffFile(path: fixture.path, additions: UInt64(fixture.additions),
                                    deletions: UInt64(fixture.deletions), status: "modified",
                                    omissionReason: nil, patch: fixture.hunks, previousPath: nil)
            let snapshot = PRDiffSnapshot(prUrl: "https://github.com/spinyfin/mono/pull/5846",
                                          baseSha: "1234567", headSha: "abcdef0",
                                          fetchedAt: "2026-12-31T18:00:00Z",
                                          files: context.state?.hasPrefix("engine-meta-first") == true
                                              ? [changed, neighbour("next.txt")]
                                              : [neighbour("introduction.txt"), changed, neighbour("next.txt")])
            return AnyView(PRDiffContent(
                url: snapshot.prUrl, state: .loaded(snapshot), nativeViewerEnabled: true,
                contentsOverride: FixtureContents(path: fixture.path,
                                                  old: context.state == "fallback" ? nil : Data(fixture.old.utf8)),
                refresh: {}))
            #else
            return AnyView(Text("Native diff viewer unavailable"))
            #endif
        }
    )

    private static func load(_ context: ComponentCaptureContext) throws -> Fixture {
        guard let path = context.fixtureFile else {
            throw NSError(domain: "SyntaxContextCapture", code: 2,
                          userInfo: [NSLocalizedDescriptionKey: "A source fixture is required"])
        }
        return try JSONDecoder().decode(Fixture.self, from: Data(contentsOf: URL(fileURLWithPath: path)))
    }

    #if canImport(DiffViewer)
    private static func native(_ view: NSView) -> DiffNSView? {
        if let diff = view as? DiffNSView { return diff }
        return view.subviews.lazy.compactMap(native).first
    }

    /// Presses the header control the way an assistive client does.
    private static func showCodeContext(in element: Any) -> Bool {
        guard let element = element as? NSAccessibilityProtocol else { return false }
        if let action = element.accessibilityCustomActions()?.first(where: { $0.name == "Show code context" }) {
            return action.handler?() ?? false
        }
        return element.accessibilityChildren()?.contains(where: showCodeContext(in:)) ?? false
    }

    private struct FixtureContents: DiffContentProvider {
        let path: String
        let old: Data?

        func contents(for file: DiffFileID, needing _: DiffSides) async throws -> DiffFileContents {
            DiffFileContents(old: file.oldPath == path ? old : nil)
        }
    }
    #endif
}
