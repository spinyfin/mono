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
            let raw = incomplete
                ? "Native clients can publish previously loaded parents without a transaction pin or publication fence."
                : "The compatibility assertion remains outside the patch; disposition requires owner confirmation."
            let text = incomplete ? "The worker could not finish. What should happen next?" : "Accept the scope decision?"
            let explanation = "Context:\nThe worker stopped before completing the requested change.\nRecommendation:\nThe repo owner should decide; see the coordinator event audit.\nDetails:\n" + raw
            var question = OperatorQuestionPresentation(
                questionID: incomplete ? "oq_incomplete_capture" : "capture-scope",
                text: text, explanation: explanation, askedAt: "", answerInFlight: false, errorMessage: nil,
                runSummary: raw,
                choices: incomplete ? ["Re-run as is", "Edit brief and re-run", "Park"] : ["Fix in this PR", "Accept deferral"],
                provenance: OperatorQuestionProvenance(
                    gatekeeperEventID: "capture-forward", origin: .rewritten,
                    decisionSummary: "The repo owner should decide; see the coordinator event audit.",
                    originalQuestion: .init(text: text, explanation: explanation, runSummary: raw)))
            question.explanation = incomplete
                ? "Context:\nCleaning up the shared history can interrupt commands already running. The worker could not make the current approach safe.\nRecommendation:\nEdit brief and re-run to choose a different cleanup approach.\nDetails:\nA command that loaded the old history can still save it after cleanup."
                : "Context:\nThe compatibility test has not been added to this change. You can require it here or accept the proposed deferral.\nRecommendation:\nFix in this PR so the behavior is covered before release.\nDetails:\nThe missing test covers older clients."
            question = OperatorQuestionPresentation(
                questionID: question.questionID,
                text: incomplete ? "Which cleanup approach should we use?" : "Should the compatibility test be fixed in this PR?",
                explanation: question.explanation, askedAt: "", answerInFlight: false, errorMessage: nil,
                choices: question.choices, provenance: question.provenance)
            question.provenance?.forwardedRewrite = true
            return AnyView(OperatorQuestionFullView(
                question: question, detailsExpanded: expanded, originalExpanded: expanded,
                stoppedReasonExpanded: expanded)
                .frame(width: context.size.width, height: context.size.height, alignment: .topLeading)
                .background(Color(nsColor: .windowBackgroundColor)))
        }
    )
}
