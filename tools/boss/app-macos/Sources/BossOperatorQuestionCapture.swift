import AppKit
import SwiftUI

/// Quiet, isolated fixture: --capture-reveal-state=operator-question --capture-to.
@MainActor
enum BossOperatorQuestionCapture {
    private static var window: NSWindow?

    static func start(path: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        let question = OperatorQuestionPresentation(
            questionID: "capture-question",
            text: "Only resend actions that definitely never left the app?",
            explanation: """
            Context:
            The app sometimes loses edits or board moves when its connection drops. Resending every failed message could make an action happen twice because the app cannot tell which messages arrived.
            Yes:
            Resend only messages that never left; show others as “may not have gone through” for you to check. Smaller change; avoids double actions.
            No:
            Keep work blocked until duplicate detection is authorized, so all failed messages can be resent safely. Bigger change.
            Recommendation:
            I recommend Yes because a double action is worse than asking you to check.
            Details:
            NWConnection contentProcessed does not acknowledge remote delivery.
            https://developer.apple.com/videos/play/wwdc2018/715/
            """,
            askedAt: "2026-10-14T12:00:00Z", answerInFlight: false, errorMessage: nil,
            runSummary: "Connection recovery needs a delivery decision."
        )
        let choiceQuestion = OperatorQuestionPresentation(
            questionID: "capture-scope-question",
            text: "Accept leaving finding C2 (medium) out of this PR?",
            explanation: """
            Context:
            The revision proposes leaving review findings out of this PR. Check the finding and evidence before deciding.
            Confirm: accept the scope disposition: accept the recorded dispositions and resume the revision to complete the PR.
            Reject: fix the finding in this PR: resume the revision to fix these findings in this PR.
            Recommendation:
            Confirm if the evidence justifies the scope; reject if the finding must be fixed here.
            Details:
            C2 [medium] Missing empty-input coverage
            Add a test for the empty-input branch in src/parser.rs.
            Disposition: scope_disposition
            Evidence: The parser changes are handled separately in mono#4200, src/parser.rs:42.
            """,
            askedAt: "2026-12-03T12:00:00Z", answerInFlight: false, errorMessage: nil,
            runSummary: "A scope disposition needs confirmation.",
            choices: ["Confirm: accept the scope disposition", "Reject: fix the finding in this PR"]
        )
        // A split-vs-bypass question as it was asked before the engine named its
        // options: stored without option names, so it keeps Yes / No.
        let legacySplit = OperatorQuestionPresentation(
            questionID: "capture-split-legacy",
            text: "Split this 75-file change (limit 30) by landing 'Untangle the worker-launch code from the rest of the engine' first, or keep it in one PR?",
            explanation: """
            Context:
            The change touches 75 files and the repository allows 30 per PR.
            Yes:
            Land the worker-launch cleanup as its own PR first, then finish the rest on top of it.
            No:
            Keep everything in one PR under a one-time file-count exception.
            Recommendation:
            I recommend No because the change only makes sense as one unit.
            """,
            askedAt: "2026-10-14T12:00:00Z", answerInFlight: false, errorMessage: nil,
            runSummary: "The change is over the file-count limit."
        )
        // The same question with the options the engine now names.
        let namedSplit = OperatorQuestionPresentation(
            questionID: "capture-split-named",
            text: "Split this 75-file change (limit 30) by landing 'Untangle the worker-launch code from the rest of the engine' first, or bypass the limit and keep it in one PR?",
            explanation: """
            Context:
            The change touches 75 files and the repository allows 30 per PR.
            Split:
            Land the worker-launch cleanup as its own PR first, then finish the rest on top of it.
            Bypass limit:
            Keep everything in one PR under a one-time file-count exception.
            Recommendation:
            I recommend Bypass limit because the change only makes sense as one unit.
            """,
            askedAt: "2026-10-14T12:00:00Z", answerInFlight: false, errorMessage: nil,
            runSummary: "The change is over the file-count limit.",
            optionLabels: AnswerOptionLabels(yes: "Split", no: "Bypass limit")
        )
        let view = HStack(alignment: .top, spacing: 32) {
            VStack(alignment: .leading) {
                CollapsibleWorkBoardSection(
                    sectionID: "doing-needs-attention", title: "Needs Attention",
                    count: 4, defaultExpanded: true, countLabel: "4 decisions waiting"
                ) {
                    WorkBoardCardOperatorQuestion(slice: .init(presentation: question))
                    WorkBoardCardOperatorQuestion(slice: .init(presentation: choiceQuestion))
                    WorkBoardCardOperatorQuestion(slice: .init(presentation: legacySplit))
                    WorkBoardCardOperatorQuestion(slice: .init(presentation: namedSplit))
                }
            }.frame(width: 300)
            VStack(alignment: .leading) {
                Text("Why? — details collapsed initially").font(.headline)
                OperatorQuestionDetailPopover(question: question)
            }
            VStack(alignment: .leading) {
                Text("Why? — details expanded").font(.headline)
                OperatorQuestionDetailPopover(question: choiceQuestion, detailsExpanded: true)
            }
        }
        .padding(24)
        let captureWindow = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 1120, height: 1500),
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
