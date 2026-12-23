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

/// One item of a per-item card: either a plain scope-gate item (plain-language
/// summary, file link, and expandable detail) or a structured finding item
/// (finding id, severity badge, title, one-line summary, file + review link,
/// per-finding recommendation, and worker evidence collapsed by default).
struct OperatorQuestionItemRow: View {
    let item: OperatorChoiceItem
    let subject: OperatorQuestionSubject?
    var choices: [String] = []
    /// Card rendering: the finding id, severity and question only. The summary,
    /// file link, recommendation, evidence and explanation are in the question
    /// window, which `onShowDetails` opens.
    var compact = false
    var onShowDetails: (() -> Void)? = nil
    @State private var showingDetail = false
    @State private var showingEvidence = false

    var body: some View {
        let explanation = item.detail.flatMap { FindingDecisionExplanation($0, choices: choices) }
        VStack(alignment: .leading, spacing: 6) {
            if let severity = item.severity {
                HStack(alignment: .firstTextBaseline, spacing: 5) {
                    Text(item.id)
                        .font(.system(.caption2, design: .monospaced).weight(.semibold))
                        .padding(.horizontal, 4)
                        .padding(.vertical, 1)
                        .background(RoundedRectangle(cornerRadius: 4).fill(Color.secondary.opacity(0.16)))
                        .accessibilityIdentifier("operator-question-item-id-\(item.id)")
                    Text(severity.uppercased())
                        .font(.caption2.weight(.semibold))
                        .foregroundStyle(Self.severityColor(severity))
                        .padding(.horizontal, 4)
                        .padding(.vertical, 1)
                        .background(RoundedRectangle(cornerRadius: 4).fill(Self.severityColor(severity).opacity(0.14)))
                        .accessibilityIdentifier("operator-question-item-severity-\(item.id)")
                }
            }
            // The per-finding question is the decision this row is asking;
            // keep it larger than the card's generic heading so it is what is read first.
            Text(OperatorQuestionSummaryText.attributed(item.label))
                .font(.headline)
                .foregroundStyle(.primary)
                .fixedSize(horizontal: false, vertical: true)
                .frame(maxWidth: .infinity, alignment: .leading)
                .contentShape(Rectangle())
                .onTapGesture { if compact { onShowDetails?() } }
                .help(compact && onShowDetails != nil ? "Open the full question" : "")
                .accessibilityAddTraits(.isHeader)
                .accessibilityIdentifier("operator-question-item-label-\(item.id)")
            if !compact, let summary = item.summary {
                Text(OperatorQuestionSummaryText.attributed(summary))
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                    .accessibilityIdentifier("operator-question-item-summary-\(item.id)")
            }
            if !compact, item.file != nil || item.sourceURL != nil {
                HStack(spacing: 8) {
                    if let file = item.file {
                        fileView(file)
                    }
                    if let sourceURL = item.sourceURL, let url = URL(string: sourceURL) {
                        Link(destination: url) {
                            Label(item.sourceLabel ?? "Review report", systemImage: "doc.text.magnifyingglass")
                                .font(.caption)
                                .lineLimit(1)
                        }
                        .help("Open the review comment or PR report for \(item.id)")
                        .accessibilityIdentifier("operator-question-item-source-\(item.id)")
                    }
                    Spacer(minLength: 0)
                }
            }
            if !compact, let recommendation = item.recommendation {
                HStack(alignment: .firstTextBaseline, spacing: 4) {
                    if item.recommendedChoice != nil {
                        Image(systemName: "star.fill")
                            .font(.caption2)
                            .foregroundStyle(Color.accentColor)
                            .accessibilityHidden(true)
                        OperatorQuestionMarkdown(markdown: "**Recommendation:** \(recommendation)", fontScale: 11.0 / 13.0)
                    } else {
                        OperatorQuestionMarkdown(markdown: recommendation, fontScale: 11.0 / 13.0)
                            .foregroundStyle(.secondary)
                    }
                }
                .fixedSize(horizontal: false, vertical: true)
                .accessibilityIdentifier("operator-question-item-recommendation-\(item.id)")
            }
            if !compact, let evidence = item.evidence {
                DisclosureGroup("Worker evidence", isExpanded: $showingEvidence) {
                    EngineText(evidence)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .textSelection(.enabled)
                        .fixedSize(horizontal: false, vertical: true)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .accessibilityIdentifier("operator-question-item-evidence-\(item.id)")
                }
                .disclosureGroupStyle(.fullRow)
                .font(.caption)
                .accessibilityIdentifier("operator-question-item-evidence-toggle-\(item.id)")
            }
            if compact {
                EmptyView()
            } else if let explanation {
                FindingDecisionContent(explanation: explanation)
            } else if let detail = item.detail {
                DisclosureGroup("Details", isExpanded: $showingDetail) {
                    OperatorQuestionMarkdown(markdown: detail, fontScale: 11.0 / 13.0)
                        .foregroundStyle(.secondary)
                        .accessibilityIdentifier("operator-question-item-detail-\(item.id)")
                }
                .disclosureGroupStyle(.fullRow)
                .font(.caption)
                .accessibilityIdentifier("operator-question-item-details-\(item.id)")
            }
        }
    }

    private static func severityColor(_ severity: String) -> Color {
        switch severity.lowercased() {
        case "critical": return .red
        case "high": return .orange
        case "medium": return .yellow
        default: return .secondary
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
    var recommendedChoice: String? = nil
    var scopeDeferral: ScopeDeferralStatus? = nil
    let onSelect: (String) -> Void

    var body: some View {
        let effectiveRecommended = recommendedChoice ?? recommendation?.choice
        VStack(alignment: .leading, spacing: 4) {
            ForEach(Array(choices.enumerated()), id: \.offset) { index, choice in
                let selected = selection == choice
                let isRecommended = effectiveRecommended == choice
                Button {
                    onSelect(choice)
                } label: {
                    HStack(spacing: 6) {
                        Image(systemName: selected ? "checkmark.circle.fill" : "circle")
                            .accessibilityHidden(true)
                        FindingRecommendationLabel(choice: choice, recommendedChoice: effectiveRecommended)
                    }
                }
                .buttonStyle(ChoiceButtonStyle(selected: selected, recommended: isRecommended))
                .help(choice)
                .accessibilityAddTraits(selected ? .isSelected : [])
                .accessibilityIdentifier("operator-question-item-\(itemID)-choice-\(index)")
                if let effect = index == 0 ? scopeDeferral?.confirmEffect : scopeDeferral?.rejectEffect {
                    Text(effect)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                        .accessibilityIdentifier("operator-question-item-\(itemID)-effect-\(index)")
                }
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
    /// Unsent typed answers by question id, so the card and sheet share one draft.
    var replyDrafts: [String: String] = [:]

    func reply(to question: OperatorQuestionPresentation) -> String {
        (replyDrafts[question.questionID] ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
    }

    func sendReply(_ question: OperatorQuestionPresentation, onAnswer: ((OperatorAnswer) -> Void)?) {
        let reply = reply(to: question)
        guard !question.answerInFlight, question.replyChoice != nil, !reply.isEmpty else { return }
        onAnswer?(.text(reply))
    }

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

    /// One-click bulk convenience action: assign `choice` to every item and submit immediately.
    mutating func selectAll(_ choice: String, question: OperatorQuestionPresentation,
                            onAnswer: ((OperatorAnswer) -> Void)?) {
        guard !question.answerInFlight, !question.choiceItems.isEmpty,
              question.choices.contains(choice) else { return }
        var all: [String: String] = [:]
        for item in question.choiceItems {
            all[item.id] = choice
        }
        selections = all
        onAnswer?(.perItemChoice(all))
    }
}
