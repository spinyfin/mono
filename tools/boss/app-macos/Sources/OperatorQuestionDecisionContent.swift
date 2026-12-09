import SwiftUI

/// The full decision text, shown in the question window. Each section's body
/// is rendered as markdown; the card shows only the question headline.
struct OperatorQuestionDecisionContent: View {
    let question: String
    let explanation: OperatorQuestionExplanation

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            OperatorQuestionMarkdown(markdown: explanation.context)
            OperatorQuestionMarkdown(markdown: question, fontScale: 13.0 / 13.0)
                .fontWeight(.medium)
                .accessibilityIdentifier("operator-question-text")
            if let yes = explanation.yes { labeled(explanation.yesLabel, yes) }
            if let no = explanation.no { labeled(explanation.noLabel, no) }
            ForEach(Array(explanation.consequences.enumerated()), id: \.offset) { _, consequence in
                labeled(consequence.label, consequence.text)
            }
            labeled("Recommendation", explanation.recommendation)
        }
        .font(.callout)
        .textSelection(.enabled)
        .fixedSize(horizontal: false, vertical: true)
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    private func labeled(_ label: String, _ text: String) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(label).bold()
            OperatorQuestionMarkdown(markdown: text)
        }
    }
}
