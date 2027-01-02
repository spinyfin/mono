import BossClientProtocol
import BossFriendlyDate
import BossQuestionExplanation
import Foundation
import SwiftUI

/// Adapts phone protocol values to the shared question presentation rules.
enum OwnerQuestionFormatting {
    /// Mirrors `OperatorQuestionFullView.askedLabel` (`WorkBoardCardOperatorQuestion.swift:508`).
    static func askedLabel(_ raw: String, now: Date = Date()) -> String? {
        guard let date = FriendlyDate.parse(raw), let absolute = FriendlyDate.format(raw) else {
            return nil
        }
        let formatter = RelativeDateTimeFormatter()
        formatter.unitsStyle = .full
        return "\(absolute) (\(formatter.localizedString(for: date, relativeTo: now)))"
    }

    static func stoppedReason(for question: Boss_Client_V1_OwnerQuestion) -> String? {
        OwnerQuestionPresentation.stoppedReason(
            questionID: question.questionID,
            forwardedRewrite: question.hasProvenance && question.provenance.forwardedRewrite,
            runSummary: question.hasRunSummary ? question.runSummary : nil
        )
    }

    static func prLabel(for subject: Boss_Client_V1_OwnerQuestionSubject) -> String {
        OwnerQuestionPresentation.prLabel(number: subject.hasPrNumber ? Int(subject.prNumber) : nil)
    }

    static func fileURL(path: String, subject: Boss_Client_V1_OwnerQuestionSubject?) -> URL? {
        OwnerQuestionPresentation.fileURL(path: path, prURL: subject?.hasPrURL == true ? subject?.prURL : nil)
    }

    static func yesNoLabels(for question: Boss_Client_V1_OwnerQuestion) -> (yes: String, no: String) {
        OwnerQuestionPresentation.yesNoLabels(
            yes: question.optionLabels.yes, no: question.optionLabels.no,
            waitsForPerson: question.kind == .yesNoWait
        )
    }

    static func parsedExplanation(for question: Boss_Client_V1_OwnerQuestion) -> OperatorQuestionExplanation? {
        let labels = question.hasOptionLabels ? question.optionLabels : nil
        return OperatorQuestionExplanation(
            question.explanation,
            yesLabel: labels?.yes,
            noLabel: labels?.no,
            choices: question.choices
        )
    }

    static func parsedFindingExplanation(for question: Boss_Client_V1_OwnerQuestion) -> FindingDecisionExplanation? {
        FindingDecisionExplanation(question.explanation, choices: question.choices)
    }

    static func recommendedChoice(for question: Boss_Client_V1_OwnerQuestion) -> String? {
        OwnerQuestionPresentation.recommendedChoice(
            explanation: question.explanation, choices: question.choices,
            yes: question.optionLabels.yes, no: question.optionLabels.no
        )
    }

    static func recommendedYesNo(for question: Boss_Client_V1_OwnerQuestion) -> String? {
        OwnerQuestionPresentation.recommendedYesNo(
            explanation: question.explanation,
            yes: question.optionLabels.yes, no: question.optionLabels.no,
            waitsForPerson: question.kind == .yesNoWait
        )
    }

    static func stuckPlan(for question: Boss_Client_V1_OwnerQuestion) -> StuckPlanQuestion? {
        StuckPlanQuestion(
            questionText: question.text, explanation: question.explanation, choices: question.choices)
    }

    /// The explanation's "Details:" text, minus anything a stuck plan already
    /// shows under its own heading.
    static func technicalDetails(for question: Boss_Client_V1_OwnerQuestion) -> String? {
        let details =
            if let plan = stuckPlan(for: question) {
                plan.otherDetails
            } else {
                parsedExplanation(for: question)?.details
            }
        return details?.isEmpty == false ? details : nil
    }

    static func hasTechnicalDetails(for question: Boss_Client_V1_OwnerQuestion) -> Bool {
        if technicalDetails(for: question) != nil {
            return true
        }
        if question.hasPrerequisiteTask, !question.prerequisiteTask.confirmedByPerson {
            return true
        }
        if question.hasProvenance, question.provenance.forwardedRewrite,
            question.provenance.hasDecisionSummary,
            !question.provenance.decisionSummary.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        {
            return true
        }
        if question.hasRunSummary,
            !question.runSummary.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        {
            return true
        }
        return false
    }

    /// Short plain-text preview for list rows in Needs Attention.
    static func rowPreview(_ summary: Boss_Client_V1_OwnerQuestionSummary) -> String {
        let plain = OperatorQuestionSummaryText.plain(summary.text).trimmingCharacters(in: .whitespacesAndNewlines)
        return plain.isEmpty ? "Open question" : plain
    }

    static func severityColor(_ severity: String) -> Color {
        switch severity.lowercased() {
        case "critical": .red
        case "high": .orange
        case "medium": .yellow
        default: .secondary
        }
    }
}

/// Top section(s) of `WorkItemDetailSheet` showing resolved-while-open notices
/// and one full block per open question.
struct OwnerQuestionsSectionsView: View {
    let questions: [Boss_Client_V1_OwnerQuestion]
    let resolvedTitles: [String]
    var controller: AnswerOwnerQuestionController?

    var body: some View {
        if !resolvedTitles.isEmpty {
            Section {
                OwnerQuestionResolvedBannerView(titles: resolvedTitles)
            }
        }
        ForEach(Array(questions.enumerated()), id: \.element.questionID) { index, question in
            Section(sectionTitle(index: index, total: questions.count)) {
                OwnerQuestionBlockView(question: question, controller: controller)
            }
        }
    }

    private func sectionTitle(index: Int, total: Int) -> String {
        total == 1 ? "Question" : "Question \(index + 1) of \(total)"
    }
}

private struct OwnerQuestionResolvedBannerView: View {
    let titles: [String]

    private var message: String {
        if titles.count == 1 {
            return "This question was answered or resolved."
        }
        return "\(titles.count) questions were answered or resolved."
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Label(message, systemImage: "checkmark.circle.fill")
                .font(.subheadline.weight(.medium))
                .foregroundStyle(.green)
            ForEach(Array(titles.enumerated()), id: \.offset) { _, title in
                let clean = OperatorQuestionSummaryText.plain(title)
                if !clean.isEmpty {
                    Text(clean)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .strikethrough()
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
        }
        .padding(.vertical, 2)
        .accessibilityElement(children: .combine)
    }
}

/// Full question block mirroring `OperatorQuestionFullView` and
/// `OperatorQuestionContent` (`tools/boss/app-macos/Sources/WorkBoardCardOperatorQuestion.swift`).
struct OwnerQuestionBlockView: View {
    let question: Boss_Client_V1_OwnerQuestion
    var controller: AnswerOwnerQuestionController?

    @State private var showingTechnicalDetails = false
    @State private var showingOriginalQuestion = false
    @State private var stoppedReasonExpanded = false
    @State private var promptDraft = ""
    @Environment(\.simulatorCaptureFlags) private var captureFlags

    /// One list row, except for a stuck plan: its reasoning gets a row per
    /// passage below the answer choices.
    var body: some View {
        if let plan = OwnerQuestionFormatting.stuckPlan(for: question) {
            row { decision(plan) }
            ForEach(plan.passages) { passage in
                OwnerQuestionStuckPlanPassageRow(
                    passage: passage, expanded: captureFlags.expandPlanPassages)
            }
            row { reference }
        } else {
            row {
                decision(nil)
                reference
            }
        }
    }

    private func row(@ViewBuilder content: () -> some View) -> some View {
        VStack(alignment: .leading, spacing: 10) {
            content()
        }
        .padding(.vertical, 4)
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    /// The question and its answer choices.
    @ViewBuilder
    private func decision(_ plan: StuckPlanQuestion?) -> some View {
        if question.hasSubject {
            OwnerQuestionSubjectView(subject: question.subject)
        }

        if let plan {
            OwnerQuestionStuckPlanDecisionView(plan: plan)
        } else {
            questionBody
        }

        if question.kind == .yesNoWait, question.hasPrerequisiteTask, question.prerequisiteTask.confirmedByPerson {
            OwnerQuestionPersonConfirmationView(condition: question.prerequisiteTask)
        }

        if question.hasScopeDeferral {
            OwnerQuestionScopeDeferralView(status: question.scopeDeferral)
        }

        if question.preparing {
            Text("Preparing a plain-language explanation and recommendation…")
                .font(.callout)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
        }

        optionsView

        answerStatusView
    }

    /// Where the question came from, its technical details, and when it was asked.
    @ViewBuilder
    private var reference: some View {
        if question.hasProvenance, question.provenance.hasOriginalQuestion {
            let original = question.provenance.originalQuestion
            DisclosureGroup(
                question.provenance.forwardedRewrite ? "Worker’s raw report" : "Worker’s original question",
                isExpanded: $showingOriginalQuestion
            ) {
                VStack(alignment: .leading, spacing: 10) {
                    labeledSection("Question", original.text, markdown: true)
                    labeledSection("Explanation", original.explanation, markdown: true)
                    if original.hasRunSummary, !original.runSummary.isEmpty {
                        labeledSection("Run summary", original.runSummary, markdown: true)
                    }
                }
                .padding(.top, 4)
            }
        }

        if OwnerQuestionFormatting.hasTechnicalDetails(for: question) {
            DisclosureGroup("Details", isExpanded: $showingTechnicalDetails) {
                VStack(alignment: .leading, spacing: 10) {
                    if let details = OwnerQuestionFormatting.technicalDetails(for: question) {
                        labeledSection("Technical details", details, markdown: true)
                    }
                    if question.hasPrerequisiteTask {
                        let proposed = question.prerequisiteTask
                        if proposed.existing {
                            labeledSection("Existing task", proposed.name)
                            if proposed.hasPrURL, !proposed.prURL.isEmpty {
                                if let url = WorkPresentation.safeWebURL(proposed.prURL) {
                                    VStack(alignment: .leading, spacing: 2) {
                                        sectionHeading("Pull request")
                                        Link(proposed.prURL, destination: url)
                                            .font(.callout)
                                    }
                                } else {
                                    labeledSection("Pull request", proposed.prURL)
                                }
                            }
                        } else if !proposed.confirmedByPerson {
                            labeledSection("Proposed task", proposed.name)
                            if !proposed.brief.isEmpty {
                                labeledSection("Proposed brief", proposed.brief, markdown: true)
                            }
                        }
                    }
                    if question.hasProvenance, question.provenance.forwardedRewrite,
                        question.provenance.hasDecisionSummary,
                        !question.provenance.decisionSummary.isEmpty
                    {
                        labeledSection("Internal notes", question.provenance.decisionSummary, markdown: true)
                    }
                    if question.hasRunSummary, !question.runSummary.isEmpty {
                        labeledSection("Run summary", question.runSummary, markdown: true)
                    }
                }
                .padding(.top, 4)
            }
        }

        if let asked = OwnerQuestionFormatting.askedLabel(question.askedAt) {
            labeledSection("Asked", asked)
        }
    }

    @ViewBuilder
    private var questionBody: some View {
        if let finding = OwnerQuestionFormatting.parsedFindingExplanation(for: question) {
            ChatMarkdownText(text: question.text, replaceUnservedImages: true, preservesLineBreaks: true)
                .fontWeight(.medium)
            OwnerQuestionFindingExplanationView(explanation: finding)
        } else if let explanation = OwnerQuestionFormatting.parsedExplanation(for: question) {
            VStack(alignment: .leading, spacing: 8) {
                if let reason = OwnerQuestionFormatting.stoppedReason(for: question) {
                    OwnerQuestionStoppedReasonView(reason: reason, expanded: $stoppedReasonExpanded)
                }
                ChatMarkdownText(text: explanation.context, replaceUnservedImages: true, preservesLineBreaks: true)
                ChatMarkdownText(text: question.text, replaceUnservedImages: true, preservesLineBreaks: true)
                    .fontWeight(.medium)
                if let yes = explanation.yes {
                    effectRow(explanation.yesLabel, yes)
                }
                if let no = explanation.no {
                    effectRow(explanation.noLabel, no)
                }
                ForEach(Array(explanation.consequences.enumerated()), id: \.offset) { _, consequence in
                    effectRow(consequence.label, consequence.text)
                }
                effectRow("Recommendation", explanation.recommendation)
            }
        } else {
            ChatMarkdownText(text: question.text, replaceUnservedImages: true, preservesLineBreaks: true)
                .fontWeight(.medium)
            if !question.explanation.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                labeledSection("Why the worker is asking", question.explanation, markdown: true)
            }
        }
    }

    private var canAnswer: Bool {
        controller?.hasCapability == true
    }

    private var displayedAnswerLabels: [String] {
        if !question.answerChoices.isEmpty {
            return question.answerChoices.map(\.label)
        }
        if !question.choices.isEmpty {
            return question.choices
        }
        let labels = OwnerQuestionFormatting.yesNoLabels(for: question)
        return [labels.yes, labels.no]
    }

    @ViewBuilder
    private var optionsView: some View {
        if !question.choiceItems.isEmpty {
            VStack(alignment: .leading, spacing: 8) {
                ForEach(question.choiceItems, id: \.id) { item in
                    OwnerQuestionItemRowView(
                        item: item,
                        subject: question.hasSubject ? question.subject : nil,
                        choices: question.choices,
                        selectedChoice: controller?.selection(questionID: question.questionID, itemID: item.id),
                        buttonsEnabled: controller?.buttonsEnabled(for: question.questionID) == true,
                        onChoose: canAnswer
                            ? { choice in controller?.setFindingChoice(questionID: question.questionID, itemID: item.id, choice: choice) }
                            : nil
                    )
                }
                if canAnswer, let controller {
                    if question.bulkLabels.count == question.choices.count, !question.bulkLabels.isEmpty {
                        VStack(alignment: .leading, spacing: 6) {
                            ForEach(question.bulkLabels, id: \.self) { label in
                                Button {
                                    controller.chooseBulk(question, bulkLabel: label)
                                } label: {
                                    Text(label)
                                        .font(.subheadline.weight(.semibold))
                                        .frame(maxWidth: .infinity)
                                }
                                .buttonStyle(.bordered)
                                .disabled(!controller.buttonsEnabled(for: question.questionID))
                            }
                        }
                    }
                    Button {
                        controller.submitFindings(question)
                    } label: {
                        Text("Submit")
                            .font(.subheadline.weight(.semibold))
                            .frame(maxWidth: .infinity)
                    }
                    .buttonStyle(.borderedProminent)
                    .disabled(!controller.canSubmitFindings(question))
                } else if question.bulkLabels.count == question.choices.count, !question.bulkLabels.isEmpty {
                    Text("Bulk choices on Mac: \(question.bulkLabels.joined(separator: " · "))")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
        } else if question.kind == .prompt {
            VStack(alignment: .leading, spacing: 6) {
                sectionHeading("Answer")
                TextField("Answer", text: $promptDraft, axis: .vertical)
                    .lineLimit(3...8)
                    .textFieldStyle(.roundedBorder)
                    .accessibilityIdentifier("operator-question-prompt")
                if canAnswer, let controller {
                    Button {
                        controller.submitPrompt(question, text: promptDraft)
                    } label: {
                        Text("Submit")
                            .font(.subheadline.weight(.semibold))
                            .frame(maxWidth: .infinity)
                    }
                    .buttonStyle(.borderedProminent)
                    .disabled(
                        !controller.buttonsEnabled(for: question.questionID)
                            || promptDraft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                    )
                    .accessibilityIdentifier("operator-question-submit")
                }
            }
        } else {
            let recommended = question.kind == .yesNo || question.kind == .yesNoWait
                || question.kind == .createPrerequisiteTask || question.kind == .linkPrerequisiteTask
                ? OwnerQuestionFormatting.recommendedYesNo(for: question)
                : OwnerQuestionFormatting.recommendedChoice(for: question)
            VStack(alignment: .leading, spacing: 6) {
                sectionHeading("Options")
                ForEach(displayedAnswerLabels, id: \.self) { label in
                    if canAnswer, let controller {
                        Button {
                            controller.choose(question, label: label)
                        } label: {
                            OwnerQuestionOptionRowView(
                                label: label,
                                isRecommended: recommended == label,
                                isSelected: false
                            )
                        }
                        .buttonStyle(.plain)
                        .disabled(!controller.buttonsEnabled(for: question.questionID))
                    } else {
                        OwnerQuestionOptionRowView(label: label, isRecommended: recommended == label)
                    }
                }
            }
        }
    }

    @ViewBuilder
    private var answerStatusView: some View {
        if let controller {
            switch controller.phase(for: question.questionID) {
            case .idle:
                if !controller.hasCapability {
                    macHint
                }
            case .sending:
                HStack(spacing: 8) {
                    ProgressView().controlSize(.small)
                    Text("Sending…")
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                }
            case .sent:
                Label("Answer sent", systemImage: "checkmark.circle.fill")
                    .font(.footnote.weight(.medium))
                    .foregroundStyle(.green)
            case .failed(let message):
                VStack(alignment: .leading, spacing: 6) {
                    Text(message)
                        .font(.footnote)
                        .foregroundStyle(.red)
                        .fixedSize(horizontal: false, vertical: true)
                    Button("Try again") { controller.retry(question) }
                        .font(.footnote.weight(.semibold))
                }
            case .connectionLost:
                VStack(alignment: .leading, spacing: 6) {
                    Label(
                        "Lost the connection before Boss confirmed the answer. Checking whether it went through.",
                        systemImage: "wifi.exclamationmark"
                    )
                    .font(.footnote)
                    .foregroundStyle(.orange)
                    .fixedSize(horizontal: false, vertical: true)
                    Button("Try again") { controller.retry(question) }
                        .font(.footnote.weight(.semibold))
                }
            case .alreadyAnswered(let recorded):
                Label(
                    recorded.map { "This question was already answered. Recorded answer: \($0)" }
                        ?? "This was already answered on another device.",
                    systemImage: "checkmark.circle"
                )
                    .font(.footnote)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            case .noLongerOpen:
                Label("This question is no longer open.", systemImage: "slash.circle")
                    .font(.footnote)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
        } else {
            macHint
        }
    }

    private var macHint: some View {
        Label("Answer this question on your Mac.", systemImage: "laptopcomputer")
            .font(.footnote)
            .foregroundStyle(.secondary)
            .fixedSize(horizontal: false, vertical: true)
    }

    private func effectRow(_ title: String, _ text: String) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(title)
                .font(.callout.weight(.semibold))
                .fixedSize(horizontal: false, vertical: true)
            ChatMarkdownText(text: text, replaceUnservedImages: true, preservesLineBreaks: true)
        }
    }

    private func sectionHeading(_ title: String) -> some View {
        Text(title)
            .font(.caption.weight(.semibold))
            .foregroundStyle(.secondary)
            .textCase(.uppercase)
    }

    @ViewBuilder
    private func labeledSection(_ title: String, _ body: String, markdown: Bool = false) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            sectionHeading(title)
            if markdown {
                ChatMarkdownText(text: body, replaceUnservedImages: true, preservesLineBreaks: true)
            } else {
                Text(body)
                    .font(.callout)
                    .textSelection(.enabled)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
    }
}

/// Mirrors `FindingDecisionContent` (`tools/boss/app-macos/Sources/FindingDecisionContent.swift`).
private struct OwnerQuestionFindingExplanationView: View {
    let explanation: FindingDecisionExplanation
    @State private var showingDetails = false

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            ForEach(Array(explanation.parts.enumerated()), id: \.offset) { index, text in
                VStack(alignment: .leading, spacing: 2) {
                    Text(FindingDecisionExplanation.headings[index])
                        .font(.callout.weight(.semibold))
                    ChatMarkdownText(text: text, replaceUnservedImages: true, preservesLineBreaks: true)
                }
            }
            Text("Recommendation: \(explanation.choice)")
                .font(.callout.weight(.semibold))
                .fixedSize(horizontal: false, vertical: true)
            ChatMarkdownText(text: explanation.reason, replaceUnservedImages: true, preservesLineBreaks: true)
            if let details = explanation.details, !details.isEmpty {
                DisclosureGroup("Technical details", isExpanded: $showingDetails) {
                    ChatMarkdownText(text: details, replaceUnservedImages: true, preservesLineBreaks: true)
                        .foregroundStyle(.secondary)
                        .padding(.top, 4)
                }
            }
        }
    }
}

/// Mirrors `OperatorQuestionStoppedReason` (`OperatorQuestionDecisionContent.swift`).
private struct OwnerQuestionStoppedReasonView: View {
    let reason: String
    @Binding var expanded: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text("Why it stopped")
                .font(.callout.weight(.semibold))
            Text(reason)
                .font(.callout)
                .lineLimit(expanded ? nil : 3)
                .fixedSize(horizontal: false, vertical: true)
                .textSelection(.enabled)
            if reason != "The worker gave no reason" {
                Button(expanded ? "Show less" : "Show full reason") {
                    expanded.toggle()
                }
                .font(.caption)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

private struct OwnerQuestionOptionRowView: View {
    let label: String
    let isRecommended: Bool
    var isSelected: Bool = false

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            Text(label)
                .font(.subheadline)
                .fixedSize(horizontal: false, vertical: true)
            if isRecommended {
                Label("Recommended", systemImage: "star.fill")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(Color.accentColor)
            }
            if isSelected {
                Label("Selected", systemImage: "checkmark.circle.fill")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(Color.accentColor)
            }
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 7)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            RoundedRectangle(cornerRadius: 8)
                .fill(
                    isSelected
                        ? Color.accentColor.opacity(0.16)
                        : (isRecommended ? Color.accentColor.opacity(0.08) : Color.secondary.opacity(0.08))
                )
        )
        .overlay(
            RoundedRectangle(cornerRadius: 8)
                .strokeBorder(
                    (isSelected || isRecommended) ? Color.accentColor.opacity(0.6) : Color.secondary.opacity(0.25),
                    lineWidth: (isSelected || isRecommended) ? 1.5 : 1
                )
        )
    }
}

/// Mirrors `OperatorQuestionSubjectHeader` (`OperatorQuestionItemViews.swift`).
private struct OwnerQuestionSubjectView: View {
    let subject: Boss_Client_V1_OwnerQuestionSubject

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            if subject.hasPrURL, let url = WorkPresentation.safeWebURL(subject.prURL) {
                Link(destination: url) {
                    Label(OwnerQuestionFormatting.prLabel(for: subject), systemImage: "arrow.triangle.pull")
                        .font(.caption)
                }
            } else if subject.hasPrNumber {
                Label(OwnerQuestionFormatting.prLabel(for: subject), systemImage: "arrow.triangle.pull")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            if subject.hasWorkItemName, !subject.workItemName.isEmpty {
                Label(subject.workItemName, systemImage: "checklist")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
    }
}

/// Mirrors `OperatorQuestionPersonConfirmationView` (`WorkBoardCardOperatorQuestion.swift`).
private struct OwnerQuestionPersonConfirmationView: View {
    let condition: Boss_Client_V1_OwnerQuestionPrerequisiteTask

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Label {
                Text("No creates a task for a person: \(condition.name). This work waits until it is done.")
            } icon: {
                Image(systemName: "person.badge.clock")
                    .foregroundStyle(.secondary)
            }
            .font(.callout)
            .fixedSize(horizontal: false, vertical: true)
            Text("Yes continues now.")
                .font(.callout)
                .foregroundStyle(.secondary)
            if !condition.brief.isEmpty {
                ChatMarkdownText(text: condition.brief, replaceUnservedImages: true, preservesLineBreaks: true)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

/// Mirrors `OperatorQuestionScopeDeferralView` (`WorkBoardCardOperatorQuestion.swift`).
private struct OwnerQuestionScopeDeferralView: View {
    let status: Boss_Client_V1_OwnerQuestionScopeDeferral
    var showsEffects = true

    var body: some View {
        VStack(alignment: .leading, spacing: 5) {
            if status.requiredByOriginalBrief {
                Label("The original brief required this.", systemImage: "exclamationmark.octagon.fill")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.red)
                    .fixedSize(horizontal: false, vertical: true)
            }
            if !status.givesUp.isEmpty {
                Text(status.givesUp)
                    .font(.caption.weight(.medium))
                    .fixedSize(horizontal: false, vertical: true)
                    .textSelection(.enabled)
            }
            if status.records.isEmpty {
                Label(
                    "No follow-up filed",
                    systemImage: status.claimedTracking ? "exclamationmark.triangle.fill" : "info.circle"
                )
                .font(.caption.weight(.semibold))
                .foregroundStyle(status.claimedTracking ? Color.orange : Color.secondary)
            } else {
                Label(
                    status.records.count == 1 ? "Tracked deferral" : "Tracked deferrals",
                    systemImage: "scissors"
                )
                .font(.caption.weight(.semibold))
                .foregroundStyle(.blue)
                ForEach(status.records, id: \.id) { record in
                    VStack(alignment: .leading, spacing: 2) {
                        Text(record.summary)
                            .font(.caption.weight(.medium))
                            .fixedSize(horizontal: false, vertical: true)
                            .textSelection(.enabled)
                        if record.hasPrURL, let url = WorkPresentation.safeWebURL(record.prURL) {
                            Link("Open PR", destination: url)
                                .font(.caption)
                        }
                        if record.hasReason, !record.reason.isEmpty {
                            Text(record.reason)
                                .font(.caption2)
                                .foregroundStyle(.secondary)
                                .fixedSize(horizontal: false, vertical: true)
                        }
                    }
                }
            }
            if showsEffects {
                if !status.confirmEffect.isEmpty {
                    Text(status.confirmEffect)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
                if status.hasRejectEffect, !status.rejectEffect.isEmpty {
                    Text(status.rejectEffect)
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
        }
        .padding(8)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            RoundedRectangle(cornerRadius: 8)
                .fill(Color.secondary.opacity(0.08))
        )
    }
}

/// Mirrors `OperatorQuestionItemRow` (`OperatorQuestionItemViews.swift`).
private struct OwnerQuestionItemRowView: View {
    let item: Boss_Client_V1_OwnerQuestionChoiceItem
    let subject: Boss_Client_V1_OwnerQuestionSubject?
    let choices: [String]
    var selectedChoice: String? = nil
    var buttonsEnabled: Bool = false
    var onChoose: ((String) -> Void)? = nil

    @State private var showingDetail = false
    @State private var showingEvidence = false

    var body: some View {
        let explanation = item.hasDetail ? FindingDecisionExplanation(item.detail, choices: choices) : nil
        let effectiveRecommended = (item.hasRecommendedChoice && choices.contains(item.recommendedChoice))
            ? item.recommendedChoice
            : explanation?.choice
        VStack(alignment: .leading, spacing: 6) {
            if item.hasSeverity, !item.severity.isEmpty {
                HStack(alignment: .firstTextBaseline, spacing: 5) {
                    Text(item.id)
                        .font(.caption2.monospaced().weight(.semibold))
                        .padding(.horizontal, 5)
                        .padding(.vertical, 2)
                        .background(RoundedRectangle(cornerRadius: 4).fill(Color.secondary.opacity(0.16)))
                    Text(item.severity.uppercased())
                        .font(.caption2.weight(.semibold))
                        .foregroundStyle(OwnerQuestionFormatting.severityColor(item.severity))
                        .padding(.horizontal, 5)
                        .padding(.vertical, 2)
                        .background(
                            RoundedRectangle(cornerRadius: 4)
                                .fill(OwnerQuestionFormatting.severityColor(item.severity).opacity(0.14))
                        )
                }
            }
            Text(OperatorQuestionSummaryText.attributed(item.label))
                .font(.subheadline.weight(.semibold))
                .fixedSize(horizontal: false, vertical: true)
            if item.hasSummary, !item.summary.isEmpty {
                Text(OperatorQuestionSummaryText.attributed(item.summary))
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            if item.hasFile || item.hasSourceURL {
                VStack(alignment: .leading, spacing: 4) {
                    if item.hasFile, !item.file.isEmpty {
                        if let url = OwnerQuestionFormatting.fileURL(path: item.file, subject: subject) {
                            Link(destination: url) {
                                Text(item.file)
                                    .font(.caption.monospaced())
                                    .fixedSize(horizontal: false, vertical: true)
                            }
                        } else {
                            Text(item.file)
                                .font(.caption.monospaced())
                                .foregroundStyle(.secondary)
                                .fixedSize(horizontal: false, vertical: true)
                        }
                    }
                    if item.hasSourceURL, let url = WorkPresentation.safeWebURL(item.sourceURL) {
                        Link(destination: url) {
                            Label(
                                item.hasSourceLabel && !item.sourceLabel.isEmpty ? item.sourceLabel : "Review report",
                                systemImage: "doc.text.magnifyingglass"
                            )
                            .font(.caption)
                        }
                    }
                }
            }
            if item.hasRecommendation, !item.recommendation.isEmpty {
                HStack(alignment: .firstTextBaseline, spacing: 4) {
                    if item.hasRecommendedChoice, !item.recommendedChoice.isEmpty {
                        Image(systemName: "star.fill")
                            .font(.caption2)
                            .foregroundStyle(Color.accentColor)
                            .accessibilityHidden(true)
                        ChatMarkdownText(text: "**Recommendation:** \(item.recommendation)", replaceUnservedImages: true, preservesLineBreaks: true)
                    } else {
                        ChatMarkdownText(text: item.recommendation, replaceUnservedImages: true, preservesLineBreaks: true)
                            .foregroundStyle(.secondary)
                    }
                }
            }
            if item.hasScopeDeferral {
                OwnerQuestionScopeDeferralView(status: item.scopeDeferral, showsEffects: false)
            }
            if item.hasEvidence, !item.evidence.isEmpty {
                DisclosureGroup("Worker evidence", isExpanded: $showingEvidence) {
                    Text(item.evidence)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .textSelection(.enabled)
                        .fixedSize(horizontal: false, vertical: true)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(.top, 4)
                }
                .font(.caption)
            }
            if let explanation {
                OwnerQuestionFindingExplanationView(explanation: explanation)
            } else if item.hasDetail, !item.detail.isEmpty {
                DisclosureGroup("Details", isExpanded: $showingDetail) {
                    ChatMarkdownText(text: item.detail, replaceUnservedImages: true, preservesLineBreaks: true)
                        .foregroundStyle(.secondary)
                        .padding(.top, 4)
                }
                .font(.caption)
            }
            VStack(alignment: .leading, spacing: 4) {
                ForEach(Array(choices.enumerated()), id: \.offset) { index, choice in
                    if let onChoose {
                        Button {
                            onChoose(choice)
                        } label: {
                            OwnerQuestionOptionRowView(
                                label: choice,
                                isRecommended: effectiveRecommended == choice,
                                isSelected: selectedChoice == choice
                            )
                        }
                        .buttonStyle(.plain)
                        .disabled(!buttonsEnabled)
                    } else {
                        OwnerQuestionOptionRowView(
                            label: choice,
                            isRecommended: effectiveRecommended == choice,
                            isSelected: selectedChoice == choice
                        )
                    }
                    if item.hasScopeDeferral {
                        let perChoice = item.scopeDeferral.choiceEffects
                        let effect =
                            perChoice.count == choices.count
                            ? perChoice[index]
                            : index == 0 ? item.scopeDeferral.confirmEffect : item.scopeDeferral.rejectEffect
                        if !effect.isEmpty {
                            Text(effect)
                                .font(.caption)
                                .foregroundStyle(.secondary)
                                .fixedSize(horizontal: false, vertical: true)
                        }
                    }
                }
            }
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            RoundedRectangle(cornerRadius: 8)
                .fill(Color.secondary.opacity(0.06))
        )
        .overlay(
            RoundedRectangle(cornerRadius: 8)
                .strokeBorder(Color.secondary.opacity(0.18), lineWidth: 1)
        )
    }
}
