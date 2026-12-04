import AppKit
import SwiftUI

/// Quiet, isolated fixture: --capture-reveal-state=operator-question --capture-to.
@MainActor
enum BossOperatorQuestionCapture {
    private static var window: NSWindow?

    static let scopeChoices = ["In scope: add to a revision", "Out of scope: drop", "Separate work: propose a follow-up"]
    static let scopeExample = """
    What this question is asking:
    PR #4253 changes the order revisions run in when a PR has both a merge-conflict fix and a review-findings fix waiting.
    • Old behaviour: a new conflict fix jumped ahead of an already-waiting review-findings fix, using saved “wait for” links.
    • New behaviour: first come, first served. The PR stops creating those links.

    What the finding wants:
    The reviewer wants to remove links the old code already wrote, so fixes queued before an upgrade also use the new order.

    What the scope increase would be:
    A one-time cleanup on upgrade to remove old links from not-yet-started revisions and restore the normal order, plus an upgrade test. This is a small migration, but it rewrites existing production data.

    What happens if you drop it:
    Only PRs caught mid-queue during upgrade keep the old order. Their conflict fix still runs first, which works. Once it finishes, the link no longer holds anything back. New revisions use the new order. The difference is temporary, heals itself, and nothing gets stuck.

    Recommendation:
    Out of scope: drop
    A short-lived ordering difference for a handful of PRs does not justify a migration that rewrites live data.

    Details:
    The old prioritize_conflict_revision function persisted dependency edges and changed executions to waiting_dependency; an existing linked conflict revision returns StillLive.
    """

    static func scopeExampleQuestion(after: Bool) -> OperatorQuestionPresentation {
        OperatorQuestionPresentation(
            questionID: after ? "scope-after" : "scope-before",
            text: "A review finding goes beyond what PR #4253 set out to do. What should happen to it?",
            explanation: "Add it to a revision of this PR, drop it, or propose it as separate work.",
            askedAt: "2026-12-04T12:00:00Z", answerInFlight: false, errorMessage: nil,
            choices: scopeChoices,
            choiceItems: [OperatorChoiceItem(
                id: "old-links", label: after ? "Clean up the old revision order?" : "Priority-bump edges already persisted by the old code are not reconciled on upgrade",
                file: after ? nil : "tools/boss/engine/work-db/src/revision_helpers.rs",
                detail: after ? scopeExample : "The new FIFO rule applies only at revision creation. The removed prioritize_conflict_revision persisted blocks edges from older queued findings revisions to the newer conflict revision and demoted their executions to waiting_dependency. Nothing in this PR repairs those edges, and an existing live linked conflict revision makes conflict detection return StillLive without absorption."
            )]
        )
    }

    static func start(path: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        let view = HStack(alignment: .top, spacing: 32) {
            VStack(alignment: .leading, spacing: 12) {
                Text("Before — PR #4253").font(.title2.bold())
                WorkBoardCardOperatorQuestion(slice: .init(presentation: scopeExampleQuestion(after: false)))
                Text("Technical wording behind Details").font(.headline).padding(.top)
                Text(scopeExampleQuestion(after: false).choiceItems[0].detail ?? "")
                    .font(.callout).foregroundStyle(.secondary)
            }.frame(width: 460)
            VStack(alignment: .leading, spacing: 12) {
                Text("After — PR #4253").font(.title2.bold())
                WorkBoardCardOperatorQuestion(slice: .init(presentation: scopeExampleQuestion(after: true)))
            }.frame(width: 460)
        }
        .padding(24)
        let captureWindow = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 1040, height: 1150),
            styleMask: [.titled], backing: .buffered, defer: false
        )
        captureWindow.title = "Boss [agent capture]"
        captureWindow.contentView = NSHostingView(rootView: view)
        window = captureWindow
        DispatchQueue.main.asyncAfter(deadline: .now() + BossCaptureArgs.shared.captureAfter) {
            do {
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("question capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }
}
