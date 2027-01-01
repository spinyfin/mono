import AppKit
import SwiftUI

struct StepStatusBadge: View {
    let category: EffectiveStepCategory
    let state: StepRunState

    var body: some View {
        let style = RunbookTheme.badgeStyle(for: category)
        let label = badgeText
        HStack(spacing: 5) {
            if case .checking = category {
                ProgressView()
                    .controlSize(.mini)
            } else if case .agentWorking = category {
                ProgressView()
                    .controlSize(.mini)
            } else {
                Image(systemName: style.icon)
                    .font(.caption.weight(.semibold))
            }
            Text(label)
                .font(RunbookTheme.badgeFont)
                .lineLimit(1)
        }
        .foregroundStyle(style.ink)
        .padding(.horizontal, 8)
        .padding(.vertical, 3)
        .background(
            Capsule()
                .fill(style.wash)
        )
        .overlay(
            Capsule()
                .strokeBorder(
                    style.border,
                    style: category == .markedDoneNotChecked
                        ? StrokeStyle(lineWidth: 1.2, dash: [4, 2])
                        : StrokeStyle(lineWidth: 1)
                )
        )
        .accessibilityLabel(label)
        .help(state.eventTime.map(RunbookTimeText.exact) ?? "")
    }

    var badgeText: String {
        switch state {
        case .checked(let at, let trigger, _, _):
            return RunbookTimeText.checked(at, trigger)
        case .markedDoneByOwner:
            return "Marked done by you · Not checked"
        case .needsApproval:
            return "Needs your approval"
        case .regressed:
            return "Was true · No longer passes"
        case .checkFailed:
            return "Check failed"
        case .agentStuck:
            return "Agent got stuck · Needs you"
        case .checking(let reason):
            return reason
        case .agentPreparing:
            return "Agent preparing…"
        case .agentWorking(_, _, let awaitingCheck):
            return awaitingCheck ? "Agent done · Checking…" : "Agent working…"
        case .pending:
            switch category {
            case .waitingForOwner:
                return "Your turn"
            case .readyForAgent:
                return "Ready for agent"
            case .cannotStartYet(let codes):
                return "Waiting for \(codes.joined(separator: ", "))"
            default:
                return category.shortPlainLabel
            }
        }
    }
}

struct UncheckableNoticePill: View {
    let reason: String

    var body: some View {
        HStack(alignment: .top, spacing: 7) {
            Image(systemName: "eye.slash")
                .font(.caption.weight(.semibold))
                .foregroundStyle(RunbookTheme.claimedInk)
                .padding(.top, 2)
            VStack(alignment: .leading, spacing: 2) {
                Text("Cannot be checked automatically")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(RunbookTheme.claimedInk)
                Text(reason)
                    .font(.caption)
                    .foregroundStyle(RunbookTheme.muted)
                    .fixedSize(horizontal: false, vertical: true)
            }
            Spacer(minLength: 0)
        }
        .padding(9)
        .background(
            RoundedRectangle(cornerRadius: 8)
                .fill(RunbookTheme.claimedWash)
        )
        .overlay(
            RoundedRectangle(cornerRadius: 8)
                .strokeBorder(RunbookTheme.claimedBorder, style: StrokeStyle(lineWidth: 1, dash: [4, 2]))
        )
    }
}

struct PlainApprovalCardView: View {
    let step: RunbookStepDefinition
    let proposal: ApprovalProposal
    let preparedAt: Date
    let onApprove: () -> Void
    let onNotNow: () -> Void

    @State private var showsExactRequests = false

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                Image(systemName: "hand.raised.fill")
                    .foregroundStyle(RunbookTheme.approvalInk)
                Text("Approve outside-service change")
                    .font(.body.weight(.semibold))
                    .foregroundStyle(RunbookTheme.approvalInk)
                Spacer()
                Text(RunbookTimeText.prepared(preparedAt))
                    .help(RunbookTimeText.exact(preparedAt))
                    .font(.caption)
                    .foregroundStyle(RunbookTheme.muted)
            }

            VStack(alignment: .leading, spacing: 4) {
                Text("Where")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(RunbookTheme.muted)
                Text(proposal.serviceWhere)
                    .font(.body.weight(.medium))
                    .foregroundStyle(RunbookTheme.ink)
            }

            VStack(alignment: .leading, spacing: 5) {
                Text("What will change")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(RunbookTheme.muted)
                ForEach(proposal.changesInPlainWords, id: \.self) { item in
                    HStack(alignment: .top, spacing: 7) {
                        Text("•")
                            .font(.body.weight(.bold))
                            .foregroundStyle(RunbookTheme.approvalInk)
                        Text(item)
                            .font(.body)
                            .foregroundStyle(RunbookTheme.ink)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                }
            }

            HStack(alignment: .top, spacing: 6) {
                Image(systemName: "arrow.uturn.backward.circle")
                    .font(.caption)
                    .foregroundStyle(RunbookTheme.muted)
                    .padding(.top, 2)
                Text(proposal.safetyAndUndo)
                    .font(.caption)
                    .foregroundStyle(RunbookTheme.muted)
                    .fixedSize(horizontal: false, vertical: true)
            }

            if !proposal.exactRequests.isEmpty {
                DisclosureGroup(isExpanded: $showsExactRequests) {
                    VStack(alignment: .leading, spacing: 4) {
                        ForEach(proposal.exactRequests, id: \.self) { req in
                            Text(req)
                                .font(RunbookTheme.monoFont)
                                .foregroundStyle(RunbookTheme.ink)
                                .textSelection(.enabled)
                                .padding(6)
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .background(RoundedRectangle(cornerRadius: 6).fill(RunbookTheme.codeFill))
                        }
                    }
                    .padding(.top, 4)
                } label: {
                    Text("Exact requests (\(proposal.exactRequests.count))")
                        .font(.caption.weight(.medium))
                        .foregroundStyle(RunbookTheme.muted)
                }
            }

            HStack(spacing: 10) {
                Button(action: onApprove) {
                    Label("Approve", systemImage: "checkmark.circle.fill")
                        .font(.body.weight(.semibold))
                        .padding(.horizontal, 6)
                }
                .buttonStyle(.borderedProminent)
                .tint(RunbookTheme.approvalInk)
                .keyboardShortcut(.return, modifiers: [.command])
                .accessibilityLabel("Approve change for \(step.code)")

                Button("Not now", action: onNotNow)
                    .buttonStyle(.bordered)
                    .accessibilityLabel("Not now for \(step.code)")

                Spacer()
                Text("Step checks itself after the change runs")
                    .font(.caption)
                    .foregroundStyle(RunbookTheme.muted)
            }
        }
        .padding(12)
        .background(
            RoundedRectangle(cornerRadius: 10)
                .fill(RunbookTheme.approvalWash)
        )
        .overlay(
            RoundedRectangle(cornerRadius: 10)
                .strokeBorder(RunbookTheme.approvalBorder, lineWidth: 1.5)
        )
        .accessibilityElement(children: .contain)
    }
}

struct AgentProgressBannerView: View {
    let stageText: String
    let fraction: Double
    let awaitingCheck: Bool
    let onStop: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 8) {
                ProgressView()
                    .controlSize(.small)
                Text(awaitingCheck ? "Agent finished action — checking result…" : "Agent working on this step")
                    .font(.body.weight(.semibold))
                    .foregroundStyle(RunbookTheme.agentInk)
                Spacer()
                Button("Stop", action: onStop)
                    .controlSize(.small)
                    .buttonStyle(.bordered)
            }
            Text(stageText)
                .font(.caption)
                .foregroundStyle(RunbookTheme.ink)
            ProgressView(value: fraction, total: 1.0)
                .tint(RunbookTheme.agentInk)
            Text("Runs in separate agent runner — never uses your private terminal.")
                .font(.caption2)
                .foregroundStyle(RunbookTheme.muted)
        }
        .padding(11)
        .background(RoundedRectangle(cornerRadius: 9).fill(RunbookTheme.agentWash))
        .overlay(RoundedRectangle(cornerRadius: 9).strokeBorder(RunbookTheme.agentBorder, lineWidth: 1))
    }
}

struct AgentStuckHandbackCardView: View {
    let at: Date
    let doneSoFar: String
    let whatIsLeft: String
    let onRetryAgent: () -> Void
    let onCheckNow: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 9) {
            HStack {
                Image(systemName: "person.badge.exclamationmark")
                    .foregroundStyle(RunbookTheme.dangerInk)
                Text("Agent paused and handed this step back to you")
                    .font(.body.weight(.semibold))
                    .foregroundStyle(RunbookTheme.dangerInk)
                Spacer()
                Text(RunbookTimeText.handedBack(at))
                    .help(RunbookTimeText.exact(at))
                    .font(.caption)
                    .foregroundStyle(RunbookTheme.muted)
            }
            VStack(alignment: .leading, spacing: 3) {
                Text("Done so far")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(RunbookTheme.muted)
                Text(doneSoFar)
                    .font(.body)
                    .foregroundStyle(RunbookTheme.ink)
                    .fixedSize(horizontal: false, vertical: true)
            }
            VStack(alignment: .leading, spacing: 3) {
                Text("What is left")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(RunbookTheme.dangerInk)
                Text(whatIsLeft)
                    .font(.body)
                    .foregroundStyle(RunbookTheme.ink)
                    .fixedSize(horizontal: false, vertical: true)
            }
            HStack(spacing: 8) {
                Button("Check now", action: onCheckNow)
                    .buttonStyle(.borderedProminent)
                Button("Retry with agent", action: onRetryAgent)
                    .buttonStyle(.bordered)
            }
        }
        .padding(12)
        .background(RoundedRectangle(cornerRadius: 10).fill(RunbookTheme.dangerWash))
        .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(RunbookTheme.dangerBorder, lineWidth: 1.2))
    }
}

struct CheckFailureBannerView: View {
    let isRegression: Bool
    let wasTrueAt: Date?
    let failedAt: Date
    let stillFailing: Bool
    let reason: String
    let source: String
    let onCheckAgain: () -> Void

    private var transitionText: String {
        let failed = RunbookTimeText.failed(failedAt, stillFailing: stillFailing)
        guard let wasTrueAt else { return failed }
        return "\(RunbookTimeText.checked(wasTrueAt, .plain)) → \(failed)"
    }

    var body: some View {
        let ink = isRegression ? RunbookTheme.regressedInk : RunbookTheme.dangerInk
        let wash = isRegression ? RunbookTheme.regressedWash : RunbookTheme.dangerWash
        let border = isRegression ? RunbookTheme.regressedBorder : RunbookTheme.dangerBorder

        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 7) {
                Image(systemName: isRegression ? "arrow.uturn.backward.circle.fill" : "exclamationmark.triangle.fill")
                    .foregroundStyle(ink)
                Text(isRegression ? "Was true, no longer passes" : "Check failed")
                    .font(.body.weight(.semibold))
                    .foregroundStyle(ink)
                Spacer()
                Text(transitionText)
                    .font(.caption)
                    .foregroundStyle(RunbookTheme.muted)
                    .help(RunbookTimeText.exact(failedAt))
            }
            Text(reason)
                .font(.body)
                .foregroundStyle(RunbookTheme.ink)
                .textSelection(.enabled)
                .fixedSize(horizontal: false, vertical: true)
            HStack {
                Text("Checked via \(source)")
                    .font(.caption)
                    .foregroundStyle(RunbookTheme.muted)
                Spacer()
                Button("Check again", action: onCheckAgain)
                    .controlSize(.small)
                    .buttonStyle(.bordered)
            }
        }
        .padding(11)
        .background(RoundedRectangle(cornerRadius: 9).fill(wash))
        .overlay(RoundedRectangle(cornerRadius: 9).strokeBorder(border, lineWidth: 1.2))
    }
}

struct CheckEvidenceDisclosureView: View {
    let step: RunbookStepDefinition
    let state: StepRunState
    let isExpanded: Bool
    let onToggle: () -> Void
    let onCheckNow: () -> Void

    var body: some View {
        switch step.checkSpec {
        case .notCheckable(let reason):
            UncheckableNoticePill(reason: reason)
        case .automatic(let specSource, let whatItChecks, _, _):
            VStack(alignment: .leading, spacing: 6) {
                Button(action: onToggle) {
                    HStack(spacing: 6) {
                        Image(systemName: isExpanded ? "chevron.down" : "chevron.right")
                            .font(.caption2.weight(.semibold))
                        Text(summaryTitle)
                            .font(.caption.weight(.medium))
                        Spacer()
                        Text(isExpanded ? "Hide check details" : "Show what was checked")
                            .font(.caption)
                            .foregroundStyle(RunbookTheme.muted)
                    }
                    .foregroundStyle(RunbookTheme.ink)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)

                if isExpanded {
                    VStack(alignment: .leading, spacing: 5) {
                        labeledRow("Check", specSource)
                        labeledRow("Rule", whatItChecks)
                        switch state {
                        case .checked(let at, let trigger, let observed, _):
                            labeledRow("Result", observed)
                            labeledRow("When", RunbookTimeText.withClock(RunbookTimeText.checked(at, trigger), at))
                                .help(RunbookTimeText.exact(at))
                        case .checkFailed(let at, let stillFailing, let reason, _):
                            labeledRow("Result", reason)
                            labeledRow("When", RunbookTimeText.withClock(RunbookTimeText.failed(at, stillFailing: stillFailing), at))
                                .help(RunbookTimeText.exact(at))
                        case .regressed(let wasTrueAt, let failedAt, let stillFailing, let reason, _):
                            labeledRow("Previously", RunbookTimeText.checked(wasTrueAt, .plain))
                                .help(RunbookTimeText.exact(wasTrueAt))
                            labeledRow("Now", "\(reason) — \(RunbookTimeText.withClock(RunbookTimeText.failed(failedAt, stillFailing: stillFailing), failedAt))")
                                .help(RunbookTimeText.exact(failedAt))
                        case .pending(let note):
                            labeledRow("Last check", note ?? "Not checked yet in this session.")
                        default:
                            EmptyView()
                        }
                        HStack {
                            Spacer()
                            Button("Check now", action: onCheckNow)
                                .controlSize(.small)
                                .buttonStyle(.bordered)
                        }
                    }
                    .padding(9)
                    .background(RoundedRectangle(cornerRadius: 8).fill(RunbookTheme.surface))
                    .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(RunbookTheme.border, lineWidth: 1))
                }
            }
        }
    }

    private var summaryTitle: String {
        switch state {
        case .checked(let at, let trigger, let observed, _):
            "\(RunbookTimeText.checked(at, trigger)) · \(observed)"
        case .pending(let note):
            note ?? "Automatic check ready"
        case .checkFailed(let at, let stillFailing, _, _):
            "\(RunbookTimeText.failed(at, stillFailing: stillFailing)) · Click for check details"
        case .regressed(let wasTrueAt, let failedAt, let stillFailing, _, _):
            "\(RunbookTimeText.checked(wasTrueAt, .plain)) → \(RunbookTimeText.failed(failedAt, stillFailing: stillFailing))"
        default:
            "Automatic check details"
        }
    }

    private func labeledRow(_ label: String, _ value: String) -> some View {
        HStack(alignment: .top, spacing: 8) {
            Text(label)
                .font(.caption.weight(.semibold))
                .foregroundStyle(RunbookTheme.muted)
                .frame(width: 68, alignment: .leading)
            Text(value)
                .font(.caption)
                .foregroundStyle(RunbookTheme.ink)
                .textSelection(.enabled)
                .fixedSize(horizontal: false, vertical: true)
        }
    }
}

struct StepInstructionsAndSnippetsView: View {
    let step: RunbookStepDefinition
    let onCopy: (String, String) -> Void
    let onPutInTerminal: (String, String) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 9) {
            ForEach(step.instructions, id: \.self) { paragraph in
                Text(paragraph)
                    .font(RunbookTheme.proseFont)
                    .foregroundStyle(RunbookTheme.ink)
                    .lineSpacing(3)
                    .textSelection(.enabled)
                    .fixedSize(horizontal: false, vertical: true)
            }

            if !step.links.isEmpty {
                HStack(spacing: 10) {
                    ForEach(step.links) { item in
                        if let url = URL(string: item.url) {
                            Link(destination: url) {
                                Label("\(item.label) ↗", systemImage: "safari")
                                    .font(.caption.weight(.medium))
                                    .padding(.horizontal, 9)
                                    .padding(.vertical, 5)
                                    .background(RoundedRectangle(cornerRadius: 7).fill(RunbookTheme.surface))
                                    .overlay(RoundedRectangle(cornerRadius: 7).strokeBorder(RunbookTheme.border, lineWidth: 1))
                            }
                            .buttonStyle(.plain)
                        }
                    }
                }
            }

            ForEach(step.snippets) { snippet in
                let placeholders = snippet.isShellCommand ? CommandPlaceholderDetector.detect(in: snippet.code) : []
                VStack(alignment: .leading, spacing: 5) {
                    HStack(spacing: 6) {
                        Text(snippet.label)
                            .font(.caption.weight(.medium))
                            .foregroundStyle(RunbookTheme.muted)
                        Spacer()
                        if snippet.isShellCommand {
                            Button {
                                onPutInTerminal(snippet.code, snippet.label)
                            } label: {
                                Label("Put in terminal", systemImage: "terminal")
                                    .font(.caption.weight(.medium))
                            }
                            .controlSize(.small)
                            .buttonStyle(.borderedProminent)
                            .accessibilityLabel("Put \(snippet.label) in terminal without running")
                        }
                        Button {
                            onCopy(snippet.code, snippet.label)
                        } label: {
                            Label("Copy", systemImage: "doc.on.doc")
                                .font(.caption.weight(.medium))
                        }
                        .controlSize(.small)
                        .buttonStyle(.bordered)
                        .accessibilityLabel("Copy \(snippet.label)")
                    }

                    if !placeholders.isEmpty {
                        HStack(spacing: 6) {
                            Image(systemName: "pencil.and.outline")
                                .font(.caption2.weight(.bold))
                                .foregroundStyle(RunbookTheme.ownerInk)
                            Text("Fill in before pressing Return:")
                                .font(.caption2.weight(.semibold))
                                .foregroundStyle(RunbookTheme.ownerInk)
                            ForEach(placeholders, id: \.self) { token in
                                Text(token)
                                    .font(RunbookTheme.monoFont.weight(.semibold))
                                    .foregroundStyle(RunbookTheme.ownerInk)
                                    .padding(.horizontal, 6)
                                    .padding(.vertical, 1)
                                    .background(Capsule().fill(RunbookTheme.ownerWash))
                                    .overlay(Capsule().strokeBorder(RunbookTheme.ownerBorder, lineWidth: 1))
                            }
                            Spacer()
                        }
                    }

                    Group {
                        if snippet.isShellCommand {
                            HighlightedCommandTextView(code: snippet.code)
                        } else {
                            Text(snippet.code)
                                .font(RunbookTheme.monoFont)
                                .foregroundStyle(RunbookTheme.ink)
                                .textSelection(.enabled)
                        }
                    }
                    .padding(9)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(RoundedRectangle(cornerRadius: 7).fill(RunbookTheme.codeFill))
                    .overlay(RoundedRectangle(cornerRadius: 7).strokeBorder(RunbookTheme.border, lineWidth: 1))
                }
            }
        }
    }
}

struct StepActionBarView: View {
    @ObservedObject var store: RunbookStore
    let step: RunbookStepDefinition

    @State private var showsQuestionBox = false
    @State private var draftQuestion = ""

    var body: some View {
        let state = store.stepState(step.id)
        let category = store.effectiveCategory(for: step)
        let existingQuestions = store.questions(for: step.id)

        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 8) {
                // Primary actions depending on step capability & state
                if case .cannotStartYet(let codes) = category {
                    Label("Waiting for \(codes.joined(separator: ", ")) to finish first", systemImage: "lock")
                        .font(.caption)
                        .foregroundStyle(RunbookTheme.muted)
                } else {
                    if step.actor.canAgentRun && !state.isSatisfied && !state.isAgentBusy {
                        if case .needsApproval = state {
                            EmptyView()
                        } else {
                            Button {
                                store.startAgentOnStep(step.id)
                            } label: {
                                Label(step.agentSpec?.buttonTitle ?? "Do this for me", systemImage: "sparkles")
                            }
                            .buttonStyle(.borderedProminent)
                        }
                    }

                    if step.checkSpec.isAutomatic && !state.isAgentBusy {
                        Button {
                            store.runCheck(stepID: step.id, outcome: .pass)
                        } label: {
                            Label(state.isSatisfied ? "Check again" : "Check now", systemImage: "arrow.clockwise")
                        }
                        .buttonStyle(.bordered)
                    }

                    if !step.checkSpec.isAutomatic {
                        if state.isOwnerClaim {
                            Button("Undo mark done") {
                                store.undoUncheckableStep(stepID: step.id)
                            }
                            .buttonStyle(.bordered)
                        } else {
                            Button {
                                store.markUncheckableStepDone(stepID: step.id)
                            } label: {
                                Label("Mark done (not checked)", systemImage: "person.crop.circle.badge.checkmark")
                            }
                            .buttonStyle(.borderedProminent)
                            .tint(RunbookTheme.claimedInk)
                        }
                    }
                }

                Button {
                    showsQuestionBox.toggle()
                } label: {
                    Label(
                        existingQuestions.isEmpty ? "Ask a question…" : "Questions (\(existingQuestions.count))",
                        systemImage: "bubble.left.and.bubble.right"
                    )
                }
                .buttonStyle(.bordered)

                Spacer()

                // Prototype simulation menu so the owner can test external completion, failures, and stuck agents on any step
                Menu {
                    if let hint = step.externalCompletionHint {
                        Button {
                            store.simulateCompletedElsewhere(stepID: step.id)
                        } label: {
                            Label(hint, systemImage: "checkmark.circle")
                        }
                    }
                    if step.checkSpec.isAutomatic {
                        Button {
                            store.runCheck(stepID: step.id, outcome: .failWithSampleReason)
                        } label: {
                            Label("Simulate check failing", systemImage: "exclamationmark.triangle")
                        }
                    }
                    if step.agentSpec != nil {
                        Button {
                            store.startAgentOnStep(step.id, simulateStuck: true)
                        } label: {
                            Label("Simulate agent getting stuck", systemImage: "person.badge.exclamationmark")
                        }
                    }
                } label: {
                    Label("Simulate", systemImage: "flask")
                        .font(.caption)
                }
                .menuStyle(.borderlessButton)
                .fixedSize()
                .help("Prototype simulation controls to test external self-ticking, failed checks, and stuck agents")
            }

            if let hint = step.externalCompletionHint, !state.isSatisfied, !isLocked(category) {
                HStack(spacing: 6) {
                    Image(systemName: "flask")
                        .font(.caption2)
                        .foregroundStyle(RunbookTheme.muted)
                    Text("Prototype shortcut:")
                        .font(.caption)
                        .foregroundStyle(RunbookTheme.muted)
                    Button(hint) {
                        store.simulateCompletedElsewhere(stepID: step.id)
                    }
                    .controlSize(.small)
                    .buttonStyle(.link)
                }
            }

            if showsQuestionBox || !existingQuestions.isEmpty {
                questionPanel(existingQuestions: existingQuestions)
            }
        }
    }

    private func isLocked(_ category: EffectiveStepCategory) -> Bool {
        if case .cannotStartYet = category { return true }
        return false
    }

    private func questionPanel(existingQuestions: [QuestionExchange]) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack {
                Image(systemName: "bubble.left.and.bubble.right.fill")
                    .font(.caption)
                    .foregroundStyle(RunbookTheme.muted)
                Text("Ask about \(step.code) · \(step.title)")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(RunbookTheme.ink)
                Spacer()
                Text("Sample Coordinator answers")
                    .font(.caption2)
                    .foregroundStyle(RunbookTheme.muted)
            }

            if !step.sampleQuestions.isEmpty {
                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(spacing: 6) {
                        ForEach(step.sampleQuestions) { sample in
                            Button(sample.question) {
                                store.askQuestion(on: step.id, question: sample.question)
                            }
                            .controlSize(.small)
                            .buttonStyle(.bordered)
                        }
                    }
                }
            }

            ForEach(existingQuestions) { item in
                VStack(alignment: .leading, spacing: 4) {
                    Text("You: \(item.question)")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(RunbookTheme.ink)
                    if let excerpt = item.selectedTerminalExcerpt {
                        Text(excerpt)
                            .font(RunbookTheme.monoFont)
                            .foregroundStyle(RunbookTheme.muted)
                            .padding(6)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .background(RoundedRectangle(cornerRadius: 5).fill(RunbookTheme.codeFill))
                    }
                    Text(item.answer)
                        .font(.callout)
                        .foregroundStyle(RunbookTheme.ink)
                        .textSelection(.enabled)
                        .fixedSize(horizontal: false, vertical: true)
                }
                .padding(8)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(RoundedRectangle(cornerRadius: 7).fill(RunbookTheme.surfaceElevated))
                .overlay(RoundedRectangle(cornerRadius: 7).strokeBorder(RunbookTheme.border, lineWidth: 1))
            }

            HStack(spacing: 6) {
                TextField("Ask a question about \(step.code)…", text: $draftQuestion)
                    .textFieldStyle(.roundedBorder)
                    .font(.callout)
                    .onSubmit {
                        submitDraft()
                    }
                Button("Ask") {
                    submitDraft()
                }
                .buttonStyle(.borderedProminent)
                .controlSize(.small)
                .disabled(draftQuestion.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            }
        }
        .padding(10)
        .background(RoundedRectangle(cornerRadius: 9).fill(RunbookTheme.surface))
        .overlay(RoundedRectangle(cornerRadius: 9).strokeBorder(RunbookTheme.border, lineWidth: 1))
    }

    private func submitDraft() {
        let text = draftQuestion.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty else { return }
        store.askQuestion(on: step.id, question: text)
        draftQuestion = ""
    }
}

struct FullStepDetailBodyView: View {
    @ObservedObject var store: RunbookStore
    let step: RunbookStepDefinition

    var body: some View {
        let state = store.stepState(step.id)

        VStack(alignment: .leading, spacing: 12) {
            switch state {
            case .needsApproval(let proposal, let preparedAt):
                PlainApprovalCardView(
                    step: step,
                    proposal: proposal,
                    preparedAt: preparedAt,
                    onApprove: { store.approveStepAction(step.id) },
                    onNotNow: { store.deferStepApproval(step.id) }
                )
            case .agentPreparing(let detail):
                AgentProgressBannerView(
                    stageText: detail,
                    fraction: 0.18,
                    awaitingCheck: false,
                    onStop: { store.stopStepAgent(step.id) }
                )
            case .agentWorking(let stageText, let fraction, let awaitingCheck):
                AgentProgressBannerView(
                    stageText: stageText,
                    fraction: fraction,
                    awaitingCheck: awaitingCheck,
                    onStop: { store.stopStepAgent(step.id) }
                )
            case .agentStuck(let at, let doneSoFar, let whatIsLeft):
                AgentStuckHandbackCardView(
                    at: at,
                    doneSoFar: doneSoFar,
                    whatIsLeft: whatIsLeft,
                    onRetryAgent: { store.startAgentOnStep(step.id) },
                    onCheckNow: { store.runCheck(stepID: step.id, outcome: .pass) }
                )
            case .checkFailed(let at, let stillFailing, let reason, let source):
                CheckFailureBannerView(
                    isRegression: false,
                    wasTrueAt: nil,
                    failedAt: at,
                    stillFailing: stillFailing,
                    reason: reason,
                    source: source,
                    onCheckAgain: { store.runCheck(stepID: step.id, outcome: .pass) }
                )
            case .regressed(let wasTrueAt, let failedAt, let stillFailing, let reason, let source):
                CheckFailureBannerView(
                    isRegression: true,
                    wasTrueAt: wasTrueAt,
                    failedAt: failedAt,
                    stillFailing: stillFailing,
                    reason: reason,
                    source: source,
                    onCheckAgain: { store.runCheck(stepID: step.id, outcome: .pass) }
                )
            default:
                EmptyView()
            }

            StepInstructionsAndSnippetsView(
                step: step,
                onCopy: { text, label in store.copyToPasteboard(text, label: label) },
                onPutInTerminal: { text, label in
                    store.terminal.putInTerminal(rawCommand: text, label: label, for: step)
                }
            )

            CheckEvidenceDisclosureView(
                step: step,
                state: state,
                isExpanded: store.isEvidenceExpanded(for: step.id),
                onToggle: { store.toggleEvidenceExpanded(for: step.id) },
                onCheckNow: { store.runCheck(stepID: step.id, outcome: .pass) }
            )

            StepActionBarView(store: store, step: step)
        }
    }
}
