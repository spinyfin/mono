import BossQuestionExplanation
import SwiftUI

/// Mirrors `StuckPlanDecisionView`
/// (`tools/boss/app-macos/Sources/StuckPlanQuestionViews.swift`): the question,
/// the recommended choice with why, what it gives up, and what each choice does.
struct OwnerQuestionStuckPlanDecisionView: View {
    let plan: StuckPlanQuestion

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            markdown(plan.headline)
                .fontWeight(.semibold)

            VStack(alignment: .leading, spacing: 4) {
                heading("Recommended: \(plan.recommended)")
                if let why = plan.why {
                    markdown(why)
                }
                if let givesUp = plan.givesUp {
                    heading("What you give up")
                        .padding(.top, 4)
                    markdown(givesUp)
                }
            }
            .padding(10)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(
                RoundedRectangle(cornerRadius: 8)
                    .fill(Color.accentColor.opacity(0.1))
            )

            VStack(alignment: .leading, spacing: 8) {
                Text("What each choice does")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                    .textCase(.uppercase)
                ForEach(plan.choiceEffects, id: \.choice) { effect in
                    VStack(alignment: .leading, spacing: 2) {
                        heading(effect.choice)
                        markdown(effect.text)
                    }
                }
            }
        }
    }

    private func heading(_ text: String) -> some View {
        Text(text)
            .font(.callout.weight(.semibold))
            .fixedSize(horizontal: false, vertical: true)
    }

    private func markdown(_ text: String) -> ChatMarkdownText {
        ChatMarkdownText(text: text, replaceUnservedImages: true, preservesLineBreaks: true)
    }
}

/// One passage of the reasoning, as its own list row under its own heading.
struct OwnerQuestionStuckPlanPassageRow: View {
    let passage: StuckPlanQuestion.Passage
    @State private var isExpanded: Bool

    init(passage: StuckPlanQuestion.Passage, expanded: Bool) {
        self.passage = passage
        _isExpanded = State(initialValue: expanded)
    }

    /// The list row's scroll target.
    static func scrollID(_ kind: StuckPlanQuestion.Passage.Kind) -> String {
        "owner-question-passage-\(kind)"
    }

    var body: some View {
        Group {
            if passage.startsCollapsed {
                DisclosureGroup(isExpanded: $isExpanded) {
                    text.padding(.top, 4)
                } label: {
                    title
                }
            } else {
                VStack(alignment: .leading, spacing: 4) {
                    title
                    text
                }
                .padding(.vertical, 4)
            }
        }
        .id(Self.scrollID(passage.kind))
    }

    private var title: some View {
        Text(passage.heading)
            .font(.callout.weight(.semibold))
            .fixedSize(horizontal: false, vertical: true)
            .accessibilityAddTraits(.isHeader)
    }

    private var text: some View {
        ChatMarkdownText(text: passage.text, replaceUnservedImages: true, preservesLineBreaks: true)
    }
}
