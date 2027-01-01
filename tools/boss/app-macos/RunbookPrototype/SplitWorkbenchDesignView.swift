import SwiftUI

/// Design 2: Split Workbench
/// Keeps the entire step list scannable on the left (with quick outline filters for 40+ step
/// runbooks) while displaying full instructions, check evidence, and actions in a stable workbench on the right.
struct SplitWorkbenchDesignView: View {
    private enum OutlineFilter: String, CaseIterable, Identifiable {
        case all = "All"
        case needsOwner = "Needs you"
        case agents = "Agent steps"

        var id: String { rawValue }
    }

    @ObservedObject var store: RunbookStore
    @State private var filter: OutlineFilter = .all

    var body: some View {
        HStack(spacing: 0) {
            leftOutline
                .frame(width: 340)
            Divider()
            rightWorkbench
                .frame(maxWidth: .infinity, maxHeight: .infinity)
        }
        .background(RunbookTheme.ground)
    }

    private var leftOutline: some View {
        let rb = store.activeRunbook
        let c = store.counts()

        return VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 6) {
                ForEach(OutlineFilter.allCases) { mode in
                    let countText: String = {
                        switch mode {
                        case .all: "\(rb.steps.count)"
                        case .needsOwner: "\(c.waitingOnOwner)"
                        case .agents: "\(rb.steps.filter { $0.actor.canAgentRun }.count)"
                        }
                    }()
                    let active = filter == mode
                    Button {
                        filter = mode
                    } label: {
                        Text("\(mode.rawValue) (\(countText))")
                            .font(.caption.weight(active ? .semibold : .regular))
                            .padding(.horizontal, 8)
                            .padding(.vertical, 4)
                            .background(
                                Capsule()
                                    .fill(active ? Color.accentColor.opacity(0.16) : RunbookTheme.surface)
                            )
                            .foregroundStyle(active ? Color.accentColor : RunbookTheme.ink)
                    }
                    .buttonStyle(.plain)
                }
                Spacer()
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 9)

            Divider()

            ScrollViewReader { proxy in
                ScrollView {
                    VStack(alignment: .leading, spacing: 12) {
                        ForEach(rb.sections, id: \.self) { section in
                            let steps = rb.steps.filter { $0.section == section && matchesFilter($0) }
                            if !steps.isEmpty {
                                VStack(alignment: .leading, spacing: 4) {
                                    Text(section)
                                        .font(.caption.weight(.semibold))
                                        .foregroundStyle(RunbookTheme.muted)
                                        .padding(.horizontal, 6)
                                    ForEach(steps) { step in
                                        outlineRow(step)
                                            .id(step.id)
                                    }
                                }
                            }
                        }
                    }
                    .padding(10)
                }
                .task(id: store.activeRunbookID) {
                    proxy.scrollTo(store.activeSession.selectedStepID, anchor: .center)
                }
                .onChange(of: store.activeSession.selectedStepID) { _, newID in
                    withAnimation(.easeInOut(duration: 0.15)) {
                        proxy.scrollTo(newID, anchor: .center)
                    }
                }
            }
        }
        .background(RunbookTheme.surface.opacity(0.55))
    }

    private func matchesFilter(_ step: RunbookStepDefinition) -> Bool {
        switch filter {
        case .all:
            true
        case .needsOwner:
            store.effectiveCategory(for: step).needsOwnerNow
        case .agents:
            step.actor.canAgentRun
        }
    }

    private func outlineRow(_ step: RunbookStepDefinition) -> some View {
        let state = store.stepState(step.id)
        let category = store.effectiveCategory(for: step)
        let isSelected = store.activeSession.selectedStepID == step.id
        let style = RunbookTheme.badgeStyle(for: category)

        return Button {
            store.selectStep(step.id)
        } label: {
            HStack(alignment: .top, spacing: 8) {
                Group {
                    if category == .agentWorking || category == .checking {
                        ProgressView()
                            .controlSize(.mini)
                    } else {
                        Image(systemName: style.icon)
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(style.ink)
                    }
                }
                .frame(width: 16, height: 16)
                .padding(.top, 1)

                VStack(alignment: .leading, spacing: 2) {
                    HStack(spacing: 5) {
                        Text(step.code)
                            .font(RunbookTheme.monoFont.weight(.semibold))
                            .foregroundStyle(RunbookTheme.muted)
                        Text(step.title)
                            .font(.callout.weight(isSelected ? .semibold : .regular))
                            .foregroundStyle(RunbookTheme.ink)
                            .lineLimit(2)
                            .multilineTextAlignment(.leading)
                    }
                    HStack(spacing: 6) {
                        Text(outlineStatusSubtitle(step: step, category: category, state: state))
                            .help(state.eventTime.map(RunbookTimeText.exact) ?? "")
                            .font(.caption2.weight(category.needsOwnerNow ? .semibold : .regular))
                            .foregroundStyle(category.needsOwnerNow ? style.ink : RunbookTheme.muted)
                            .lineLimit(1)
                        if !step.checkSpec.isAutomatic {
                            Text("· Not checkable")
                                .font(.caption2)
                                .foregroundStyle(RunbookTheme.claimedInk)
                        }
                    }
                }
                Spacer(minLength: 0)
            }
            .padding(.horizontal, 9)
            .padding(.vertical, 7)
            .background(
                RoundedRectangle(cornerRadius: 8)
                    .fill(isSelected ? RunbookTheme.surfaceElevated : Color.clear)
            )
            .overlay(
                RoundedRectangle(cornerRadius: 8)
                    .strokeBorder(
                        isSelected ? Color.accentColor : (category.needsOwnerNow ? style.border : Color.clear),
                        lineWidth: isSelected ? 1.5 : 1
                    )
            )
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel("\(step.code), \(step.title), \(outlineStatusSubtitle(step: step, category: category, state: state))")
    }

    private func outlineStatusSubtitle(step: RunbookStepDefinition, category: EffectiveStepCategory, state: StepRunState) -> String {
        switch state {
        case .checked(let at, let trigger, _, _):
            return RunbookTimeText.checked(at, trigger)
        case .markedDoneByOwner:
            return "Marked done by you (not checked)"
        case .needsApproval:
            return "Needs your approval"
        case .regressed:
            return "Was true · No longer passes"
        case .checkFailed:
            return "Check failed"
        case .agentStuck:
            return "Agent got stuck · Needs you"
        case .agentPreparing:
            return "Agent preparing…"
        case .agentWorking(_, _, let awaitingCheck):
            return awaitingCheck ? "Agent done · Checking…" : "Agent working…"
        case .checking(let reason):
            return reason
        case .pending:
            switch category {
            case .waitingForOwner:
                return "Your turn (\(step.actor.shortLabel))"
            case .readyForAgent:
                return "Ready for agent"
            case .cannotStartYet(let codes):
                return "Waiting for \(codes.joined(separator: ", "))"
            default:
                return category.shortPlainLabel
            }
        }
    }

    private var rightWorkbench: some View {
        let step = store.selectedStep
        let state = store.stepState(step.id)
        let category = store.effectiveCategory(for: step)
        let stepIndex = (store.activeRunbook.steps.firstIndex(where: { $0.id == step.id }) ?? 0) + 1
        let total = store.activeRunbook.steps.count

        return ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                VStack(alignment: .leading, spacing: 8) {
                    HStack {
                        Text("\(step.section) · Step \(stepIndex) of \(total)")
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(RunbookTheme.muted)
                        Spacer()
                        HStack(spacing: 6) {
                            Button {
                                store.stepSelectionByOffset(-1)
                            } label: {
                                Image(systemName: "chevron.up")
                            }
                            .controlSize(.small)
                            .buttonStyle(.bordered)
                            .disabled(stepIndex <= 1)
                            .accessibilityLabel("Previous step")

                            Button {
                                store.stepSelectionByOffset(1)
                            } label: {
                                Image(systemName: "chevron.down")
                            }
                            .controlSize(.small)
                            .buttonStyle(.bordered)
                            .disabled(stepIndex >= total)
                            .accessibilityLabel("Next step")
                        }
                    }

                    HStack(alignment: .firstTextBaseline, spacing: 10) {
                        Text(step.code)
                            .font(.system(.title3, design: .monospaced).weight(.bold))
                            .foregroundStyle(RunbookTheme.muted)
                        Text(step.title)
                            .font(.title3.weight(.semibold))
                            .foregroundStyle(RunbookTheme.ink)
                        Spacer()
                        StepStatusBadge(category: category, state: state)
                    }

                    HStack(spacing: 10) {
                        Label(step.actor.shortLabel, systemImage: step.actor.canAgentRun ? "sparkles" : "person")
                            .font(.caption.weight(.medium))
                            .foregroundStyle(RunbookTheme.muted)

                        if !step.prerequisiteIDs.isEmpty {
                            let codes = step.prerequisiteIDs.map { id in
                                store.activeRunbook.steps.first(where: { $0.id == id })?.code ?? id.uppercased()
                            }
                            Text("After \(codes.joined(separator: ", "))")
                                .font(.caption)
                                .foregroundStyle(RunbookTheme.muted)
                        }
                    }
                }
                .padding(16)
                .background(RoundedRectangle(cornerRadius: 11).fill(RunbookTheme.surfaceElevated))
                .overlay(RoundedRectangle(cornerRadius: 11).strokeBorder(RunbookTheme.border, lineWidth: 1))

                FullStepDetailBodyView(store: store, step: step)
                    .padding(16)
                    .background(RoundedRectangle(cornerRadius: 11).fill(RunbookTheme.surfaceElevated))
                    .overlay(RoundedRectangle(cornerRadius: 11).strokeBorder(RunbookTheme.border, lineWidth: 1))
            }
            .frame(maxWidth: 820, alignment: .leading)
            .padding(22)
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }
}
