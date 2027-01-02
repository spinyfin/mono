import BossQuestionExplanation
import SwiftUI

// ===========================================================================
// The inline question on a Doing ▸ Queued card: a short summary of what a
// blocked worker asked the user — the one-line question and, for a per-item
// question, each item's headline — plus the answer buttons, with the
// recommended option marked. Everything longer (the explanation, what each
// answer does, the recommendation, evidence) is in the full-question sheet the
// card's "Details" button, or a tap on the question, opens. The sheet carries
// the same answer controls, so answering there is the same as on the card.
// Two buttons — Yes / No, or the names the engine gave the two actions — or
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
/// not rebuild the buttons. Shows the compact summary; "Details" (or a tap on
/// the question) opens the full question in a sheet.
struct OperatorQuestionBody: View {
    let question: OperatorQuestionPresentation
    var onAnswer: ((OperatorAnswer) -> Void)? = nil
    var onDismiss: (() -> Void)? = nil
    var onOpenWorkItem: ((String) -> Void)? = nil

    var answers: Binding<OperatorItemAnswerState>? = nil

    @State private var showingDetail = false
    /// Shared with the sheet so a half-made multi-item selection is the same
    /// selection in both places.
    @State private var itemAnswers = OperatorItemAnswerState()

    var body: some View {
        OperatorQuestionContent(
            question: question,
            style: .summary,
            itemAnswers: answers ?? $itemAnswers,
            onAnswer: onAnswer,
            onDismiss: onDismiss,
            onOpenWorkItem: onOpenWorkItem,
            onShowDetails: { showingDetail = true }
        )
        .sheet(isPresented: $showingDetail) {
            OperatorQuestionFullView(
                question: question,
                itemAnswers: answers ?? $itemAnswers,
                onAnswer: onAnswer,
                onDismiss: {
                    showingDetail = false
                    onDismiss?()
                },
                onOpenWorkItem: onOpenWorkItem,
                onClose: { showingDetail = false }
            )
        }
    }
}

/// The question and its answer controls, at one of two levels of detail. The
/// card uses `.summary`; the question sheet uses `.full`. Both share the answer
/// buttons, so an answer means the same wherever it is given.
struct OperatorQuestionContent: View {
    enum Style { case summary, full }

    let question: OperatorQuestionPresentation
    let style: Style
    @Binding var itemAnswers: OperatorItemAnswerState
    var onAnswer: ((OperatorAnswer) -> Void)? = nil
    var onDismiss: (() -> Void)? = nil
    var onOpenWorkItem: ((String) -> Void)? = nil
    /// Opens the full question. `nil` in `.full`, which already is it.
    var onShowDetails: (() -> Void)? = nil

    var stoppedReasonExpanded = false
    var passagesExpanded = false
    @State private var promptText = ""

    private var isSummary: Bool { style == .summary }

    var body: some View {
        let stuckPlan = question.stuckPlan
        VStack(alignment: .leading, spacing: 6) {
            if let subject = question.subject {
                OperatorQuestionSubjectHeader(subject: subject, onOpenWorkItem: onOpenWorkItem)
            }
            questionBody(stuckPlan)

            if let condition = question.personConfirmation {
                OperatorQuestionPersonConfirmationView(condition: condition, compact: isSummary)
            }

            if let scopeDeferral = question.scopeDeferral {
                OperatorQuestionScopeDeferralView(
                    status: scopeDeferral,
                    onOpenWorkItem: onOpenWorkItem
                )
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

            // Below the answer buttons, so the decision and its choices are
            // what the window opens on.
            if !isSummary, let stuckPlan {
                StuckPlanPassagesView(passages: stuckPlan.passages, expanded: passagesExpanded)
            }
        }
    }

    @ViewBuilder
    private func questionBody(_ stuckPlan: StuckPlanQuestion?) -> some View {
        if isSummary {
            summaryQuestionText(stuckPlan)
        } else if let stuckPlan {
            StuckPlanDecisionView(plan: stuckPlan)
        } else if let explanation = FindingDecisionExplanation(question.explanation, choices: question.choices) {
            fullQuestionText
            FindingDecisionContent(explanation: explanation)
        } else if let explanation = OperatorQuestionExplanation(question.explanation, optionLabels: question.optionLabels, choices: question.choices) {
            VStack(alignment: .leading, spacing: 6) {
                if let reason = question.stoppedReason {
                    OperatorQuestionStoppedReason(reason: reason, expanded: stoppedReasonExpanded)
                }
                OperatorQuestionDecisionContent(question: question.text, explanation: explanation)
            }
        } else {
            fullQuestionText
            if !question.explanation.isEmpty {
                VStack(alignment: .leading, spacing: 2) {
                    Text("Why the worker is asking")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(.secondary)
                        .textCase(.uppercase)
                    OperatorQuestionMarkdown(markdown: question.explanation)
                }
            }
        }
    }

    /// The option the question's own recommendation points at, for marking.
    private var recommendedChoice: String? {
        OwnerQuestionPresentation.recommendedChoice(
            explanation: question.explanation, choices: question.choices,
            yes: question.optionLabels?.yes, no: question.optionLabels?.no
        )
    }

    private var yesHelp: String {
        question.personConfirmation == nil ? yesNoLabels.yes : "Continue now"
    }

    private var noHelp: String {
        question.personConfirmation.map { "Wait until a person confirms: \($0.name)" } ?? yesNoLabels.no
    }

    private var yesNoLabels: (yes: String, no: String) {
        OwnerQuestionPresentation.yesNoLabels(
            yes: question.optionLabels?.yes, no: question.optionLabels?.no,
            waitsForPerson: question.personConfirmation != nil
        )
    }

    private var recommendedYesNo: String? {
        OwnerQuestionPresentation.recommendedYesNo(
            explanation: question.explanation,
            yes: question.optionLabels?.yes, no: question.optionLabels?.no,
            waitsForPerson: question.personConfirmation != nil
        )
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
                        OperatorQuestionItemRow(
                            item: item, subject: question.subject, choices: question.choices,
                            compact: isSummary, onShowDetails: onShowDetails
                        )
                        if let status = item.scopeDeferral {
                            OperatorQuestionScopeDeferralView(
                                status: status, showsEffects: false, onOpenWorkItem: onOpenWorkItem
                            )
                        }
                        OperatorQuestionItemChoiceButtons(
                            itemID: item.id,
                            choices: question.choices,
                            selection: itemAnswers.selections[item.id],
                            recommendation: FindingDecisionExplanation(item.detail ?? "", choices: question.choices),
                            recommendedChoice: item.recommendedChoice,
                            scopeDeferral: item.scopeDeferral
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
                    detailsButton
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
        } else if question.answerType == .prompt {
            VStack(alignment: .leading, spacing: 6) {
                HStack(spacing: 8) {
                    detailsButton
                    dismissButton
                    Spacer(minLength: 0)
                }
                TextField("Answer", text: $promptText)
                    .textFieldStyle(.roundedBorder)
                    .accessibilityIdentifier("operator-question-prompt")
                HStack(spacing: 8) {
                    Spacer(minLength: 0)
                    Button("Submit") {
                        let value = promptText.trimmingCharacters(in: .whitespacesAndNewlines)
                        guard !value.isEmpty else { return }
                        onAnswer?(.prompt(value))
                    }
                    .disabled(promptText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    .accessibilityIdentifier("operator-question-submit")
                }
            }
            .controlSize(.small)
            .disabled(question.answerInFlight)
        } else if question.choices.isEmpty {
            HStack(spacing: 8) {
                detailsButton
                dismissButton
                Spacer(minLength: 0)
                // No default action on either button: a stray Return must not
                // authorize a bypass. A question whose answers are distinct
                // actions shows the engine's names for them; the answer sent
                // is still the yes/no the position stands for.
                Button { onAnswer?(.yesNo(true)) } label: {
                    FindingRecommendationLabel(choice: yesNoLabels.yes, recommendedChoice: recommendedYesNo, fillsWidth: false)
                }
                .help(yesHelp)
                .accessibilityIdentifier("operator-question-yes")
                Button { onAnswer?(.yesNo(false)) } label: {
                    FindingRecommendationLabel(choice: yesNoLabels.no, recommendedChoice: recommendedYesNo, fillsWidth: false)
                }
                .help(noHelp)
                .accessibilityIdentifier("operator-question-no")
            }
            .controlSize(.small)
            .disabled(question.answerInFlight)
        } else {
            // One button per option, in the worker's order. The label is the
            // string the engine records, so the click is the answer.
            VStack(alignment: .leading, spacing: 6) {
                HStack(spacing: 8) {
                    detailsButton
                    dismissButton
                }
                ForEach(Array(question.choices.enumerated()), id: \.offset) { index, choice in
                    Button {
                        onAnswer?(.multipleChoice(choice))
                    } label: {
                        FindingRecommendationLabel(choice: choice, recommendedChoice: recommendedChoice)
                    }
                    .help(choice)
                    .accessibilityIdentifier("operator-question-choice-\(index)")
                }
            }
            .controlSize(.small)
            .disabled(question.answerInFlight)
        }
    }

    /// Card-level prompt: the one-line question with no markdown syntax showing.
    /// When each finding has its own question, this is supporting context and
    /// the per-finding label is the headline. Tapping it opens the full question.
    /// A stuck-plan headline is already a short, complete question, so it is
    /// never cut to the inline line limit.
    private func summaryQuestionText(_ stuckPlan: StuckPlanQuestion?) -> some View {
        let perFinding = !question.choiceItems.isEmpty
        let text = stuckPlan?.headline ?? question.text
        return Text(OperatorQuestionSummaryText.attributed(text))
            .font(perFinding ? .caption : .callout.weight(.medium))
            .foregroundStyle(perFinding ? .secondary : .primary)
            .multilineTextAlignment(.leading)
            .lineLimit(stuckPlan == nil ? OperatorQuestionPresentation.inlineLineLimit : nil)
            .truncationMode(.tail)
            .fixedSize(horizontal: false, vertical: true)
            .frame(maxWidth: .infinity, alignment: .leading)
            .contentShape(Rectangle())
            .onTapGesture { onShowDetails?() }
            .help(onShowDetails == nil ? OperatorQuestionSummaryText.plain(text) : "Open the full question")
            .accessibilityIdentifier("operator-question-text")
    }

    private var fullQuestionText: some View {
        OperatorQuestionMarkdown(markdown: question.text, fontScale: 14.0 / 13.0)
            .fontWeight(.medium)
            .accessibilityIdentifier("operator-question-text")
    }

    private var dismissButton: some View {
        Button("Dismiss") { onDismiss?() }
            .help("Close this question without answering. Work stays blocked until explicitly started.")
            .accessibilityIdentifier("operator-question-dismiss")
    }

    @ViewBuilder
    private var detailsButton: some View {
        if let onShowDetails {
            Button("Details") { onShowDetails() }
                .buttonStyle(.link)
                .controlSize(.small)
                .help("Open the full question, what each answer does, and the recommendation")
                .accessibilityIdentifier("operator-question-details")
        }
    }
}

/// The full question: the whole body rendered as markdown, what each answer
/// does, the recommendation, and the evidence behind them — with the same
/// answer controls as the card. Shown in a sheet from the card's "Details".
/// Plain context and answer meanings precede all technical evidence; nothing
/// is truncated, and technical details stay expandable.
struct OperatorQuestionFullView: View {
    let question: OperatorQuestionPresentation
    @Binding var itemAnswers: OperatorItemAnswerState
    var onAnswer: ((OperatorAnswer) -> Void)? = nil
    var onDismiss: (() -> Void)? = nil
    var onOpenWorkItem: ((String) -> Void)? = nil
    var onClose: (() -> Void)? = nil
    var stoppedReasonExpanded: Bool
    var passagesExpanded: Bool
    /// The sheet's height limit. Component capture raises it to show a whole
    /// expanded question in one image.
    var maxHeight: CGFloat
    @State private var showingTechnicalDetails = false
    @State private var showingOriginalQuestion = false

    init(
        question: OperatorQuestionPresentation,
        itemAnswers: Binding<OperatorItemAnswerState> = .constant(OperatorItemAnswerState()),
        detailsExpanded: Bool = false,
        originalExpanded: Bool = false,
        stoppedReasonExpanded: Bool = false,
        passagesExpanded: Bool = false,
        maxHeight: CGFloat = OperatorQuestionFullView.size.height,
        onAnswer: ((OperatorAnswer) -> Void)? = nil,
        onDismiss: (() -> Void)? = nil,
        onOpenWorkItem: ((String) -> Void)? = nil,
        onClose: (() -> Void)? = nil
    ) {
        self.maxHeight = maxHeight
        self.question = question
        self.stoppedReasonExpanded = stoppedReasonExpanded
        self.passagesExpanded = passagesExpanded
        _itemAnswers = itemAnswers
        self.onAnswer = onAnswer
        self.onDismiss = onDismiss
        self.onOpenWorkItem = onOpenWorkItem
        self.onClose = onClose
        _showingTechnicalDetails = State(initialValue: detailsExpanded)
        _showingOriginalQuestion = State(initialValue: originalExpanded)
    }

    static let size = CGSize(width: 560, height: 640)

    var body: some View {
        VStack(spacing: 0) {
            if let onClose {
                HStack {
                    Text("Question")
                        .font(.headline)
                    Spacer(minLength: 0)
                    Button("Done", action: onClose)
                        .keyboardShortcut(.cancelAction)
                        .accessibilityIdentifier("operator-question-close")
                }
                .padding(.horizontal, 16)
                .padding(.vertical, 10)
                Divider()
            }
            ScrollView {
                VStack(alignment: .leading, spacing: 10) {
                    OperatorQuestionContent(
                        question: question,
                        style: .full,
                        itemAnswers: $itemAnswers,
                        onAnswer: onAnswer,
                        onDismiss: onDismiss,
                        onOpenWorkItem: onOpenWorkItem,
                        stoppedReasonExpanded: stoppedReasonExpanded,
                        passagesExpanded: passagesExpanded
                    )
                    if let provenance = question.provenance {
                        if let original = provenance.originalQuestion {
                            DisclosureGroup(provenance.forwardedRewrite ? "Worker’s raw report" : "Worker's original question", isExpanded: $showingOriginalQuestion) {
                                VStack(alignment: .leading, spacing: 10) {
                                    section("Question", original.text, markdown: true)
                                    section("Explanation", original.explanation, markdown: true)
                                    if let summary = original.runSummary {
                                        section("Run summary", summary, markdown: true)
                                    }
                                }
                            }
                            .disclosureGroupStyle(.fullRow)
                            .accessibilityIdentifier("operator-question-original")
                        }
                    }
                    if hasDetails {
                        detailsDisclosure
                    }
                    if let asked = Self.askedLabel(question.askedAt) {
                        section("Asked", asked)
                            .help(FriendlyDate.absolute(question.askedAt) ?? "Time unavailable")
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(16)
            }
        }
        .frame(width: Self.size.width)
        .frame(minHeight: 320, maxHeight: maxHeight)
    }

    /// The Details text not already shown above. A stuck plan's open findings
    /// have their own section.
    private var technicalDetails: String? {
        if let stuckPlan = question.stuckPlan { return stuckPlan.otherDetails }
        return OperatorQuestionExplanation(question.explanation, optionLabels: question.optionLabels, choices: question.choices)?.details
    }

    /// A stuck plan hides the disclosure when there is nothing left to put in it.
    private var hasDetails: Bool {
        question.stuckPlan == nil || technicalDetails != nil || question.prerequisiteTask != nil
            || question.runSummary != nil
            || (question.provenance?.forwardedRewrite == true && question.provenance?.decisionSummary != nil)
    }

    private var detailsDisclosure: some View {
        DisclosureGroup("Details", isExpanded: $showingTechnicalDetails) {
            VStack(alignment: .leading, spacing: 10) {
                if let details = technicalDetails {
                    section("Technical details", details, markdown: true)
                }
                if let proposed = question.prerequisiteTask {
                    if proposed.existing {
                        section("Existing task", proposed.name)
                        if let pullRequest = proposed.pullRequest, !pullRequest.isEmpty {
                            section("Pull request", pullRequest)
                        }
                    } else if !proposed.confirmedByPerson {
                        section("Proposed task", proposed.name)
                        section("Proposed brief", proposed.brief, markdown: true)
                    }
                }
                if question.provenance?.forwardedRewrite == true,
                   let notes = question.provenance?.decisionSummary {
                    section("Internal notes", notes, markdown: true)
                }
                if let summary = question.runSummary {
                    section("Run summary", summary, markdown: true)
                }
            }
        }
        .disclosureGroupStyle(.fullRow)
    }

    static func askedLabel(_ raw: String) -> String? {
        guard let absolute = FriendlyDate.format(raw) else { return nil }
        return "\(absolute) (\(AutomationTime.relative(raw, now: Date())))"
    }

    /// Narrative sections (`markdown: true`) go through `OperatorQuestionMarkdown`
    /// so details, explanations, run summaries and proposed briefs show bold,
    /// lists and code spans. Leave `markdown` off for verbatim values: timestamps,
    /// task names, pull-request URLs, and logs.
    @ViewBuilder
    private func section(_ title: String, _ body: String, markdown: Bool = false) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(title)
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)
                .textCase(.uppercase)
            if markdown {
                OperatorQuestionMarkdown(markdown: body)
            } else {
                Text(body)
                    .font(.callout)
                    .textSelection(.enabled)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
    }
}

/// What No does on a yes/no/wait question: the work waits for a person to
/// confirm a named condition. The card shows the name; the full question also
/// shows how to confirm it.
struct OperatorQuestionPersonConfirmationView: View {
    let condition: PrerequisiteTaskProposal
    var compact: Bool

    private var sentence: String {
        "No creates a task for a person: \(condition.name). This work waits until it is done."
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            Label {
                Text(sentence)
            } icon: {
                Image(systemName: "person.badge.clock")
                    .foregroundStyle(.secondary)
            }
            .font(compact ? .caption : .callout)
            .lineLimit(nil)
            .fixedSize(horizontal: false, vertical: true)
            .accessibilityElement(children: .ignore)
            .accessibilityLabel(Text(sentence))
            .accessibilityIdentifier("operator-question-person-confirmation")
            if !compact {
                Text("Yes continues now.")
                    .font(.callout)
                    .foregroundStyle(.secondary)
                if !condition.brief.isEmpty {
                    OperatorQuestionMarkdown(markdown: condition.brief)
                        .accessibilityIdentifier("operator-question-person-confirmation-brief")
                }
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

/// Engine-verified deferral tracking block on a scope-disposition card.
struct OperatorQuestionScopeDeferralView: View {
    let status: ScopeDeferralStatus
    var showsEffects = true
    var onOpenWorkItem: ((String) -> Void)? = nil

    var body: some View {
        VStack(alignment: .leading, spacing: 5) {
            if status.requiredByOriginalBrief {
                Label("The original brief required this.", systemImage: "exclamationmark.octagon.fill")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(Color.red)
                    .fixedSize(horizontal: false, vertical: true)
                    .accessibilityIdentifier("operator-question-brief-required")
            }

            if !status.givesUp.isEmpty {
                Text(status.givesUp)
                    .font(.caption.weight(.medium))
                    .foregroundStyle(.primary)
                    .multilineTextAlignment(.leading)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .fixedSize(horizontal: false, vertical: true)
                    .textSelection(.enabled)
                    .accessibilityIdentifier("operator-question-gives-up")
            }

            if status.records.isEmpty {
                Label(
                    "No follow-up filed",
                    systemImage: status.claimedTracking ? "exclamationmark.triangle.fill" : "info.circle"
                )
                .font(.caption.weight(.semibold))
                .foregroundStyle(status.claimedTracking ? Color.orange : Color.secondary)
                .accessibilityIdentifier("operator-question-no-followup-filed")
            } else {
                Label(
                    status.records.count == 1 ? "Tracked deferral" : "Tracked deferrals",
                    systemImage: "scissors"
                )
                .font(.caption.weight(.semibold))
                .foregroundStyle(Color.blue)
                .accessibilityIdentifier("operator-question-tracked-deferral-header")

                ForEach(status.records, id: \.id) { record in
                    VStack(alignment: .leading, spacing: 2) {
                        let labelText = record.summary
                        if let onOpenWorkItem {
                            Button {
                                onOpenWorkItem(record.workItemID)
                            } label: {
                                Text(labelText)
                                    .font(.caption.weight(.medium))
                                    .multilineTextAlignment(.leading)
                                    .frame(maxWidth: .infinity, alignment: .leading)
                                    .fixedSize(horizontal: false, vertical: true)
                            }
                            .buttonStyle(.link)
                            .accessibilityIdentifier("operator-question-deferral-link-\(record.id)")
                        } else {
                            Text(labelText)
                                .font(.caption.weight(.medium))
                                .multilineTextAlignment(.leading)
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .fixedSize(horizontal: false, vertical: true)
                                .textSelection(.enabled)
                                .accessibilityIdentifier("operator-question-deferral-link-\(record.id)")
                        }
                        if let rawPR = record.prURL, let url = URL(string: rawPR) {
                            Link("Open PR", destination: url)
                                .font(.caption)
                        }
                        if let reason = record.reason, !reason.isEmpty {
                            Text(reason)
                                .font(.caption2)
                                .foregroundStyle(.secondary)
                                .multilineTextAlignment(.leading)
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .fixedSize(horizontal: false, vertical: true)
                        }
                    }
                }
            }

            if showsEffects {
                Text(status.confirmEffect)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .multilineTextAlignment(.leading)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .fixedSize(horizontal: false, vertical: true)
                    .textSelection(.enabled)
                    .accessibilityIdentifier("operator-question-confirm-effect")

                if let rejectEffect = status.rejectEffect, !rejectEffect.isEmpty {
                    Text(rejectEffect)
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .multilineTextAlignment(.leading)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .fixedSize(horizontal: false, vertical: true)
                        .textSelection(.enabled)
                        .accessibilityIdentifier("operator-question-reject-effect")
                }
            }
        }
        .padding(8)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            RoundedRectangle(cornerRadius: 6)
                .fill(Color.secondary.opacity(0.08))
        )
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("operator-question-scope-deferral")
    }
}

