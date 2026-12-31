import BossQuestionExplanation
import SwiftUI

extension OperatorQuestionPresentation {
    var stuckPlan: StuckPlanQuestion? {
        StuckPlanQuestion(questionText: text, explanation: explanation, choices: choices)
    }
}

/// The top of the stuck-plan window: the question, the recommended choice with
/// why, what it gives up, and what each choice does.
struct StuckPlanDecisionView: View {
    let plan: StuckPlanQuestion

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            OperatorQuestionMarkdown(markdown: plan.headline, fontScale: 15.0 / 13.0)
                .fontWeight(.semibold)
                .accessibilityIdentifier("operator-question-text")

            VStack(alignment: .leading, spacing: 5) {
                heading("Recommended: \(plan.recommended)")
                if let why = plan.why {
                    OperatorQuestionMarkdown(markdown: why)
                }
                if let givesUp = plan.givesUp {
                    heading("What you give up")
                        .padding(.top, 4)
                    OperatorQuestionMarkdown(markdown: givesUp)
                }
            }
            .padding(10)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(
                RoundedRectangle(cornerRadius: 8)
                    .fill(Color.accentColor.opacity(0.08))
            )

            VStack(alignment: .leading, spacing: 6) {
                Text("What each choice does")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                    .textCase(.uppercase)
                ForEach(plan.choiceEffects, id: \.choice) { effect in
                    VStack(alignment: .leading, spacing: 2) {
                        heading(effect.choice)
                        OperatorQuestionMarkdown(markdown: effect.text)
                    }
                }
            }
            .padding(.bottom, 4)
        }
    }

    private func heading(_ text: String) -> some View {
        Text(text)
            .font(.callout.bold())
            .textSelection(.enabled)
            .fixedSize(horizontal: false, vertical: true)
    }
}

/// The reasoning behind the decision, each passage under its own heading.
struct StuckPlanPassagesView: View {
    let passages: [StuckPlanQuestion.Passage]
    /// Opens the passages that otherwise start collapsed.
    var expanded = false

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            ForEach(passages) { passage in
                Divider()
                StuckPlanPassageView(passage: passage, expanded: expanded)
            }
        }
        .padding(.top, 6)
    }
}

private struct StuckPlanPassageView: View {
    let passage: StuckPlanQuestion.Passage
    @State private var isExpanded: Bool

    init(passage: StuckPlanQuestion.Passage, expanded: Bool) {
        self.passage = passage
        _isExpanded = State(initialValue: expanded)
    }

    var body: some View {
        if passage.startsCollapsed {
            DisclosureGroup(isExpanded: $isExpanded) {
                text.padding(.top, 4)
            } label: {
                title
            }
            .disclosureGroupStyle(.fullRow)
        } else {
            VStack(alignment: .leading, spacing: 4) {
                title
                text
            }
        }
    }

    private var title: some View {
        Text(passage.heading)
            .font(.callout.weight(.semibold))
            .accessibilityAddTraits(.isHeader)
    }

    private var text: some View {
        OperatorQuestionMarkdown(markdown: passage.text)
    }
}
