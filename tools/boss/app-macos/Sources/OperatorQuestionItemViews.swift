import SwiftUI

// ===========================================================================
// Pieces of a per-item decision card (a review-scope decision): the header that
// names and links the PR and the work item the decision is about, and one row
// per item with its summary, file link and expandable detail.
// ===========================================================================

/// Names the PR and the owning work item, each as a link when the card can
/// open it. Renders nothing when the engine recorded no subject.
struct OperatorQuestionSubjectHeader: View {
    let subject: OperatorQuestionSubject
    var onOpenWorkItem: ((String) -> Void)? = nil

    var body: some View {
        HStack(spacing: 10) {
            if let prURL = subject.prURL, let url = URL(string: prURL) {
                Link(destination: url) {
                    Label(subject.prLabel, systemImage: "arrow.triangle.pull")
                }
                .accessibilityIdentifier("operator-question-pr-link")
            } else if subject.prNumber != nil {
                Label(subject.prLabel, systemImage: "arrow.triangle.pull")
                    .accessibilityIdentifier("operator-question-pr-label")
            }
            if let name = subject.workItemName {
                if let id = subject.workItemID, let onOpenWorkItem {
                    Button {
                        onOpenWorkItem(id)
                    } label: {
                        Label(name, systemImage: "checklist")
                            .lineLimit(1)
                            .truncationMode(.tail)
                    }
                    .buttonStyle(.link)
                    .help("Open the work item that owns this PR")
                    .accessibilityIdentifier("operator-question-work-item-link")
                } else {
                    Label(name, systemImage: "checklist")
                        .lineLimit(1)
                        .truncationMode(.tail)
                        .accessibilityIdentifier("operator-question-work-item-label")
                }
            }
            Spacer(minLength: 0)
        }
        .font(.caption)
        .foregroundStyle(.secondary)
    }
}

/// One item of a per-item card: the plain-language summary, the file it
/// concerns as a link to the PR head, and the reviewer's detail behind a
/// disclosure.
struct OperatorQuestionItemRow: View {
    let item: OperatorChoiceItem
    let subject: OperatorQuestionSubject?
    var choices: [String] = []
    @State private var showingDetail = false

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            Text(item.label)
                .font(.caption.weight(.medium))
                .foregroundStyle(.primary)
                .fixedSize(horizontal: false, vertical: true)
                .accessibilityIdentifier("operator-question-item-label-\(item.id)")
            if let explanation = FindingDecisionExplanation(item.detail ?? "", choices: choices) {
                FindingDecisionContent(explanation: explanation)
            } else if let file = item.file {
                fileView(file)
            }
            if let detail = item.detail, FindingDecisionExplanation(detail, choices: choices) == nil {
                DisclosureGroup("Details", isExpanded: $showingDetail) {
                    Text(detail)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .textSelection(.enabled)
                        .fixedSize(horizontal: false, vertical: true)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .accessibilityIdentifier("operator-question-item-detail-\(item.id)")
                }
                .font(.caption)
                .accessibilityIdentifier("operator-question-item-details-\(item.id)")
            }
        }
    }

    @ViewBuilder
    private func fileView(_ file: String) -> some View {
        if let url = subject?.fileURL(file) {
            Link(destination: url) {
                Text(file)
                    .font(.system(.caption, design: .monospaced))
                    .lineLimit(1)
                    .truncationMode(.middle)
            }
            .help("Open this file at the PR head")
            .accessibilityIdentifier("operator-question-item-file-\(item.id)")
        } else {
            Text(file)
                .font(.system(.caption, design: .monospaced))
                .foregroundStyle(.secondary)
                .lineLimit(1)
                .truncationMode(.middle)
                .accessibilityIdentifier("operator-question-item-file-\(item.id)")
        }
    }
}

/// The choices for one item, all visible as full-width buttons. The chosen one
/// is filled and carries a check mark, so the selection reads at a glance and
/// is exposed to accessibility as selected. Used for every per-item decision,
/// whether it has one item or several.
struct OperatorQuestionItemChoiceButtons: View {
    let itemID: String
    let choices: [String]
    let selection: String?
    var recommendation: FindingDecisionExplanation? = nil
    let onSelect: (String) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            ForEach(Array(choices.enumerated()), id: \.offset) { index, choice in
                let selected = selection == choice
                Button {
                    onSelect(choice)
                } label: {
                    HStack(spacing: 6) {
                        Image(systemName: selected ? "checkmark.circle.fill" : "circle")
                            .accessibilityHidden(true)
                        FindingRecommendationLabel(choice: choice, recommendation: recommendation)
                    }
                }
                .buttonStyle(ChoiceButtonStyle(selected: selected, recommended: recommendation?.choice == choice))
                .help(choice)
                .accessibilityAddTraits(selected ? .isSelected : [])
                .accessibilityIdentifier("operator-question-item-\(itemID)-choice-\(index)")
            }
        }
    }

    /// True once every item has one of the offered choices.
    nonisolated static func isComplete(items: [OperatorChoiceItem], choices: [String], selections: [String: String]) -> Bool {
        items.allSatisfy { item in
            guard let selected = selections[item.id] else { return false }
            return choices.contains(selected)
        }
    }

    private struct ChoiceButtonStyle: ButtonStyle {
        let selected: Bool
        let recommended: Bool

        func makeBody(configuration: Configuration) -> some View {
            configuration.label
                .padding(.horizontal, 8)
                .padding(.vertical, 4)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(
                    RoundedRectangle(cornerRadius: 6)
                        .fill(selected ? Color.accentColor.opacity(0.22) : Color.secondary.opacity(0.10))
                )
                .overlay(
                    RoundedRectangle(cornerRadius: 6)
                        .strokeBorder(selected || recommended ? Color.accentColor : Color.secondary.opacity(0.35), lineWidth: selected || recommended ? 1.5 : 1)
                )
                .opacity(configuration.isPressed ? 0.7 : 1)
                .contentShape(RoundedRectangle(cornerRadius: 6))
        }
    }
}

/// Shared interaction state for immediate single-item answers and batched answers.
struct OperatorItemAnswerState {
    private(set) var selections: [String: String] = [:]

    func showsSubmit(_ question: OperatorQuestionPresentation) -> Bool {
        question.choiceItems.count > 1
    }

    func canSubmit(_ question: OperatorQuestionPresentation) -> Bool {
        showsSubmit(question) && !question.answerInFlight &&
            OperatorQuestionItemChoiceButtons.isComplete(
                items: question.choiceItems, choices: question.choices, selections: selections
            )
    }

    mutating func select(_ id: String, choice: String, question: OperatorQuestionPresentation,
                         onAnswer: ((OperatorAnswer) -> Void)?) {
        guard !question.answerInFlight, question.choiceItems.contains(where: { $0.id == id }),
              question.choices.contains(choice) else { return }
        selections[id] = choice
        if question.choiceItems.count == 1 {
            onAnswer?(.perItemChoice([id: choice]))
        }
    }

    func submit(_ question: OperatorQuestionPresentation, onAnswer: ((OperatorAnswer) -> Void)?) {
        guard canSubmit(question) else { return }
        onAnswer?(.perItemChoice(selections))
    }
}
