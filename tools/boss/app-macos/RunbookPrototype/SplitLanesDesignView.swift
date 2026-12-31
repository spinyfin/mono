import SwiftUI

/// Design 4: Your Queue vs Agents
/// Separates what is waiting on the owner right now (approvals, regressions/failed checks,
/// and your ready steps) from what agents are doing, what is waiting on prerequisites, and what is completed.
struct SplitLanesDesignView: View {
    @ObservedObject var store: RunbookStore
    @State private var expandedSecondaryStepIDs: Set<String> = []
    @State private var showsBlockedSteps = true
    @State private var showsCompletedSteps = true

    var body: some View {
        GeometryReader { geo in
            let sideBySide = geo.size.width >= 900
            if sideBySide {
                HStack(alignment: .top, spacing: 0) {
                    ScrollView {
                        ownerQueueColumn
                            .padding(20)
                    }
                    .frame(width: geo.size.width * 0.54)

                    Divider()

                    ScrollView {
                        agentAndPipelineColumn
                            .padding(20)
                    }
                    .frame(width: geo.size.width * 0.46)
                }
            } else {
                ScrollView {
                    VStack(alignment: .leading, spacing: 20) {
                        ownerQueueColumn
                        Divider()
                        agentAndPipelineColumn
                    }
                    .padding(18)
                }
            }
        }
        .background(RunbookTheme.ground)
    }

    private var ownerQueueColumn: some View {
        let rb = store.activeRunbook
        let approvals = rb.steps.filter { store.effectiveCategory(for: $0) == .needsApproval }
        let problems = rb.steps.filter {
            let cat = store.effectiveCategory(for: $0)
            return cat == .wasTrueNowFailing || cat == .failedOrStuck
        }
        let ownerTurns = rb.steps.filter { store.effectiveCategory(for: $0) == .waitingForOwner }
        let totalOwnerCount = approvals.count + problems.count + ownerTurns.count

        return VStack(alignment: .leading, spacing: 14) {
            HStack {
                Label("Needs You Now", systemImage: "person.fill.checkmark")
                    .font(RunbookTheme.sectionFont)
                    .foregroundStyle(RunbookTheme.ink)
                Text("\(totalOwnerCount)")
                    .font(.caption.monospacedDigit().weight(.bold))
                    .padding(.horizontal, 7)
                    .padding(.vertical, 2)
                    .background(Capsule().fill(totalOwnerCount > 0 ? RunbookTheme.ownerWash : RunbookTheme.surface))
                    .foregroundStyle(totalOwnerCount > 0 ? RunbookTheme.ownerInk : RunbookTheme.muted)
                Spacer()
                Text("Sorted by urgency")
                    .font(.caption)
                    .foregroundStyle(RunbookTheme.muted)
            }

            if totalOwnerCount == 0 {
                VStack(alignment: .leading, spacing: 6) {
                    HStack(spacing: 8) {
                        Image(systemName: "checkmark.circle.fill")
                            .font(.title3)
                            .foregroundStyle(RunbookTheme.checkedInk)
                        Text("Nothing is waiting on you right now")
                            .font(.body.weight(.semibold))
                            .foregroundStyle(RunbookTheme.ink)
                    }
                    Text("Any ongoing checks or agent steps appear in the right lane. If an agent prepares an outside-service change or hits a problem, it surfaces right here.")
                        .font(.callout)
                        .foregroundStyle(RunbookTheme.muted)
                }
                .padding(16)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(RoundedRectangle(cornerRadius: 11).fill(RunbookTheme.surfaceElevated))
                .overlay(RoundedRectangle(cornerRadius: 11).strokeBorder(RunbookTheme.border, lineWidth: 1))
            } else {
                ForEach(approvals + problems + ownerTurns) { step in
                    ownerActionCard(step)
                }
            }
        }
    }

    private func ownerActionCard(_ step: RunbookStepDefinition) -> some View {
        let state = store.stepState(step.id)
        let category = store.effectiveCategory(for: step)
        let style = RunbookTheme.badgeStyle(for: category)

        return VStack(alignment: .leading, spacing: 12) {
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                Text(step.code)
                    .font(RunbookTheme.monoFont.weight(.bold))
                    .foregroundStyle(RunbookTheme.muted)
                Text(step.title)
                    .font(RunbookTheme.stepTitleFont)
                    .foregroundStyle(RunbookTheme.ink)
                Spacer()
                StepStatusBadge(category: category, state: state)
            }

            Text(step.section)
                .font(.caption)
                .foregroundStyle(RunbookTheme.muted)

            FullStepDetailBodyView(store: store, step: step)
        }
        .padding(15)
        .background(RoundedRectangle(cornerRadius: 11).fill(RunbookTheme.surfaceElevated))
        .overlay(RoundedRectangle(cornerRadius: 11).strokeBorder(style.border, lineWidth: 1.5))
        .onTapGesture {
            store.selectStep(step.id)
        }
    }

    private var agentAndPipelineColumn: some View {
        let rb = store.activeRunbook
        let agentActive = rb.steps.filter {
            let cat = store.effectiveCategory(for: $0)
            return cat == .agentWorking || cat == .checking
        }
        let agentReady = rb.steps.filter { store.effectiveCategory(for: $0) == .readyForAgent }
        let blocked = rb.steps.filter {
            if case .cannotStartYet = store.effectiveCategory(for: $0) { return true }
            return false
        }
        let completed = rb.steps.filter { store.stepState($0.id).isSatisfied }

        return VStack(alignment: .leading, spacing: 16) {
            // 1. Agent Activity & Ready Agent Steps
            VStack(alignment: .leading, spacing: 10) {
                HStack {
                    Label("Agent Work & Automatic Checks", systemImage: "sparkles")
                        .font(RunbookTheme.sectionFont)
                        .foregroundStyle(RunbookTheme.ink)
                    Spacer()
                    if store.waveActiveByRunbook[rb.id] == true {
                        Button("Stop wave") { store.stopAgentWave() }
                            .controlSize(.mini)
                            .buttonStyle(.bordered)
                    } else if !agentReady.isEmpty {
                        Button("Do everything you can") { store.doEverythingYouCan() }
                            .controlSize(.mini)
                            .buttonStyle(.borderedProminent)
                            .tint(RunbookTheme.agentInk)
                    }
                }

                if agentActive.isEmpty && agentReady.isEmpty {
                    Text("No automated steps running right now.")
                        .font(.caption)
                        .foregroundStyle(RunbookTheme.muted)
                        .padding(10)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(RoundedRectangle(cornerRadius: 8).fill(RunbookTheme.surface))
                } else {
                    ForEach(agentActive + agentReady) { step in
                        compactExpandableRow(step, defaultOpen: store.effectiveCategory(for: step) == .agentWorking)
                    }
                }
            }

            // 2. Waiting on prerequisites
            if !blocked.isEmpty {
                DisclosureGroup(isExpanded: $showsBlockedSteps) {
                    VStack(spacing: 6) {
                        ForEach(blocked) { step in
                            compactExpandableRow(step, defaultOpen: false)
                        }
                    }
                    .padding(.top, 6)
                } label: {
                    HStack {
                        Label("Cannot start yet (\(blocked.count))", systemImage: "lock")
                            .font(.subheadline.weight(.semibold))
                            .foregroundStyle(RunbookTheme.ink)
                        Spacer()
                    }
                }
            }

            // 3. Completed (separating Checked truth from Marked done by you)
            DisclosureGroup(isExpanded: $showsCompletedSteps) {
                VStack(spacing: 6) {
                    if completed.isEmpty {
                        Text("No completed steps yet.")
                            .font(.caption)
                            .foregroundStyle(RunbookTheme.muted)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .padding(.vertical, 4)
                    } else {
                        ForEach(completed) { step in
                            compactExpandableRow(step, defaultOpen: false)
                        }
                    }
                }
                .padding(.top, 6)
            } label: {
                let checkedCount = completed.filter { store.stepState($0.id).isCheckedTruth }.count
                let markedCount = completed.filter { store.stepState($0.id).isOwnerClaim }.count
                HStack(spacing: 6) {
                    Label(
                        markedCount > 0
                            ? "Completed (\(checkedCount) checked · \(markedCount) marked by you)"
                            : "Completed (\(checkedCount) checked)",
                        systemImage: "checkmark.seal.fill"
                    )
                    .font(.subheadline.weight(.semibold))
                    .foregroundStyle(RunbookTheme.ink)
                    Spacer()
                }
            }
        }
    }

    private func compactExpandableRow(_ step: RunbookStepDefinition, defaultOpen: Bool) -> some View {
        let state = store.stepState(step.id)
        let category = store.effectiveCategory(for: step)
        let isOpen = expandedSecondaryStepIDs.contains(step.id) || (defaultOpen && !state.isSatisfied)

        return VStack(alignment: .leading, spacing: 8) {
            Button {
                store.selectStep(step.id)
                if expandedSecondaryStepIDs.contains(step.id) {
                    expandedSecondaryStepIDs.remove(step.id)
                } else {
                    expandedSecondaryStepIDs.insert(step.id)
                }
            } label: {
                HStack(spacing: 8) {
                    Image(systemName: isOpen ? "chevron.down" : "chevron.right")
                        .font(.caption2.weight(.bold))
                        .foregroundStyle(RunbookTheme.muted)
                    Text(step.code)
                        .font(RunbookTheme.monoFont.weight(.semibold))
                        .foregroundStyle(RunbookTheme.muted)
                    Text(step.title)
                        .font(.callout.weight(.medium))
                        .foregroundStyle(RunbookTheme.ink)
                        .lineLimit(1)
                    Spacer(minLength: 4)
                    StepStatusBadge(category: category, state: state)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)

            if case .agentWorking(let stageText, let fraction, _) = state {
                VStack(alignment: .leading, spacing: 4) {
                    Text(stageText)
                        .font(.caption)
                        .foregroundStyle(RunbookTheme.agentInk)
                    ProgressView(value: fraction, total: 1.0)
                        .tint(RunbookTheme.agentInk)
                }
            }

            if isOpen {
                Divider()
                FullStepDetailBodyView(store: store, step: step)
            }
        }
        .padding(10)
        .background(RoundedRectangle(cornerRadius: 9).fill(RunbookTheme.surfaceElevated))
        .overlay(RoundedRectangle(cornerRadius: 9).strokeBorder(RunbookTheme.border, lineWidth: 1))
    }
}
