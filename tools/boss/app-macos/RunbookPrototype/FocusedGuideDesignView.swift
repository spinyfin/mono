import SwiftUI

/// Design 3: Focused Guide
/// Shows one active step on stage at a time so the next action has zero competition,
/// with clickable progress pills above (grouped by section for 40+ step runbooks) and
/// live alerts when an earlier step regresses or an agent finishes preparing an approval elsewhere.
struct FocusedGuideDesignView: View {
    @ObservedObject var store: RunbookStore

    var body: some View {
        let rb = store.activeRunbook
        let step = store.selectedStep
        let state = store.stepState(step.id)
        let category = store.effectiveCategory(for: step)
        let currentIndex = rb.steps.firstIndex(where: { $0.id == step.id }) ?? 0

        VStack(spacing: 0) {
            progressRail(runbook: rb, activeStep: step)
            Divider()

            ScrollView {
                VStack(alignment: .leading, spacing: 14) {
                    elsewhereCallouts(runbook: rb, currentStepID: step.id)

                    // Single-step focused stage card
                    VStack(alignment: .leading, spacing: 14) {
                        HStack(alignment: .center) {
                            Text("Step \(currentIndex + 1) of \(rb.steps.count) · \(step.section)")
                                .font(.caption.weight(.semibold))
                                .foregroundStyle(RunbookTheme.muted)
                            Spacer()
                            Text(step.actor.shortLabel)
                                .font(.caption.weight(.medium))
                                .foregroundStyle(RunbookTheme.muted)
                            StepStatusBadge(category: category, state: state)
                        }

                        HStack(alignment: .firstTextBaseline, spacing: 10) {
                            Text(step.code)
                                .font(.system(.title2, design: .monospaced).weight(.bold))
                                .foregroundStyle(RunbookTheme.muted)
                            Text(step.title)
                                .font(.title2.weight(.semibold))
                                .foregroundStyle(RunbookTheme.ink)
                        }

                        Divider()

                        FullStepDetailBodyView(store: store, step: step)

                        Divider()

                        // Stage navigation footer
                        HStack(spacing: 10) {
                            Button {
                                store.stepSelectionByOffset(-1)
                            } label: {
                                Label("Previous", systemImage: "arrow.left")
                            }
                            .buttonStyle(.bordered)
                            .disabled(currentIndex == 0)

                            Spacer()

                            let nextAction = store.nextUpHeadline()
                            if let targetID = nextAction.stepID,
                               let code = nextAction.stepCode,
                               targetID != step.id {
                                Button {
                                    store.selectStep(targetID)
                                } label: {
                                    Label("Jump to next for you (\(code))", systemImage: "bolt.fill")
                                }
                                .buttonStyle(.borderedProminent)
                            }

                            Button {
                                store.stepSelectionByOffset(1)
                            } label: {
                                Label("Next step", systemImage: "arrow.right")
                            }
                            .buttonStyle(.bordered)
                            .disabled(currentIndex >= rb.steps.count - 1)
                        }
                    }
                    .padding(20)
                    .background(RoundedRectangle(cornerRadius: 14).fill(RunbookTheme.surfaceElevated))
                    .overlay(RoundedRectangle(cornerRadius: 14).strokeBorder(RunbookTheme.border, lineWidth: 1.2))
                }
                .frame(maxWidth: 780, alignment: .leading)
                .padding(24)
                .frame(maxWidth: .infinity)
            }
        }
        .background(RunbookTheme.ground)
    }

    @ViewBuilder
    private func progressRail(runbook: RunbookDefinition, activeStep: RunbookStepDefinition) -> some View {
        if runbook.steps.count <= 14 {
            ScrollView(.horizontal, showsIndicators: false) {
                HStack(spacing: 6) {
                    ForEach(runbook.steps) { step in
                        stepPill(step, isCurrent: step.id == activeStep.id)
                    }
                }
                .padding(.horizontal, 18)
                .padding(.vertical, 10)
            }
            .background(RunbookTheme.surface)
        } else {
            // Section phase bar + active section step pills for 40+ step runbooks
            VStack(alignment: .leading, spacing: 6) {
                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(spacing: 6) {
                        ForEach(runbook.sections, id: \.self) { section in
                            sectionPill(section: section, runbook: runbook, isActiveSection: activeStep.section == section)
                        }
                    }
                    .padding(.horizontal, 18)
                }
                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(spacing: 5) {
                        Text(activeStep.section + ":")
                            .font(.caption2.weight(.semibold))
                            .foregroundStyle(RunbookTheme.muted)
                        ForEach(runbook.steps.filter { $0.section == activeStep.section }) { step in
                            stepPill(step, isCurrent: step.id == activeStep.id)
                        }
                    }
                    .padding(.horizontal, 18)
                }
            }
            .padding(.vertical, 8)
            .background(RunbookTheme.surface)
        }
    }

    private func stepPill(_ step: RunbookStepDefinition, isCurrent: Bool) -> some View {
        let category = store.effectiveCategory(for: step)
        let style = RunbookTheme.badgeStyle(for: category)

        return Button {
            store.selectStep(step.id)
        } label: {
            HStack(spacing: 4) {
                if category == .agentWorking || category == .checking {
                    ProgressView().controlSize(.mini)
                } else {
                    Image(systemName: style.icon)
                        .font(.caption2.weight(.semibold))
                        .foregroundStyle(style.ink)
                }
                Text(step.code)
                    .font(RunbookTheme.monoFont.weight(isCurrent ? .bold : .medium))
                    .foregroundStyle(RunbookTheme.ink)
            }
            .padding(.horizontal, 9)
            .padding(.vertical, 5)
            .background(
                Capsule()
                    .fill(isCurrent ? RunbookTheme.surfaceElevated : style.wash.opacity(0.85))
            )
            .overlay(
                Capsule()
                    .strokeBorder(
                        isCurrent ? Color.accentColor : style.border,
                        style: category == .markedDoneNotChecked
                            ? StrokeStyle(lineWidth: isCurrent ? 1.8 : 1.1, dash: [3, 2])
                            : StrokeStyle(lineWidth: isCurrent ? 1.8 : 1)
                    )
            )
        }
        .buttonStyle(.plain)
        .help("\(step.code): \(step.title) — \(category.shortPlainLabel)")
        .accessibilityLabel("\(step.code), \(step.title), \(category.shortPlainLabel)")
    }

    private func sectionPill(section: String, runbook: RunbookDefinition, isActiveSection: Bool) -> some View {
        let steps = runbook.steps.filter { $0.section == section }
        let done = steps.filter { store.stepState($0.id).isSatisfied }.count
        let hasUrgent = steps.contains { store.effectiveCategory(for: $0).needsOwnerNow }
        let shortName = section.components(separatedBy: ".").first ?? section

        return Button {
            let target = steps.first(where: { store.effectiveCategory(for: $0).needsOwnerNow }) ?? steps[0]
            store.selectStep(target.id)
        } label: {
            HStack(spacing: 5) {
                if done == steps.count {
                    Image(systemName: "checkmark.seal.fill")
                        .font(.caption2)
                        .foregroundStyle(RunbookTheme.checkedInk)
                } else if hasUrgent {
                    Circle()
                        .fill(RunbookTheme.ownerInk)
                        .frame(width: 6, height: 6)
                }
                Text("Section \(shortName) (\(done)/\(steps.count))")
                    .font(.caption.weight(isActiveSection ? .semibold : .regular))
                    .foregroundStyle(RunbookTheme.ink)
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 4)
            .background(Capsule().fill(isActiveSection ? RunbookTheme.surfaceElevated : RunbookTheme.ground))
            .overlay(Capsule().strokeBorder(isActiveSection ? Color.accentColor : RunbookTheme.border, lineWidth: isActiveSection ? 1.5 : 1))
        }
        .buttonStyle(.plain)
    }

    @ViewBuilder
    private func elsewhereCallouts(runbook: RunbookDefinition, currentStepID: String) -> some View {
        let otherApprovals = runbook.steps.filter {
            $0.id != currentStepID && store.effectiveCategory(for: $0) == .needsApproval
        }
        let otherRegressions = runbook.steps.filter {
            $0.id != currentStepID && store.effectiveCategory(for: $0) == .wasTrueNowFailing
        }
        let runningAgents = runbook.steps.filter {
            $0.id != currentStepID && store.effectiveCategory(for: $0) == .agentWorking
        }

        if !otherApprovals.isEmpty || !otherRegressions.isEmpty || !runningAgents.isEmpty {
            VStack(alignment: .leading, spacing: 6) {
                ForEach(otherApprovals) { step in
                    elsewhereRow(
                        icon: "hand.raised.fill",
                        ink: RunbookTheme.approvalInk,
                        wash: RunbookTheme.approvalWash,
                        text: "Approval waiting on \(step.code): \(step.title)",
                        stepID: step.id,
                        buttonLabel: "Review \(step.code)"
                    )
                }
                ForEach(otherRegressions) { step in
                    elsewhereRow(
                        icon: "arrow.uturn.backward.circle.fill",
                        ink: RunbookTheme.regressedInk,
                        wash: RunbookTheme.regressedWash,
                        text: "Earlier step \(step.code) is no longer passing: \(step.title)",
                        stepID: step.id,
                        buttonLabel: "Inspect \(step.code)"
                    )
                }
                ForEach(runningAgents) { step in
                    elsewhereRow(
                        icon: "bolt.horizontal.circle.fill",
                        ink: RunbookTheme.agentInk,
                        wash: RunbookTheme.agentWash,
                        text: "Meanwhile, agent is working on \(step.code): \(step.title)",
                        stepID: step.id,
                        buttonLabel: "View \(step.code)"
                    )
                }
            }
        }
    }

    private func elsewhereRow(icon: String, ink: Color, wash: Color, text: String, stepID: String, buttonLabel: String) -> some View {
        HStack(spacing: 8) {
            Image(systemName: icon)
                .foregroundStyle(ink)
            Text(text)
                .font(.caption.weight(.medium))
                .foregroundStyle(RunbookTheme.ink)
                .lineLimit(1)
            Spacer()
            Button(buttonLabel) {
                store.selectStep(stepID)
            }
            .controlSize(.mini)
            .buttonStyle(.bordered)
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 7)
        .background(RoundedRectangle(cornerRadius: 8).fill(wash))
    }
}
