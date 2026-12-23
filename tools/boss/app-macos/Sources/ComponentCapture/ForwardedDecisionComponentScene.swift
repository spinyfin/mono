import SwiftUI

@MainActor
enum ForwardedDecisionComponentScene {
    static let scene = ComponentCaptureScene(
        name: "forwarded-decisions",
        summary: "Forwarded declared-incomplete and scope decisions with audit details",
        defaultSize: CGSize(width: 600, height: 1000),
        states: ["incomplete-collapsed", "incomplete-expanded", "scope-collapsed", "scope-expanded"],
        makeView: { context in
            let incomplete = context.state?.hasPrefix("incomplete") == true
            let expanded = context.state?.hasSuffix("expanded") == true
            let rawReport = incomplete
                ? "Native clients can publish previously loaded parents without a transaction pin or publication fence."
                : "The compatibility assertion remains outside the patch; disposition requires owner confirmation."
            let rawQuestion = incomplete
                ? "The worker could not finish. What should the next run do differently?"
                : "Accept the scope decision?"
            let rawExplanation = "Context:\nThe worker stopped before completing the requested change.\nRecommendation:\nThe repo owner should decide; see the coordinator event audit.\nDetails:\n" + rawReport
            let rewrittenQuestion = incomplete
                ? "Remove a doc link once its pull request gains code (new column and migration, about 10-15 files)?"
                : "Should the compatibility test be fixed in this PR?"
            let rewrittenExplanation = incomplete
                ? "Context:\nA pull request that only changes docs gets a doc link. If a later change adds code, the link stays. The run stopped and is waiting for this answer.\nFix it:\nRecord where each link came from and remove it when code appears.\n\nAdded to the brief: Record where each doc link came from, with a new column and migration, and remove the link when the pull request gains code.\nLeave it:\nShip without it. The finding is recorded as declined and this item is archived.\nRecommendation:\nI recommend Leave it because the stale link is rare and low impact, and the schema cost is real.\nDetails:\nThe follow-up has no pull request of its own."
                : "Context:\nThe compatibility test has not been added to this change. You can require it here or accept the proposed deferral.\nRecommendation:\nFix in this PR so the behavior is covered before release.\nDetails:\nThe missing test covers older clients."
            let question = OperatorQuestionPresentation(
                questionID: incomplete ? "oq_incomplete_capture" : "capture-scope",
                text: rewrittenQuestion, explanation: rewrittenExplanation, askedAt: "",
                answerInFlight: false, errorMessage: nil,
                choices: incomplete ? ["Fix it", "Leave it"] : ["Fix in this PR", "Accept deferral"],
                provenance: OperatorQuestionProvenance(
                    gatekeeperEventID: "capture-forward", origin: .rewritten,
                    decisionSummary: "The repo owner should decide; see the coordinator event audit.",
                    originalQuestion: .init(text: rawQuestion, explanation: rawExplanation, runSummary: rawReport),
                    forwardedRewrite: true))
            return AnyView(OperatorQuestionFullView(
                question: question, detailsExpanded: expanded, originalExpanded: expanded,
                stoppedReasonExpanded: expanded)
                .frame(width: context.size.width, height: context.size.height, alignment: .topLeading)
                .background(Color(nsColor: .windowBackgroundColor)))
        }
    )
}
