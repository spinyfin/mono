import SwiftUI

struct FindingDecisionContent: View {
    let explanation: FindingDecisionExplanation
    @State private var showingDetails: Bool

    init(explanation: FindingDecisionExplanation, detailsExpanded: Bool = false) {
        self.explanation = explanation
        _showingDetails = State(initialValue: detailsExpanded)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            ForEach(Array(explanation.parts.enumerated()), id: \.offset) { index, text in
                VStack(alignment: .leading, spacing: 2) {
                    Text(FindingDecisionExplanation.headings[index]).bold()
                    OperatorQuestionMarkdown(markdown: text)
                }
            }
            Text("Recommendation: \(explanation.choice)").bold()
            OperatorQuestionMarkdown(markdown: explanation.reason)
            if let details = explanation.details, !details.isEmpty {
                DisclosureGroup("Technical details", isExpanded: $showingDetails) {
                    OperatorQuestionMarkdown(markdown: details)
                        .foregroundStyle(.secondary)
                }
                .disclosureGroupStyle(.fullRow)
            }
        }
        .font(.callout)
        .textSelection(.enabled)
        .fixedSize(horizontal: false, vertical: true)
    }
}

struct FindingRecommendationLabel: View {
    let choice: String
    let recommendedChoice: String?
    /// Stretch to the container (a stacked choice button) or hug the label (a
    /// button in a row).
    var fillsWidth = true

    var body: some View {
        if fillsWidth {
            VStack(alignment: .leading, spacing: 3) {
                Text(choice)
                if recommendedChoice == choice {
                    Label("Recommended", systemImage: "star.fill")
                        .font(.caption.bold()).foregroundStyle(Color.accentColor)
                }
            }
            .multilineTextAlignment(.leading)
            .fixedSize(horizontal: false, vertical: true)
            .frame(maxWidth: .infinity, alignment: .leading)
        } else {
            // A button in a row: a star marks the recommendation without
            // making this button taller than its neighbour.
            HStack(spacing: 3) {
                if recommendedChoice == choice {
                    Image(systemName: "star.fill")
                        .foregroundStyle(Color.accentColor)
                        .accessibilityLabel("Recommended")
                }
                Text(choice)
            }
        }
    }
}
