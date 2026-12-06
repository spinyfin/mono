import SwiftUI

// ===========================================================================
// The inline question on a Doing ▸ Queued card: what a blocked
// worker asked the user, a "Why?" disclosure with the full detail, and
// two buttons — Yes / No, or the names the engine gave the two actions — or
// one button per option for a multiple-choice question. A per-item question
// shows each item's choices as visible buttons with the chosen one marked.
//
// Equatable over its own [[OperatorQuestionPresentation]] so a live-status
// flip elsewhere on the card does not re-lay-out the block. The answer
// closure stays outside `==`, like every other card action.
// ===========================================================================

/// Inputs the question block paints. `nil` for every card that is not
/// awaiting an answer, so ordinary cards pay nothing.
struct WorkBoardCardOperatorQuestionSlice: Equatable {
    let presentation: OperatorQuestionPresentation

    init(presentation: OperatorQuestionPresentation) {
        self.presentation = presentation
    }

    init?(snapshot: WorkCardSnapshot) {
        guard let presentation = snapshot.operatorQuestion else { return nil }
        self.init(presentation: presentation)
    }
}

struct WorkBoardCardOperatorQuestion: View, @MainActor Equatable {
    let slice: WorkBoardCardOperatorQuestionSlice
    /// Invoked with the user's answer. The card never applies it
    /// locally: the engine's `work_item_updated` reply moves the card.
    var onAnswer: ((OperatorAnswer) -> Void)? = nil
    var onDismiss: (() -> Void)? = nil
    /// Opens the work item a per-item decision is about, by id.
    var onOpenWorkItem: ((String) -> Void)? = nil

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.slice == rhs.slice
    }

    var body: some View {
        OperatorQuestionBody(
            question: slice.presentation,
            onAnswer: onAnswer,
            onDismiss: onDismiss,
            onOpenWorkItem: onOpenWorkItem
        )
    }
}

/// Shared question controls for the kanban card and Navigator Attention slot.
/// Closures stay outside any Equatable wrapper so a live-status flip does
/// not rebuild the buttons.
struct OperatorQuestionBody: View {
    let question: OperatorQuestionPresentation
    var onAnswer: ((OperatorAnswer) -> Void)? = nil
    var onDismiss: (() -> Void)? = nil
    var onOpenWorkItem: ((String) -> Void)? = nil

    @State private var showingDetail = false
    @State private var itemAnswers = OperatorItemAnswerState()

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            if let subject = question.subject {
                OperatorQuestionSubjectHeader(subject: subject, onOpenWorkItem: onOpenWorkItem)
            }
            if let explanation = FindingDecisionExplanation(question.explanation, choices: question.choices) {
                Text(question.text)
                    .font(.callout.weight(.medium))
                    .foregroundStyle(.primary)
                    .multilineTextAlignment(.leading)
                    .lineLimit(OperatorQuestionPresentation.inlineLineLimit)
                    .truncationMode(.tail)
                    .fixedSize(horizontal: false, vertical: true)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .help(question.text)
                    .accessibilityIdentifier("operator-question-text")
                FindingDecisionContent(explanation: explanation)
            } else if let explanation = OperatorQuestionExplanation(question.explanation, optionLabels: question.optionLabels, choices: question.choices) {
                OperatorQuestionDecisionContent(question: question.text, explanation: explanation)
            } else {
                // Three lines inline; the whole text is in the tooltip and the
                // "Why?" popover. Validation caps a question at 500 characters
                // so the inline rendering is the common case.
                Text(question.text)
                    .font(.callout.weight(.medium))
                    .foregroundStyle(.primary)
                    .multilineTextAlignment(.leading)
                    .lineLimit(OperatorQuestionPresentation.inlineLineLimit)
                    .truncationMode(.tail)
                    .fixedSize(horizontal: false, vertical: true)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .help(question.text)
                    .accessibilityIdentifier("operator-question-text")
            }

            if let provenance = question.provenance {
                Text(provenance.origin.caption)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                    .accessibilityIdentifier("operator-question-provenance")
            }

            if question.preparing {
                Text("Preparing a plain-language explanation and recommendation…")
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("operator-question-preparing")
            }
            answerControls

            if let error = question.errorMessage {
                Text(error)
                    .font(.caption)
                    .foregroundStyle(.red)
                    .fixedSize(horizontal: false, vertical: true)
                    .accessibilityIdentifier("operator-question-error")
            }
        }
    }

    @ViewBuilder
    private var answerControls: some View {
        if !question.choiceItems.isEmpty {
            // Every item shows all of its choices as buttons, with the chosen
            // one marked — never a drop-down, so the options are visible
            // without opening anything. A single item answers on the click;
            // several are collected and sent together with Submit (or one-click
            // bulk convenience buttons when the engine supplies `bulkLabels`).
            let showsSubmit = itemAnswers.showsSubmit(question)
            VStack(alignment: .leading, spacing: 8) {
                ForEach(question.choiceItems, id: \.id) { item in
                    let itemBlock = VStack(alignment: .leading, spacing: 5) {
                        OperatorQuestionItemRow(item: item, subject: question.subject, choices: question.choices)
                        OperatorQuestionItemChoiceButtons(
                            itemID: item.id,
                            choices: question.choices,
                            selection: itemAnswers.selections[item.id],
                            recommendation: FindingDecisionExplanation(item.detail ?? "", choices: question.choices),
                            recommendedChoice: item.recommendedChoice
                        ) { choice in
                            itemAnswers.select(item.id, choice: choice, question: question, onAnswer: onAnswer)
                        }
                    }
                    if item.severity != nil {
                        itemBlock
                            .padding(8)
                            .background(
                                RoundedRectangle(cornerRadius: 8)
                                    .fill(Color.secondary.opacity(0.06))
                            )
                            .overlay(
                                RoundedRectangle(cornerRadius: 8)
                                    .strokeBorder(Color.secondary.opacity(0.18), lineWidth: 1)
                            )
                    } else {
                        itemBlock
                    }
                }
                if showsSubmit, question.bulkLabels.count == question.choices.count {
                    HStack(spacing: 6) {
                        ForEach(Array(zip(question.bulkLabels, question.choices).enumerated()), id: \.offset) { index, pair in
                            Button(pair.0) {
                                itemAnswers.selectAll(pair.1, question: question, onAnswer: onAnswer)
                            }
                            .buttonStyle(.bordered)
                            .help("Choose \"\(pair.1)\" for all \(question.choiceItems.count) items")
                            .accessibilityIdentifier("operator-question-bulk-\(index)")
                        }
                        Spacer(minLength: 0)
                    }
                }
                HStack(spacing: 8) {
                    whyButton
                    dismissButton
                    Spacer(minLength: 0)
                    if showsSubmit {
                        Button("Submit") {
                            itemAnswers.submit(question, onAnswer: onAnswer)
                        }
                        .disabled(!itemAnswers.canSubmit(question))
                        .accessibilityIdentifier("operator-question-submit")
                    }
                }
            }
            .controlSize(.small)
            .disabled(question.answerInFlight)
        } else if question.choices.isEmpty {
            HStack(spacing: 8) {
                whyButton
                dismissButton
                Spacer(minLength: 0)
                // No default action on either button: a stray Return must not
                // authorize a bypass. A question whose answers are distinct
                // actions shows the engine's names for them; the answer sent
                // is still the yes/no the position stands for.
                Button(question.optionLabels?.yes ?? "Yes") { onAnswer?(.yesNo(true)) }
                    .accessibilityIdentifier("operator-question-yes")
                Button(question.optionLabels?.no ?? "No") { onAnswer?(.yesNo(false)) }
                    .accessibilityIdentifier("operator-question-no")
            }
            .controlSize(.small)
            .disabled(question.answerInFlight)
        } else {
            // One button per option, in the worker's order. The label is the
            // string the engine records, so the click is the answer.
            VStack(alignment: .leading, spacing: 6) {
                HStack(spacing: 8) {
                    whyButton
                    dismissButton
                }
                ForEach(Array(question.choices.enumerated()), id: \.offset) { index, choice in
                    Button {
                        onAnswer?(.multipleChoice(choice))
                    } label: {
                        FindingRecommendationLabel(choice: choice, recommendation: FindingDecisionExplanation(question.explanation, choices: question.choices))
                    }
                    .help(choice)
                    .accessibilityIdentifier("operator-question-choice-\(index)")
                }
            }
            .controlSize(.small)
            .disabled(question.answerInFlight)
        }
    }

    private var dismissButton: some View {
        Button("Dismiss") { onDismiss?() }
            .help("Close this question without answering. Work stays blocked until explicitly started.")
            .accessibilityIdentifier("operator-question-dismiss")
    }

    private var whyButton: some View {
        Button("Why?") { showingDetail.toggle() }
            .buttonStyle(.link)
            .controlSize(.small)
            .popover(isPresented: $showingDetail, arrowEdge: .bottom) {
                OperatorQuestionDetailPopover(question: question)
            }
            .accessibilityIdentifier("operator-question-why")
    }
}

/// Plain context and answer meanings precede all technical evidence. Legacy
/// explanations remain readable in full; details are expandable, never truncated.
struct OperatorQuestionDetailPopover: View {
    let question: OperatorQuestionPresentation
    @State private var showingTechnicalDetails = false
    @State private var showingOriginalQuestion = false

    init(question: OperatorQuestionPresentation, detailsExpanded: Bool = false, originalExpanded: Bool = false) {
        self.question = question
        _showingTechnicalDetails = State(initialValue: detailsExpanded)
        _showingOriginalQuestion = State(initialValue: originalExpanded)
    }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 10) {
                if let explanation = FindingDecisionExplanation(question.explanation, choices: question.choices) {
                    section("Question", question.text)
                    FindingDecisionContent(explanation: explanation)
                } else if let explanation = OperatorQuestionExplanation(question.explanation, optionLabels: question.optionLabels, choices: question.choices) {
                    OperatorQuestionDecisionContent(question: question.text, explanation: explanation)
                } else {
                    section("Question", question.text)
                    if !question.explanation.isEmpty {
                        section("Why the worker is asking", question.explanation)
                    }
                }
                if let provenance = question.provenance {
                    section(provenance.origin.caption, provenance.decisionSummary ?? "No coordinator summary recorded.")
                    if let original = provenance.originalQuestion {
                        DisclosureGroup("Worker's original question", isExpanded: $showingOriginalQuestion) {
                            VStack(alignment: .leading, spacing: 10) {
                                section("Question", original.text)
                                section("Explanation", original.explanation)
                                if let summary = original.runSummary {
                                    section("Run summary", summary)
                                }
                            }
                        }
                        .accessibilityIdentifier("operator-question-original")
                    }
                }
                DisclosureGroup("Details", isExpanded: $showingTechnicalDetails) {
                    VStack(alignment: .leading, spacing: 10) {
                        if let details = OperatorQuestionExplanation(question.explanation, optionLabels: question.optionLabels, choices: question.choices)?.details {
                            section("Technical details", details)
                        }
                        if let proposed = question.prerequisiteTask {
                            if proposed.existing {
                                section("Existing task", proposed.name)
                                if let pullRequest = proposed.pullRequest, !pullRequest.isEmpty {
                                    section("Pull request", pullRequest)
                                }
                            } else {
                                section("Proposed task", proposed.name)
                                section("Proposed brief", proposed.brief)
                            }
                        }
                        if let summary = question.runSummary {
                            section("Run summary", summary)
                        } else if question.provenance?.origin != .raisedByCoordinator {
                            section("Run summary", "No run summary recorded.")
                        }
                    }
                }
                if let asked = Self.askedLabel(question.askedAt) {
                    section("Asked", asked)
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(12)
        }
        .frame(width: 340)
        .frame(maxHeight: 520)
    }

    static func askedLabel(_ raw: String) -> String? {
        guard let absolute = AutomationTime.absolute(raw) else { return nil }
        return "\(absolute) (\(AutomationTime.relative(raw, now: Date())))"
    }

    private func section(_ title: String, _ body: String) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(title)
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)
                .textCase(.uppercase)
            Text(body)
                .font(.callout)
                .textSelection(.enabled)
                .fixedSize(horizontal: false, vertical: true)
        }
    }
}
