import SwiftUI

/// The full decision text, shown in the question window. Each section's body
/// is rendered as markdown; the card shows only the question headline.
struct OperatorQuestionDecisionContent: View {
    let question: String
    let explanation: OperatorQuestionExplanation

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            OperatorQuestionMarkdown(markdown: explanation.context)
            OperatorQuestionMarkdown(markdown: question, fontScale: 1.0)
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

/// Uses plain text so the recorded worker wording is displayed verbatim.
struct OperatorQuestionStoppedReason: View {
    let reason: String
    @State private var expanded: Bool

    init(reason: String, expanded: Bool = false) {
        self.reason = reason
        _expanded = State(initialValue: expanded)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text("Why it stopped").font(.callout.bold())
            Text(reason)
                .font(.callout)
                .lineLimit(expanded ? nil : 3)
                .fixedSize(horizontal: false, vertical: true)
                .textSelection(.enabled)
                .accessibilityIdentifier("operator-question-stopped-reason")
            if reason != "The worker gave no reason" {
                FullRowDisclosureHeader(isExpanded: $expanded) {
                    Text(expanded ? "Show less" : "Show full reason")
                }
                .font(.caption)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}
