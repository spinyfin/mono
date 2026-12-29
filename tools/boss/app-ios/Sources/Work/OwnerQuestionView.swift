import BossClientProtocol
import BossFriendlyDate
import BossQuestionExplanation
import Foundation
import SwiftUI

/// Inline markdown stripper for compact question headlines and row previews.
/// Mirrors `tools/boss/app-macos/Sources/OperatorQuestionMarkdown.swift`
/// (`OperatorQuestionSummaryText`).
enum OwnerQuestionSummaryText {
    static func inlineSource(_ markdown: String) -> String {
        markdown
            .components(separatedBy: .newlines)
            .map { stripBlockMarker($0.trimmingCharacters(in: .whitespaces)) }
            .filter { !$0.isEmpty }
            .joined(separator: " ")
    }

    static func attributed(_ markdown: String) -> AttributedString {
        let source = inlineSource(markdown)
        let options = AttributedString.MarkdownParsingOptions(
            interpretedSyntax: .inlineOnly,
            failurePolicy: .returnPartiallyParsedIfPossible
        )
        return (try? AttributedString(markdown: source, options: options)) ?? AttributedString(source)
    }

    static func plain(_ markdown: String) -> String {
        String(attributed(markdown).characters)
    }

    private static func stripBlockMarker(_ line: String) -> String {
        var rest = Substring(line)
        while rest.hasPrefix(">") {
            rest = rest.dropFirst().drop(while: { $0 == " " })
        }
        if rest.hasPrefix("#") {
            let hashes = rest.prefix(while: { $0 == "#" })
            let after = rest.dropFirst(hashes.count)
            if hashes.count <= 6, after.first == " " {
                rest = after.drop(while: { $0 == " " })
            }
        }
        for bullet in ["- ", "* ", "+ "] where rest.hasPrefix(bullet) {
            return String(rest.dropFirst(bullet.count)).trimmingCharacters(in: .whitespaces)
        }
        let digits = rest.prefix(while: { $0.isASCII && $0.isNumber })
        if !digits.isEmpty, digits.count <= 9 {
            let after = rest.dropFirst(digits.count)
            if after.hasPrefix(". ") || after.hasPrefix(") ") {
                return String(after.dropFirst(2)).trimmingCharacters(in: .whitespaces)
            }
        }
        return String(rest)
    }
}

/// Pure formatting and option-label helpers mirroring the Mac question view
/// (`WorkBoardCardOperatorQuestion.swift` and `Models+OperatorQuestion.swift`).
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

    /// Mirrors `OperatorQuestionPresentation.stoppedReason` (`Models+OperatorQuestion.swift:464-469`).
    static func stoppedReason(for question: Boss_Client_V1_OwnerQuestion) -> String? {
        guard question.questionID.hasPrefix("oq_incomplete_"),
            !(question.hasProvenance && question.provenance.forwardedRewrite)
        else { return nil }
        let trimmed = question.runSummary.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? "The worker gave no reason" : trimmed
    }

    /// Mirrors `OperatorQuestionSubject.prLabel` (`Models+OperatorQuestion.swift:263`).
    static func prLabel(for subject: Boss_Client_V1_OwnerQuestionSubject) -> String {
        subject.hasPrNumber ? "PR #\(subject.prNumber)" : "Pull request"
    }

    /// Mirrors `OperatorQuestionSubject.fileURL` (`Models+OperatorQuestion.swift:269-280`).
    static func fileURL(path: String, subject: Boss_Client_V1_OwnerQuestionSubject?) -> URL? {
        let parts = path.split(separator: "/", omittingEmptySubsequences: false)
        guard !path.isEmpty,
            !path.contains(where: { $0.isWhitespace }),
            !parts.contains(where: { $0.isEmpty || $0 == "." || $0 == ".." }),
            path.contains("/") || path.contains("."),
            let subject, subject.hasPrURL,
            let rawURL = WorkPresentation.safeWebURL(subject.prURL),
            var components = URLComponents(url: rawURL, resolvingAgainstBaseURL: false),
            components.scheme?.lowercased() == "https",
            components.host != nil
        else { return nil }
        let prParts = components.path.split(separator: "/")
        guard prParts.count == 4, prParts[2] == "pull", Int(prParts[3]) != nil else { return nil }
        components.path = "/\(prParts[0])/\(prParts[1])/blob/refs/pull/\(prParts[3])/head/" + path
        components.query = nil
        components.fragment = nil
        return components.url
    }

    /// Mirrors `WorkBoardCardOperatorQuestion.swift:194-207`.
    static func yesNoHeadings(for question: Boss_Client_V1_OwnerQuestion) -> (yes: String, no: String) {
        if question.hasOptionLabels, !question.optionLabels.yes.isEmpty, !question.optionLabels.no.isEmpty {
            return (question.optionLabels.yes, question.optionLabels.no)
        }
        return ("Yes", "No")
    }

    /// Mirrors `WorkBoardCardOperatorQuestion.swift:202-207`.
    static func yesNoLabels(for question: Boss_Client_V1_OwnerQuestion) -> (yes: String, no: String) {
        let hasCustomLabels = question.hasOptionLabels
            && !question.optionLabels.yes.isEmpty
            && !question.optionLabels.no.isEmpty
        if !hasCustomLabels && question.kind == .yesNoWait {
            return ("Yes", "No, wait")
        }
        return yesNoHeadings(for: question)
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

    /// Mirrors `WorkBoardCardOperatorQuestion.swift:179-184`.
    static func recommendedChoice(for question: Boss_Client_V1_OwnerQuestion) -> String? {
        parsedFindingExplanation(for: question)?.choice
            ?? parsedExplanation(for: question)?.recommendedOption(among: question.choices)
    }

    /// Mirrors `WorkBoardCardOperatorQuestion.swift:210-218`.
    static func recommendedYesNo(for question: Boss_Client_V1_OwnerQuestion) -> String? {
        let headings = yesNoHeadings(for: question)
        let labels = yesNoLabels(for: question)
        let recommended = parsedExplanation(for: question)?.recommendedOption(among: [headings.yes, headings.no])
        switch recommended {
        case headings.yes?: return labels.yes
        case headings.no?: return labels.no
        default: return nil
        }
    }

    static func hasTechnicalDetails(for question: Boss_Client_V1_OwnerQuestion) -> Bool {
        if parsedExplanation(for: question)?.details?.isEmpty == false {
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
        let plain = OwnerQuestionSummaryText.plain(summary.text).trimmingCharacters(in: .whitespacesAndNewlines)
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
/// and one full read-only block per open question.
struct OwnerQuestionsSectionsView: View {
    let questions: [Boss_Client_V1_OwnerQuestion]
    let resolvedTitles: [String]

    var body: some View {
        if !resolvedTitles.isEmpty {
            Section {
                OwnerQuestionResolvedBannerView(titles: resolvedTitles)
            }
        }
        ForEach(Array(questions.enumerated()), id: \.element.questionID) { index, question in
            Section(sectionTitle(index: index, total: questions.count)) {
                OwnerQuestionBlockView(question: question)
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
                let clean = OwnerQuestionSummaryText.plain(title)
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

/// Full read-only question block mirroring `OperatorQuestionFullView` and
/// `OperatorQuestionContent` (`tools/boss/app-macos/Sources/WorkBoardCardOperatorQuestion.swift`).
struct OwnerQuestionBlockView: View {
    let question: Boss_Client_V1_OwnerQuestion

    @State private var showingTechnicalDetails = false
    @State private var showingOriginalQuestion = false
    @State private var stoppedReasonExpanded = false

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            if question.hasSubject {
                OwnerQuestionSubjectView(subject: question.subject)
            }

            questionBody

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

            Label("Answer this question on your Mac.", systemImage: "laptopcomputer")
                .font(.footnote)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)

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
                        if let details = OwnerQuestionFormatting.parsedExplanation(for: question)?.details,
                            !details.isEmpty
                        {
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
        .padding(.vertical, 4)
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    @ViewBuilder
    private var questionBody: some View {
        if let finding = OwnerQuestionFormatting.parsedFindingExplanation(for: question) {
            ChatMarkdownText(text: question.text, replaceUnservedImages: true)
                .fontWeight(.medium)
            OwnerQuestionFindingExplanationView(explanation: finding)
        } else if let explanation = OwnerQuestionFormatting.parsedExplanation(for: question) {
            VStack(alignment: .leading, spacing: 8) {
                if let reason = OwnerQuestionFormatting.stoppedReason(for: question) {
                    OwnerQuestionStoppedReasonView(reason: reason, expanded: $stoppedReasonExpanded)
                }
                ChatMarkdownText(text: explanation.context, replaceUnservedImages: true)
                ChatMarkdownText(text: question.text, replaceUnservedImages: true)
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
            ChatMarkdownText(text: question.text, replaceUnservedImages: true)
                .fontWeight(.medium)
            if !question.explanation.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                labeledSection("Why the worker is asking", question.explanation, markdown: true)
            }
        }
    }

    @ViewBuilder
    private var optionsView: some View {
        if !question.choiceItems.isEmpty {
            VStack(alignment: .leading, spacing: 8) {
                ForEach(question.choiceItems, id: \.id) { item in
                    OwnerQuestionItemRowView(
                        item: item,
                        subject: question.hasSubject ? question.subject : nil,
                        choices: question.choices
                    )
                }
                if question.bulkLabels.count == question.choices.count, !question.bulkLabels.isEmpty {
                    Text("Bulk choices on Mac: \(question.bulkLabels.joined(separator: " · "))")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
        } else if !question.choices.isEmpty {
            let recommended = OwnerQuestionFormatting.recommendedChoice(for: question)
            VStack(alignment: .leading, spacing: 6) {
                sectionHeading("Options")
                ForEach(Array(question.choices.enumerated()), id: \.offset) { _, choice in
                    OwnerQuestionOptionRowView(label: choice, isRecommended: recommended == choice)
                }
            }
        } else {
            let labels = OwnerQuestionFormatting.yesNoLabels(for: question)
            let recommended = OwnerQuestionFormatting.recommendedYesNo(for: question)
            VStack(alignment: .leading, spacing: 6) {
                sectionHeading("Options")
                OwnerQuestionOptionRowView(label: labels.yes, isRecommended: recommended == labels.yes)
                OwnerQuestionOptionRowView(label: labels.no, isRecommended: recommended == labels.no)
            }
        }
    }

    private func effectRow(_ title: String, _ text: String) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(title)
                .font(.callout.weight(.semibold))
                .fixedSize(horizontal: false, vertical: true)
            ChatMarkdownText(text: text, replaceUnservedImages: true)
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
                ChatMarkdownText(text: body, replaceUnservedImages: true)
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
                    ChatMarkdownText(text: text, replaceUnservedImages: true)
                }
            }
            Text("Recommendation: \(explanation.choice)")
                .font(.callout.weight(.semibold))
                .fixedSize(horizontal: false, vertical: true)
            ChatMarkdownText(text: explanation.reason, replaceUnservedImages: true)
            if let details = explanation.details, !details.isEmpty {
                DisclosureGroup("Technical details", isExpanded: $showingDetails) {
                    ChatMarkdownText(text: details, replaceUnservedImages: true)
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
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 7)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            RoundedRectangle(cornerRadius: 8)
                .fill(isRecommended ? Color.accentColor.opacity(0.08) : Color.secondary.opacity(0.08))
        )
        .overlay(
            RoundedRectangle(cornerRadius: 8)
                .strokeBorder(
                    isRecommended ? Color.accentColor.opacity(0.6) : Color.secondary.opacity(0.25),
                    lineWidth: isRecommended ? 1.5 : 1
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
                ChatMarkdownText(text: condition.brief, replaceUnservedImages: true)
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
            Text(OwnerQuestionSummaryText.attributed(item.label))
                .font(.subheadline.weight(.semibold))
                .fixedSize(horizontal: false, vertical: true)
            if item.hasSummary, !item.summary.isEmpty {
                Text(OwnerQuestionSummaryText.attributed(item.summary))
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
                        ChatMarkdownText(text: "**Recommendation:** \(item.recommendation)", replaceUnservedImages: true)
                    } else {
                        ChatMarkdownText(text: item.recommendation, replaceUnservedImages: true)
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
                    ChatMarkdownText(text: item.detail, replaceUnservedImages: true)
                        .foregroundStyle(.secondary)
                        .padding(.top, 4)
                }
                .font(.caption)
            }
            VStack(alignment: .leading, spacing: 4) {
                ForEach(Array(choices.enumerated()), id: \.offset) { index, choice in
                    OwnerQuestionOptionRowView(label: choice, isRecommended: effectiveRecommended == choice)
                    if item.hasScopeDeferral {
                        let effect = index == 0 ? item.scopeDeferral.confirmEffect : item.scopeDeferral.rejectEffect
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
