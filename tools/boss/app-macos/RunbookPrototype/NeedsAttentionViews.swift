import SwiftUI

struct NeedsAttentionSidebarView: View {
    @ObservedObject var store: RunbookStore

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 6) {
                Image(systemName: "tray.full")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(RunbookTheme.muted)
                Text("Work Navigator")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(RunbookTheme.muted)
                Spacer()
                Button {
                    store.showsNeedsAttentionOverview.toggle()
                } label: {
                    Text(store.showsNeedsAttentionOverview ? "Back to Runbook" : "Board Card")
                        .font(.caption2.weight(.semibold))
                }
                .controlSize(.mini)
                .buttonStyle(.bordered)
                .help("Preview the full Needs Attention kanban card and open the runbook from there")
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 9)

            Divider()

            ScrollView {
                VStack(alignment: .leading, spacing: 14) {
                    sidebarSection(bucket: .needsAttention, icon: "bell.badge.fill", tint: RunbookTheme.ownerInk)
                    sidebarSection(bucket: .working, icon: "gearshape.2.fill", tint: RunbookTheme.agentInk)
                    sidebarSection(bucket: .done, icon: "checkmark.circle.fill", tint: RunbookTheme.checkedInk)
                }
                .padding(10)
            }
        }
        .background(RunbookTheme.surface)
        .accessibilityElement(children: .contain)
        .accessibilityLabel("Work Navigator sidebar")
    }

    @ViewBuilder
    private func sidebarSection(bucket: BoardAttentionBucket, icon: String, tint: Color) -> some View {
        let matchingRunbooks = store.runbooks.filter { store.boardBucket(for: $0.id) == bucket }
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 5) {
                Image(systemName: icon)
                    .font(.caption2.weight(.semibold))
                    .foregroundStyle(tint)
                Text(bucket.rawValue)
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(RunbookTheme.muted)
                Spacer()
                Text("\(matchingRunbooks.count + sampleSiblingCount(for: bucket))")
                    .font(.caption2.monospacedDigit())
                    .foregroundStyle(RunbookTheme.muted)
            }
            .padding(.horizontal, 4)

            ForEach(matchingRunbooks) { rb in
                RunbookNavigatorCardRow(
                    store: store,
                    runbook: rb,
                    isSelected: !store.showsNeedsAttentionOverview && store.activeRunbookID == rb.id
                )
            }

            if bucket == .needsAttention {
                staticSiblingRow(
                    icon: "arrow.triangle.pull",
                    title: "Add opt-in name annotations to diff viewer",
                    subtitle: "PR #5852 · Ready to merge",
                    tint: RunbookTheme.checkedInk
                )
            } else if bucket == .working {
                staticSiblingRow(
                    icon: "wrench.and.screwdriver",
                    title: "Tighten active-build poll backoff bounds",
                    subtitle: "Worker active · Running tests",
                    tint: RunbookTheme.agentInk
                )
            }
        }
    }

    private func sampleSiblingCount(for bucket: BoardAttentionBucket) -> Int {
        switch bucket {
        case .needsAttention, .working: 1
        case .done: 0
        }
    }

    private func staticSiblingRow(icon: String, title: String, subtitle: String, tint: Color) -> some View {
        HStack(alignment: .top, spacing: 7) {
            Image(systemName: icon)
                .font(.caption)
                .foregroundStyle(tint)
                .frame(width: 14)
                .padding(.top, 2)
            VStack(alignment: .leading, spacing: 2) {
                Text(title)
                    .font(.caption.weight(.medium))
                    .foregroundStyle(RunbookTheme.muted)
                    .lineLimit(1)
                Text(subtitle)
                    .font(.caption2)
                    .foregroundStyle(RunbookTheme.muted.opacity(0.85))
                    .lineLimit(1)
            }
            Spacer(minLength: 0)
        }
        .padding(8)
        .background(RoundedRectangle(cornerRadius: 8).fill(RunbookTheme.ground.opacity(0.55)))
        .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(RunbookTheme.border.opacity(0.6), lineWidth: 1))
    }
}

struct RunbookNavigatorCardRow: View {
    @ObservedObject var store: RunbookStore
    let runbook: RunbookDefinition
    let isSelected: Bool

    var body: some View {
        let c = store.counts(for: runbook.id)
        let doneCount = c.checked + c.markedDone
        let headline = store.nextUpHeadline(for: runbook.id)
        let activeAgentStep = runbook.steps.first {
            let cat = store.effectiveCategory(for: $0, in: runbook.id)
            return cat == .agentWorking
        }

        Button {
            store.openFromNeedsAttentionCard(runbook.id)
        } label: {
            VStack(alignment: .leading, spacing: 6) {
                HStack(alignment: .firstTextBaseline, spacing: 6) {
                    Image(systemName: "checklist")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(isSelected ? Color.accentColor : RunbookTheme.ink)
                    Text(runbook.title)
                        .font(.body.weight(isSelected ? .semibold : .medium))
                        .foregroundStyle(RunbookTheme.ink)
                        .lineLimit(2)
                        .multilineTextAlignment(.leading)
                    Spacer(minLength: 0)
                }

                HStack(spacing: 6) {
                    GeometryReader { geo in
                        let total = CGFloat(max(1, c.total))
                        let checkedW = geo.size.width * CGFloat(c.checked) / total
                        let markedW = geo.size.width * CGFloat(c.markedDone) / total
                        ZStack(alignment: .leading) {
                            Capsule().fill(RunbookTheme.surfaceSubtle)
                            HStack(spacing: 0) {
                                Rectangle().fill(RunbookTheme.checkedInk).frame(width: checkedW)
                                Rectangle().fill(RunbookTheme.claimedInk).frame(width: markedW)
                            }
                            .clipShape(Capsule())
                        }
                    }
                    .frame(height: 5)

                    Text("\(doneCount)/\(c.total)")
                        .font(.caption2.monospacedDigit().weight(.semibold))
                        .foregroundStyle(RunbookTheme.muted)
                }

                // Clear owner-vs-agent split right on the Needs Attention card
                HStack(alignment: .top, spacing: 5) {
                    let style = RunbookTheme.badgeStyle(for: headline.category)
                    Image(systemName: style.icon)
                        .font(.caption2.weight(.semibold))
                        .foregroundStyle(style.ink)
                        .padding(.top, 1)
                    Text(cardOwnerLine(headline: headline, counts: c))
                        .font(.caption)
                        .foregroundStyle(style.ink)
                        .lineLimit(2)
                        .multilineTextAlignment(.leading)
                }

                if let agentStep = activeAgentStep {
                    HStack(spacing: 5) {
                        ProgressView()
                            .controlSize(.mini)
                        Text("Agent on \(agentStep.code): \(agentStep.title)")
                            .font(.caption2)
                            .foregroundStyle(RunbookTheme.agentInk)
                            .lineLimit(1)
                    }
                }
            }
            .padding(9)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(
                RoundedRectangle(cornerRadius: 9)
                    .fill(isSelected ? RunbookTheme.surfaceElevated : RunbookTheme.ground)
            )
            .overlay(
                RoundedRectangle(cornerRadius: 9)
                    .strokeBorder(
                        isSelected ? Color.accentColor : RunbookTheme.border,
                        lineWidth: isSelected ? 1.6 : 1
                    )
            )
        }
        .buttonStyle(.plain)
        .accessibilityLabel("\(runbook.title), \(doneCount) of \(c.total) complete. \(headline.title)")
        .accessibilityHint("Opens runbook directly to the next step needing your attention")
    }

    private func cardOwnerLine(
        headline: NextUpHeadline,
        counts: (checked: Int, markedDone: Int, total: Int, waitingOnOwner: Int, approvals: Int, problems: Int, agentWorking: Int, readyForAgent: Int, cannotStart: Int)
    ) -> String {
        if counts.approvals > 0, let code = headline.stepCode {
            return "Needs your approval on \(code)"
        }
        if counts.problems > 0, let code = headline.stepCode {
            return "Check needs attention on \(code)"
        }
        if counts.waitingOnOwner > 0, let code = headline.stepCode {
            return "Your turn: \(code)"
        }
        if counts.checked + counts.markedDone == counts.total {
            return counts.markedDone > 0
                ? "Done (\(counts.checked) checked, \(counts.markedDone) marked by you)"
                : "All \(counts.total) checked"
        }
        if counts.agentWorking > 0 {
            return "Agent working · nothing waiting on you"
        }
        return "Ready for agent"
    }
}

struct NeedsAttentionBoardOverviewView: View {
    @ObservedObject var store: RunbookStore

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 18) {
                VStack(alignment: .leading, spacing: 4) {
                    Text("Review ▸ Needs Attention")
                        .font(RunbookTheme.titleFont)
                        .foregroundStyle(RunbookTheme.ink)
                    Text("How runbook tasks appear alongside pull requests in Needs Attention, and how clicking a card opens directly to the step waiting on you.")
                        .font(.callout)
                        .foregroundStyle(RunbookTheme.muted)
                }

                ForEach(store.runbooks) { rb in
                    kanbanRunbookCard(rb)
                }
            }
            .frame(maxWidth: 760, alignment: .leading)
            .padding(24)
            .frame(maxWidth: .infinity)
        }
        .background(RunbookTheme.ground)
    }

    private func kanbanRunbookCard(_ rb: RunbookDefinition) -> some View {
        let c = store.counts(for: rb.id)
        let headline = store.nextUpHeadline(for: rb.id)
        let bucket = store.boardBucket(for: rb.id)
        let badgeStyle = RunbookTheme.badgeStyle(for: headline.category)

        return VStack(alignment: .leading, spacing: 12) {
            HStack(alignment: .firstTextBaseline) {
                Label("Runbook · \(rb.project)", systemImage: "checklist")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(RunbookTheme.muted)
                Spacer()
                Text("Column: \(bucket.rawValue)")
                    .font(.caption.weight(.semibold))
                    .padding(.horizontal, 8)
                    .padding(.vertical, 2)
                    .background(Capsule().fill(RunbookTheme.surface))
                    .foregroundStyle(RunbookTheme.ink)
            }

            Text(rb.title)
                .font(.headline)
                .foregroundStyle(RunbookTheme.ink)

            HStack(spacing: 10) {
                ProgressView(value: Double(c.checked + c.markedDone), total: Double(max(1, c.total)))
                    .tint(RunbookTheme.checkedInk)
                Text("\(c.checked) checked")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(RunbookTheme.checkedInk)
                if c.markedDone > 0 {
                    Text("+ \(c.markedDone) marked by you")
                        .font(.caption.weight(.medium))
                        .foregroundStyle(RunbookTheme.claimedInk)
                }
                Text("of \(c.total)")
                    .font(.caption)
                    .foregroundStyle(RunbookTheme.muted)
            }

            HStack(alignment: .top, spacing: 8) {
                Image(systemName: badgeStyle.icon)
                    .foregroundStyle(badgeStyle.ink)
                VStack(alignment: .leading, spacing: 2) {
                    Text(headline.title)
                        .font(.body.weight(.medium))
                        .foregroundStyle(RunbookTheme.ink)
                    Text(headline.detail)
                        .font(.caption)
                        .foregroundStyle(RunbookTheme.muted)
                }
                Spacer()
            }
            .padding(10)
            .background(RoundedRectangle(cornerRadius: 8).fill(badgeStyle.wash))
            .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(badgeStyle.border, lineWidth: 1))

            HStack {
                Text(rb.sourcePath)
                    .font(RunbookTheme.monoFont)
                    .foregroundStyle(RunbookTheme.muted)
                Spacer()
                Button {
                    store.openFromNeedsAttentionCard(rb.id)
                } label: {
                    Label(
                        headline.stepCode.map { "Open Runbook at \($0)" } ?? "Open Runbook",
                        systemImage: "arrow.right.circle.fill"
                    )
                }
                .buttonStyle(.borderedProminent)
            }
        }
        .padding(16)
        .background(RoundedRectangle(cornerRadius: 12).fill(RunbookTheme.surfaceElevated))
        .overlay(RoundedRectangle(cornerRadius: 12).strokeBorder(RunbookTheme.border, lineWidth: 1.2))
    }
}

struct RunbookSummaryBannerView: View {
    @ObservedObject var store: RunbookStore

    var body: some View {
        let rb = store.activeRunbook
        let c = store.counts()
        let headline = store.nextUpHeadline()
        let style = RunbookTheme.badgeStyle(for: headline.category)
        let isWaveRunning = store.waveActiveByRunbook[rb.id] == true
        let hasEligibleAgentWork = c.readyForAgent > 0 || rb.steps.contains {
            $0.actor.canAgentRun && !store.stepState($0.id).isSatisfied && !store.stepState($0.id).isAgentBusy
        }

        VStack(alignment: .leading, spacing: 10) {
            HStack(alignment: .firstTextBaseline, spacing: 10) {
                Text(rb.title)
                    .font(RunbookTheme.titleFont)
                    .foregroundStyle(RunbookTheme.ink)
                Text(rb.project)
                    .font(.caption.weight(.medium))
                    .foregroundStyle(RunbookTheme.muted)
                    .padding(.horizontal, 8)
                    .padding(.vertical, 2)
                    .background(Capsule().fill(RunbookTheme.surface))
                Spacer()

                if let remote = rb.remoteHostSession {
                    Button {
                        store.terminal.prepareRemoteSession(remote, currentStep: store.selectedStep)
                    } label: {
                        Label(remote.buttonLabel, systemImage: "network")
                    }
                    .controlSize(.small)
                    .buttonStyle(.bordered)
                    .help("Opens your private terminal and types '\(remote.sshCommand)' at the prompt without pressing Return")
                }

                if isWaveRunning {
                    Button {
                        store.stopAgentWave()
                    } label: {
                        Label("Stop agent wave", systemImage: "stop.circle.fill")
                    }
                    .controlSize(.small)
                    .buttonStyle(.bordered)
                } else if hasEligibleAgentWork {
                    Button {
                        store.doEverythingYouCan()
                    } label: {
                        Label("Do everything you can", systemImage: "sparkles")
                    }
                    .controlSize(.small)
                    .buttonStyle(.borderedProminent)
                    .tint(RunbookTheme.agentInk)
                    .help("Let the agent run every ready automated step, pausing for your approval before changing any outside service")
                }

                Button {
                    store.checkAllSteps()
                } label: {
                    Label("Check all", systemImage: "arrow.clockwise")
                }
                .controlSize(.small)
                .buttonStyle(.bordered)
                .keyboardShortcut("r", modifiers: [.command, .shift])
                .disabled(store.checkingAllRunbooks.contains(store.activeRunbookID))
            }

            // Progress & clear separation of Checked vs Marked done vs Waiting on you vs Agent
            HStack(spacing: 12) {
                HStack(spacing: 6) {
                    Image(systemName: "checkmark.seal.fill")
                        .font(.caption)
                        .foregroundStyle(RunbookTheme.checkedInk)
                    Text("\(c.checked) checked")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(RunbookTheme.checkedInk)
                }

                if c.markedDone > 0 {
                    HStack(spacing: 4) {
                        Image(systemName: "person.crop.circle.badge.checkmark")
                            .font(.caption)
                            .foregroundStyle(RunbookTheme.claimedInk)
                        Text("\(c.markedDone) marked done (not checkable)")
                            .font(.caption.weight(.medium))
                            .foregroundStyle(RunbookTheme.claimedInk)
                    }
                }

                Text("of \(c.total) steps")
                    .font(.caption)
                    .foregroundStyle(RunbookTheme.muted)

                Divider().frame(height: 12)

                if c.waitingOnOwner > 0 {
                    Label("\(c.waitingOnOwner) waiting for you", systemImage: "person.fill")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(RunbookTheme.ownerInk)
                } else {
                    Text("0 waiting for you")
                        .font(.caption)
                        .foregroundStyle(RunbookTheme.muted)
                }

                if c.agentWorking > 0 {
                    HStack(spacing: 4) {
                        ProgressView().controlSize(.mini)
                        Text("\(c.agentWorking) agent working")
                            .font(.caption.weight(.medium))
                            .foregroundStyle(RunbookTheme.agentInk)
                    }
                }

                if c.cannotStart > 0 {
                    Text("\(c.cannotStart) waiting on earlier steps")
                        .font(.caption)
                        .foregroundStyle(RunbookTheme.muted)
                }

                Spacer()
            }

            // 1-second "What to do next" callout bar
            HStack(spacing: 10) {
                Image(systemName: style.icon)
                    .font(.body.weight(.semibold))
                    .foregroundStyle(style.ink)
                VStack(alignment: .leading, spacing: 1) {
                    Text(headline.title)
                        .font(.body.weight(.semibold))
                        .foregroundStyle(RunbookTheme.ink)
                        .lineLimit(1)
                    Text(headline.detail)
                        .font(.caption)
                        .foregroundStyle(RunbookTheme.muted)
                        .lineLimit(1)
                }
                Spacer()
                if let targetID = headline.stepID,
                   let code = headline.stepCode,
                   store.activeSession.selectedStepID != targetID {
                    Button("Go to \(code)") {
                        store.selectStep(targetID)
                    }
                    .controlSize(.small)
                    .buttonStyle(.borderedProminent)
                    .tint(style.ink)
                }
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 8)
            .background(RoundedRectangle(cornerRadius: 9).fill(style.wash))
            .overlay(RoundedRectangle(cornerRadius: 9).strokeBorder(style.border, lineWidth: 1))
        }
        .padding(.horizontal, 18)
        .padding(.vertical, 12)
        .background(RunbookTheme.surfaceElevated)
        .accessibilityElement(children: .contain)
    }
}
