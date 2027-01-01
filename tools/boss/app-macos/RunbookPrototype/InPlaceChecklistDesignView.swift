import SwiftUI

/// Design 1: In-Place List
/// Steps stay in document order; finished steps fold to a single compact line (keeping Checked
/// distinct from Marked done by you), while urgent and current steps open right in place.
struct InPlaceChecklistDesignView: View {
    @ObservedObject var store: RunbookStore
    @State private var manuallyExpandedStepIDs: Set<String> = []
    @State private var manuallyCollapsedStepIDs: Set<String> = []
    @State private var expandedDoneSections: Set<String> = []

    var body: some View {
        let rb = store.activeRunbook

        ScrollViewReader { proxy in
            ScrollView {
                VStack(alignment: .leading, spacing: 16) {
                    Text(rb.intro)
                        .font(.callout)
                        .foregroundStyle(RunbookTheme.muted)
                        .fixedSize(horizontal: false, vertical: true)

                    ForEach(rb.sections, id: \.self) { section in
                        let sectionSteps = rb.steps.filter { $0.section == section }
                        sectionBlock(section: section, steps: sectionSteps)
                    }
                }
                .frame(maxWidth: 820, alignment: .leading)
                .padding(.horizontal, 24)
                .padding(.vertical, 18)
                .frame(maxWidth: .infinity)
            }
            // Opening the list (or another runbook) lands on the current step.
            .task(id: store.activeRunbookID) {
                proxy.scrollTo(store.activeSession.selectedStepID, anchor: .center)
            }
            .onChange(of: store.selectionSerial) { _, _ in
                let newID = store.activeSession.selectedStepID
                manuallyCollapsedStepIDs.remove(newID)
                withAnimation(.easeInOut(duration: 0.18)) {
                    proxy.scrollTo(newID, anchor: .center)
                }
            }
        }
        .background(RunbookTheme.ground)
    }

    @ViewBuilder
    private func sectionBlock(section: String, steps: [RunbookStepDefinition]) -> some View {
        let allDone = steps.allSatisfy { store.stepState($0.id).isSatisfied }
        let checkedCount = steps.filter { store.stepState($0.id).isCheckedTruth }.count
        let markedCount = steps.filter { store.stepState($0.id).isOwnerClaim }.count
        let foldSection = allDone && store.activeRunbook.steps.count > 15 && !expandedDoneSections.contains(section)
            && !steps.contains(where: { $0.id == store.activeSession.selectedStepID })

        VStack(alignment: .leading, spacing: 8) {
            HStack {
                Text(section)
                    .font(RunbookTheme.sectionFont)
                    .foregroundStyle(RunbookTheme.ink)
                Spacer()
                if allDone {
                    let detail = markedCount > 0
                        ? "\(checkedCount) checked, \(markedCount) marked done"
                        : "\(checkedCount) of \(steps.count) checked"
                    Button {
                        if expandedDoneSections.contains(section) {
                            expandedDoneSections.remove(section)
                        } else {
                            expandedDoneSections.insert(section)
                        }
                    } label: {
                        HStack(spacing: 5) {
                            Image(systemName: "checkmark.seal.fill")
                                .foregroundStyle(RunbookTheme.checkedInk)
                            Text(detail)
                            if store.activeRunbook.steps.count > 15 {
                                Text(foldSection ? "· Show" : "· Fold")
                                    .foregroundStyle(Color.accentColor)
                            }
                        }
                        .font(.caption.weight(.medium))
                        .foregroundStyle(RunbookTheme.muted)
                    }
                    .buttonStyle(.plain)
                } else {
                    let doneHere = checkedCount + markedCount
                    Text("\(doneHere)/\(steps.count)")
                        .font(.caption.monospacedDigit())
                        .foregroundStyle(RunbookTheme.muted)
                }
            }

            if !foldSection {
                VStack(spacing: 8) {
                    ForEach(steps) { step in
                        stepCard(step)
                            .id(step.id)
                    }
                }
            }
        }
    }

    private func shouldOpenInPlace(_ step: RunbookStepDefinition) -> Bool {
        if manuallyCollapsedStepIDs.contains(step.id) { return false }
        if manuallyExpandedStepIDs.contains(step.id) { return true }
        if store.activeSession.selectedStepID == step.id { return true }

        let state = store.stepState(step.id)
        if state.isUrgentProblemOrApproval || state.isAgentBusy { return true }

        let category = store.effectiveCategory(for: step)
        if category == .waitingForOwner {
            // Auto-open the first ready owner step so what to do next is immediately actionable.
            let firstOwner = store.activeRunbook.steps.first { store.effectiveCategory(for: $0) == .waitingForOwner }
            return firstOwner?.id == step.id
        }
        return false
    }

    private func stepCard(_ step: RunbookStepDefinition) -> some View {
        let state = store.stepState(step.id)
        let category = store.effectiveCategory(for: step)
        let isOpen = shouldOpenInPlace(step)
        let isSelected = store.activeSession.selectedStepID == step.id
        let style = RunbookTheme.badgeStyle(for: category)

        return VStack(alignment: .leading, spacing: 0) {
            Button {
                if isOpen {
                    manuallyExpandedStepIDs.remove(step.id)
                    manuallyCollapsedStepIDs.insert(step.id)
                } else {
                    store.selectStep(step.id)
                    manuallyCollapsedStepIDs.remove(step.id)
                    manuallyExpandedStepIDs.insert(step.id)
                }
            } label: {
                HStack(alignment: .center, spacing: 10) {
                    Image(systemName: isOpen ? "chevron.down" : "chevron.right")
                        .font(.caption2.weight(.bold))
                        .foregroundStyle(RunbookTheme.muted)
                        .frame(width: 10)

                    Text(step.code)
                        .font(RunbookTheme.monoFont.weight(.semibold))
                        .foregroundStyle(RunbookTheme.muted)
                        .frame(width: 30, alignment: .leading)

                    VStack(alignment: .leading, spacing: 2) {
                        HStack(spacing: 6) {
                            Text(step.title)
                                .font(RunbookTheme.stepTitleFont)
                                .foregroundStyle(category.isLocked ? RunbookTheme.muted : RunbookTheme.ink)
                                .multilineTextAlignment(.leading)
                            if !step.checkSpec.isAutomatic && !state.isOwnerClaim {
                                Text("Not checkable")
                                    .font(.caption2.weight(.medium))
                                    .foregroundStyle(RunbookTheme.claimedInk)
                                    .padding(.horizontal, 6)
                                    .padding(.vertical, 1)
                                    .background(Capsule().fill(RunbookTheme.claimedWash))
                            }
                        }

                        if !isOpen, let compactNote = compactSubline(for: step, state: state) {
                            Text(compactNote)
                                .help(state.eventTime.map(RunbookTimeText.exact) ?? "")
                                .font(.caption)
                                .foregroundStyle(RunbookTheme.muted)
                                .lineLimit(1)
                        }
                    }

                    Spacer(minLength: 8)

                    Text(step.actor.shortLabel)
                        .font(.caption)
                        .foregroundStyle(RunbookTheme.muted)

                    StepStatusBadge(category: category, state: state)
                }
                .padding(.horizontal, 12)
                .padding(.vertical, isOpen ? 11 : 8)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)

            if isOpen {
                Divider()
                    .padding(.horizontal, 12)
                FullStepDetailBodyView(store: store, step: step)
                    .padding(14)
            }
        }
        .background(
            RoundedRectangle(cornerRadius: 10)
                .fill(isOpen ? RunbookTheme.surfaceElevated : RunbookTheme.ground)
        )
        .overlay(
            RoundedRectangle(cornerRadius: 10)
                .strokeBorder(
                    cardBorderColor(category: category, isSelected: isSelected, isOpen: isOpen, styleBorder: style.border),
                    lineWidth: (category.needsOwnerNow || isSelected) ? 1.5 : 1
                )
        )
        .accessibilityElement(children: .contain)
        .accessibilityLabel("\(step.code), \(step.title), \(category.shortPlainLabel)")
    }

    private func compactSubline(for step: RunbookStepDefinition, state: StepRunState) -> String? {
        switch state {
        case .checked(_, _, let observed, _):
            return observed
        case .markedDoneByOwner(let at):
            let whenLabel = RunbookTimeText.markedDone(at)
            if let reason = step.checkSpec.uncheckableReason {
                return "\(whenLabel) · No automatic check (\(reason))"
            }
            return whenLabel
        case .pending(let note):
            return note
        default:
            return nil
        }
    }

    private func cardBorderColor(category: EffectiveStepCategory, isSelected: Bool, isOpen: Bool, styleBorder: Color) -> Color {
        if category.needsOwnerNow { return styleBorder }
        if isSelected && isOpen { return Color.accentColor.opacity(0.75) }
        return RunbookTheme.border
    }
}

extension EffectiveStepCategory {
    fileprivate var isLocked: Bool {
        if case .cannotStartYet = self { return true }
        return false
    }
}
