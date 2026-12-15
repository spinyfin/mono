import SwiftUI

/// Five owner-facing sections, with an exact option label and reason. Legacy
/// text is left visible if it does not satisfy the complete presentation shape.
struct FindingDecisionExplanation: Equatable {
    static let headings = [
        "What this question is asking", "What the finding wants",
        "What the scope increase would be", "What happens if you drop it", "Recommendation"
    ]
    let parts: [String]
    let choice: String
    let reason: String
    let details: String?

    init?(_ text: String, choices: [String]) {
        let labels = Self.headings.map { "\($0):" } + ["Details:"]
        var parts: [String] = []
        var lines: [String] = []
        var next = 0
        for line in text.components(separatedBy: .newlines) {
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            if next < labels.count, trimmed == labels[next] {
                if next == 0 {
                    guard lines.allSatisfy({ $0.trimmingCharacters(in: .whitespaces).isEmpty }) else { return nil }
                } else {
                    parts.append(lines.joined(separator: "\n").trimmingCharacters(in: .whitespacesAndNewlines))
                }
                next += 1
                lines = []
            } else {
                if next < labels.count, labels.contains(trimmed) { return nil }
                lines.append(line)
            }
        }
        parts.append(lines.joined(separator: "\n").trimmingCharacters(in: .whitespacesAndNewlines))
        guard next >= 5, parts.prefix(5).allSatisfy({ !$0.isEmpty }) else { return nil }
        let recommendation = parts[4].split(separator: "\n", maxSplits: 1).map(String.init)
        guard recommendation.count == 2 else { return nil }
        let choice = recommendation[0].trimmingCharacters(in: .whitespacesAndNewlines)
        let reason = recommendation[1].trimmingCharacters(in: .whitespacesAndNewlines)
        guard choices.contains(choice), !reason.isEmpty else { return nil }
        self.parts = Array(parts.prefix(4))
        self.choice = choice
        self.reason = reason
        details = parts.count > 5 ? parts[5] : nil
    }
}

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
