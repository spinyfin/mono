import AppKit
import Foundation
import SwiftUI

enum SimulatedCheckOutcome: Sendable {
    case pass
    case failWithSampleReason
}

enum BoardAttentionBucket: String, Equatable, Sendable {
    case needsAttention = "Needs Attention"
    case working = "Working"
    case done = "Done"
}

struct NextUpHeadline: Equatable, Sendable {
    let stepID: String?
    let stepCode: String?
    let title: String
    let detail: String
    let category: EffectiveStepCategory
}

@MainActor
final class RunbookStore: ObservableObject {
    let runbooks: [RunbookDefinition] = [
        TestFlightFixture.definition,
        CIWorkerFixture.definition
    ]

    let persistence: RunbookPersistence
    let delayScale: Double
    let autoAdvanceInitialAgent: Bool
    let terminal: RunbookTerminalController

    @Published var design: RunbookDesign {
        didSet { persist() }
    }
    @Published var appearance: PrototypeAppearance {
        didSet { persist() }
    }
    @Published var activeRunbookID: String {
        didSet { persist() }
    }
    @Published var showsSidebar: Bool {
        didSet { persist() }
    }
    @Published var showsNeedsAttentionOverview: Bool {
        didSet { persist() }
    }
    @Published private(set) var sessionsByRunbook: [String: PersistedRunbookSession]
    @Published private(set) var waveActiveByRunbook: [String: Bool] = [:]
    @Published var copiedToast: String?

    private var activeTasks: [String: Task<Void, Never>] = [:]
    private var toastTask: Task<Void, Never>?
    private var suppressPersistence = false

    init(
        persistence: RunbookPersistence = RunbookPersistence(backend: .inMemory),
        delayScale: Double = 1.0,
        autoAdvanceInitialAgent: Bool = true,
        liveTerminalEnabled: Bool = false
    ) {
        self.persistence = persistence
        self.delayScale = delayScale
        self.autoAdvanceInitialAgent = autoAdvanceInitialAgent
        self.terminal = RunbookTerminalController(liveSurfaceEnabled: liveTerminalEnabled)

        if let loaded = persistence.load() {
            self.design = loaded.design
            self.appearance = loaded.appearance
            self.activeRunbookID = loaded.activeRunbookID
            self.showsSidebar = loaded.showsSidebar
            self.showsNeedsAttentionOverview = loaded.showsNeedsAttentionOverview
            self.terminal.isOpen = loaded.terminalOpen
            self.terminal.placementOverride = loaded.terminalPlacementOverride
            self.terminal.autoCheckOnCommandFinish = loaded.terminalAutoCheckOnFinish
            var merged = Self.defaultSessions()
            for (key, value) in loaded.sessionsByRunbook {
                merged[key] = value
            }
            self.sessionsByRunbook = merged
        } else {
            self.design = .inPlace
            self.appearance = .light
            self.activeRunbookID = TestFlightFixture.runbookID
            self.showsSidebar = true
            self.showsNeedsAttentionOverview = false
            self.sessionsByRunbook = Self.defaultSessions()
        }

        self.terminal.onSettingsChanged = { [weak self] in
            self?.persist()
        }
        self.terminal.onActiveStepLookup = { [weak self] in
            self?.selectedStep ?? TestFlightFixture.definition.steps[0]
        }
        self.terminal.onAutoCheckStepRequested = { [weak self] stepID in
            self?.runCheckAfterTerminalCommand(stepID: stepID)
        }

        if autoAdvanceInitialAgent && delayScale > 0 {
            scheduleBackgroundAgentDemoIfNeeded(for: activeRunbookID)
        }
    }

    private static func defaultSessions() -> [String: PersistedRunbookSession] {
        [
            TestFlightFixture.runbookID: TestFlightFixture.initialSession(for: .halfDone),
            CIWorkerFixture.runbookID: CIWorkerFixture.initialSession(for: .halfDone)
        ]
    }

    var activeRunbook: RunbookDefinition {
        runbook(id: activeRunbookID)
    }

    var activeSession: PersistedRunbookSession {
        session(for: activeRunbookID)
    }

    func runbook(id: String) -> RunbookDefinition {
        runbooks.first(where: { $0.id == id }) ?? TestFlightFixture.definition
    }

    func session(for runbookID: String) -> PersistedRunbookSession {
        sessionsByRunbook[runbookID] ?? TestFlightFixture.initialSession(for: .halfDone)
    }

    var selectedStep: RunbookStepDefinition {
        let current = activeRunbook
        let id = activeSession.selectedStepID
        return current.steps.first(where: { $0.id == id }) ?? current.steps[0]
    }

    func stepState(_ stepID: String, in runbookID: String? = nil) -> StepRunState {
        let targetID = runbookID ?? activeRunbookID
        return session(for: targetID).stepStates[stepID] ?? .pending(note: nil)
    }

    func effectiveCategory(for step: RunbookStepDefinition, in runbookID: String? = nil) -> EffectiveStepCategory {
        let targetID = runbookID ?? activeRunbookID
        let def = runbook(id: targetID)
        let state = stepState(step.id, in: targetID)

        switch state {
        case .checked:
            return .checkedAndTrue
        case .markedDoneByOwner:
            return .markedDoneNotChecked
        case .needsApproval:
            return .needsApproval
        case .regressed:
            return .wasTrueNowFailing
        case .checkFailed, .agentStuck:
            return .failedOrStuck
        case .checking:
            return .checking
        case .agentPreparing, .agentWorking:
            return .agentWorking
        case .pending:
            let unmetCodes: [String] = step.prerequisiteIDs.compactMap { prereqID in
                let prereqState = stepState(prereqID, in: targetID)
                guard !prereqState.isSatisfied else { return nil }
                return def.steps.first(where: { $0.id == prereqID })?.code ?? prereqID.uppercased()
            }
            if !unmetCodes.isEmpty {
                return .cannotStartYet(waitingOnCodes: unmetCodes)
            }
            return step.actor.canOwnerDo ? .waitingForOwner : .readyForAgent
        }
    }

    func counts(for runbookID: String? = nil) -> (
        checked: Int,
        markedDone: Int,
        total: Int,
        waitingOnOwner: Int,
        approvals: Int,
        problems: Int,
        agentWorking: Int,
        readyForAgent: Int,
        cannotStart: Int
    ) {
        let targetID = runbookID ?? activeRunbookID
        let def = runbook(id: targetID)
        var checked = 0
        var markedDone = 0
        var waitingOnOwner = 0
        var approvals = 0
        var problems = 0
        var agentWorking = 0
        var readyForAgent = 0
        var cannotStart = 0

        for step in def.steps {
            switch effectiveCategory(for: step, in: targetID) {
            case .checkedAndTrue:
                checked += 1
            case .markedDoneNotChecked:
                markedDone += 1
            case .needsApproval:
                approvals += 1
                waitingOnOwner += 1
            case .wasTrueNowFailing, .failedOrStuck:
                problems += 1
                waitingOnOwner += 1
            case .waitingForOwner:
                waitingOnOwner += 1
            case .readyForAgent:
                readyForAgent += 1
            case .agentWorking, .checking:
                agentWorking += 1
            case .cannotStartYet:
                cannotStart += 1
            }
        }
        return (checked, markedDone, def.steps.count, waitingOnOwner, approvals, problems, agentWorking, readyForAgent, cannotStart)
    }

    func nextUpHeadline(for runbookID: String? = nil) -> NextUpHeadline {
        let targetID = runbookID ?? activeRunbookID
        let def = runbook(id: targetID)

        if let approvalStep = def.steps.first(where: { effectiveCategory(for: $0, in: targetID) == .needsApproval }) {
            return NextUpHeadline(
                stepID: approvalStep.id,
                stepCode: approvalStep.code,
                title: "Approve or postpone \(approvalStep.code): \(approvalStep.title)",
                detail: "An agent prepared a change to an outside service and paused for your decision.",
                category: .needsApproval
            )
        }
        if let regressedStep = def.steps.first(where: { effectiveCategory(for: $0, in: targetID) == .wasTrueNowFailing }) {
            return NextUpHeadline(
                stepID: regressedStep.id,
                stepCode: regressedStep.code,
                title: "Earlier step \(regressedStep.code) is no longer true: \(regressedStep.title)",
                detail: "This step passed an earlier check, then failed when checked again.",
                category: .wasTrueNowFailing
            )
        }
        if let failedStep = def.steps.first(where: { effectiveCategory(for: $0, in: targetID) == .failedOrStuck }) {
            let stuck: Bool = {
                if case .agentStuck = stepState(failedStep.id, in: targetID) { return true }
                return false
            }()
            return NextUpHeadline(
                stepID: failedStep.id,
                stepCode: failedStep.code,
                title: stuck
                    ? "Finish \(failedStep.code) where the agent got stuck: \(failedStep.title)"
                    : "Fix failed check on \(failedStep.code): \(failedStep.title)",
                detail: stuck
                    ? "The agent saved what it finished and handed back what is left for you."
                    : "See the exact failure reason below, fix it, and check again.",
                category: .failedOrStuck
            )
        }
        if let ownerStep = def.steps.first(where: { effectiveCategory(for: $0, in: targetID) == .waitingForOwner }) {
            return NextUpHeadline(
                stepID: ownerStep.id,
                stepCode: ownerStep.code,
                title: "Next for you — \(ownerStep.code): \(ownerStep.title)",
                detail: ownerStep.checkSpec.isAutomatic
                    ? "Complete this step; its check ticks it automatically as soon as it passes."
                    : "This step cannot be checked automatically — mark it done once you confirm it.",
                category: .waitingForOwner
            )
        }
        if let agentReady = def.steps.first(where: { effectiveCategory(for: $0, in: targetID) == .readyForAgent }) {
            return NextUpHeadline(
                stepID: agentReady.id,
                stepCode: agentReady.code,
                title: "Ready for agent — \(agentReady.code): \(agentReady.title)",
                detail: "Click \"Do this for me\" (or \"Do everything you can\") to let an agent handle it.",
                category: .readyForAgent
            )
        }
        if let busyStep = def.steps.first(where: {
            let cat = effectiveCategory(for: $0, in: targetID)
            return cat == .agentWorking || cat == .checking
        }) {
            return NextUpHeadline(
                stepID: busyStep.id,
                stepCode: busyStep.code,
                title: "Nothing waiting on you right now",
                detail: "Working on \(busyStep.code): \(busyStep.title).",
                category: .agentWorking
            )
        }
        let summary = counts(for: targetID)
        let breakdown = summary.markedDone > 0
            ? "\(summary.checked) checked automatically · \(summary.markedDone) marked done by you"
            : "All \(summary.checked) steps checked automatically"
        return NextUpHeadline(
            stepID: nil,
            stepCode: nil,
            title: "All \(summary.total) steps complete",
            detail: breakdown,
            category: .checkedAndTrue
        )
    }

    func boardBucket(for runbookID: String) -> BoardAttentionBucket {
        let c = counts(for: runbookID)
        if c.checked + c.markedDone == c.total {
            return .done
        }
        if c.waitingOnOwner > 0 {
            return .needsAttention
        }
        if c.agentWorking > 0 {
            return .working
        }
        return .needsAttention
    }

    func selectDesign(_ newDesign: RunbookDesign) {
        design = newDesign
    }

    func selectRunbook(_ runbookID: String, openToNextAction: Bool = false) {
        activeRunbookID = runbookID
        showsNeedsAttentionOverview = false
        if openToNextAction, let stepID = nextUpHeadline(for: runbookID).stepID {
            selectStep(stepID, in: runbookID)
        }
    }

    func openFromNeedsAttentionCard(_ runbookID: String) {
        activeRunbookID = runbookID
        showsNeedsAttentionOverview = false
        if let stepID = nextUpHeadline(for: runbookID).stepID {
            selectStep(stepID, in: runbookID)
        }
    }

    func selectStep(_ stepID: String, in runbookID: String? = nil) {
        let targetID = runbookID ?? activeRunbookID
        updateSession(for: targetID) { session in
            session.selectedStepID = stepID
        }
    }

    func stepSelectionByOffset(_ delta: Int) {
        let steps = activeRunbook.steps
        guard let currentIndex = steps.firstIndex(where: { $0.id == activeSession.selectedStepID }) else { return }
        let nextIndex = max(0, min(steps.count - 1, currentIndex + delta))
        selectStep(steps[nextIndex].id)
    }

    func selectSituation(_ situation: RunbookSituation, for runbookID: String? = nil) {
        let targetID = runbookID ?? activeRunbookID
        cancelTasks(for: targetID)
        waveActiveByRunbook[targetID] = false

        let fresh: PersistedRunbookSession
        if targetID == CIWorkerFixture.runbookID {
            fresh = CIWorkerFixture.initialSession(for: situation)
        } else {
            fresh = TestFlightFixture.initialSession(for: situation)
        }
        sessionsByRunbook[targetID] = fresh
        persist()

        if situation == .justOpened {
            runOpeningChecks(for: targetID)
        } else if situation == .halfDone && autoAdvanceInitialAgent && delayScale > 0 {
            scheduleBackgroundAgentDemoIfNeeded(for: targetID)
        }
    }

    func resetAllToFreshDefaults() {
        for rb in runbooks {
            cancelTasks(for: rb.id)
            waveActiveByRunbook[rb.id] = false
        }
        suppressPersistence = true
        design = .inPlace
        appearance = .light
        activeRunbookID = TestFlightFixture.runbookID
        showsSidebar = true
        showsNeedsAttentionOverview = false
        terminal.isOpen = false
        terminal.placementOverride = nil
        terminal.autoCheckOnCommandFinish = true
        terminal.stagedNotice = nil
        terminal.selectionPreview = nil
        sessionsByRunbook = Self.defaultSessions()
        suppressPersistence = false
        persistence.reset()
        persist()
    }

    func resetCurrentSituation() {
        selectSituation(activeSession.situation, for: activeRunbookID)
    }

    func toggleEvidenceExpanded(for stepID: String) {
        updateSession(for: activeRunbookID) { session in
            if let idx = session.expandedEvidenceStepIDs.firstIndex(of: stepID) {
                session.expandedEvidenceStepIDs.remove(at: idx)
            } else {
                session.expandedEvidenceStepIDs.append(stepID)
            }
        }
    }

    func isEvidenceExpanded(for stepID: String) -> Bool {
        activeSession.expandedEvidenceStepIDs.contains(stepID)
    }

    func copyToPasteboard(_ text: String, label: String) {
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(text, forType: .string)
        copiedToast = "Copied \(label)"
        toastTask?.cancel()
        guard delayScale > 0 else { return }
        toastTask = Task {
            try? await Task.sleep(for: .milliseconds(1_600))
            if !Task.isCancelled {
                copiedToast = nil
            }
        }
    }

    // MARK: - Checks & Uncheckable Steps

    func runOpeningChecks(for runbookID: String) {
        let def = runbook(id: runbookID)
        let alreadyTrue = runbookID == CIWorkerFixture.runbookID
            ? CIWorkerFixture.alreadyTrueOnOpenStepIDs
            : TestFlightFixture.alreadyTrueOnOpenStepIDs

        for step in def.steps where step.checkSpec.isAutomatic && alreadyTrue.contains(step.id) {
            updateStepState(step.id, in: runbookID, to: .checking(reason: "Checking on open…"))
        }

        let key = "\(runbookID):opening"
        activeTasks[key]?.cancel()
        activeTasks[key] = Task {
            for (offset, step) in def.steps.enumerated() where step.checkSpec.isAutomatic && alreadyTrue.contains(step.id) {
                await sleepSeconds(0.55 + Double(offset) * 0.25)
                guard !Task.isCancelled else { return }
                if case .automatic(let source, _, let passingObservation, _) = step.checkSpec {
                    updateStepState(
                        step.id,
                        in: runbookID,
                        to: .checked(
                            whenLabel: "Checked on open · just now",
                            exactTime: Self.currentClockLabel(),
                            observed: passingObservation,
                            source: source
                        )
                    )
                }
            }
            if let nextID = nextUpHeadline(for: runbookID).stepID {
                selectStep(nextID, in: runbookID)
            }
        }
    }

    func runCheck(stepID: String, outcome: SimulatedCheckOutcome = .pass, in runbookID: String? = nil) {
        let targetID = runbookID ?? activeRunbookID
        let def = runbook(id: targetID)
        guard let step = def.steps.first(where: { $0.id == stepID }),
              case .automatic(let source, _, let passingObservation, let sampleFailureReason) = step.checkSpec else {
            return
        }

        let previous = stepState(stepID, in: targetID)
        let previousVerifiedWhen: String? = {
            switch previous {
            case .checked(let whenLabel, _, _, _):
                return whenLabel
            case .regressed(let wasTrueWhen, _, _, _, _):
                return wasTrueWhen
            default:
                return nil
            }
        }()

        updateStepState(stepID, in: targetID, to: .checking(reason: "Checking…"))
        let key = "\(targetID):check:\(stepID)"
        activeTasks[key]?.cancel()
        activeTasks[key] = Task {
            await sleepSeconds(0.75)
            guard !Task.isCancelled else { return }
            switch outcome {
            case .pass:
                updateStepState(
                    stepID,
                    in: targetID,
                    to: .checked(
                        whenLabel: "Checked just now",
                        exactTime: Self.currentClockLabel(),
                        observed: passingObservation,
                        source: source
                    )
                )
            case .failWithSampleReason:
                if let wasTrue = previousVerifiedWhen {
                    updateStepState(
                        stepID,
                        in: targetID,
                        to: .regressed(
                            wasTrueWhen: wasTrue,
                            failedWhen: "Failed just now",
                            exactTime: Self.currentClockLabel(),
                            reason: sampleFailureReason,
                            source: source
                        )
                    )
                } else {
                    updateStepState(
                        stepID,
                        in: targetID,
                        to: .checkFailed(
                            whenLabel: "Failed just now",
                            exactTime: Self.currentClockLabel(),
                            reason: sampleFailureReason,
                            source: source
                        )
                    )
                }
                updateSession(for: targetID) { session in
                    if !session.expandedEvidenceStepIDs.contains(stepID) {
                        session.expandedEvidenceStepIDs.append(stepID)
                    }
                }
            }
        }
    }

    func simulateCompletedElsewhere(stepID: String) {
        let targetID = activeRunbookID
        let def = runbook(id: targetID)
        guard let step = def.steps.first(where: { $0.id == stepID }),
              case .automatic(let source, _, let passingObservation, _) = step.checkSpec else {
            return
        }

        updateStepState(stepID, in: targetID, to: .checking(reason: "Detected external change — checking…"))
        let key = "\(targetID):elsewhere:\(stepID)"
        activeTasks[key]?.cancel()
        activeTasks[key] = Task {
            await sleepSeconds(0.85)
            guard !Task.isCancelled else { return }
            updateStepState(
                stepID,
                in: targetID,
                to: .checked(
                    whenLabel: "Checked automatically · just now",
                    exactTime: Self.currentClockLabel(),
                    observed: passingObservation,
                    source: source
                )
            )
            if waveActiveByRunbook[targetID] == true {
                continueWaveIfNeeded(in: targetID)
            }
        }
    }

    /// Runs automatically when a command in the owner's terminal finishes,
    /// ticking the step without another click when its check passes.
    func runCheckAfterTerminalCommand(stepID: String) {
        let targetID = activeRunbookID
        let def = runbook(id: targetID)
        guard let step = def.steps.first(where: { $0.id == stepID }),
              case .automatic(let source, _, let passingObservation, _) = step.checkSpec else {
            return
        }
        guard !stepState(stepID, in: targetID).isCheckedTruth else { return }

        updateStepState(stepID, in: targetID, to: .checking(reason: "Command finished — checking…"))
        let key = "\(targetID):termcheck:\(stepID)"
        activeTasks[key]?.cancel()
        activeTasks[key] = Task {
            await sleepSeconds(0.55)
            guard !Task.isCancelled else { return }
            updateStepState(
                stepID,
                in: targetID,
                to: .checked(
                    whenLabel: "Checked after command · just now",
                    exactTime: Self.currentClockLabel(),
                    observed: passingObservation,
                    source: source
                )
            )
        }
    }

    func checkAllSteps() {
        let targetID = activeRunbookID
        let def = runbook(id: targetID)
        let key = "\(targetID):checkAll"
        activeTasks[key]?.cancel()
        activeTasks[key] = Task {
            for step in def.steps where step.checkSpec.isAutomatic {
                let current = stepState(step.id, in: targetID)
                if current.isAgentBusy { continue }
                if case .needsApproval = current { continue }
                updateStepState(step.id, in: targetID, to: .checking(reason: "Checking…"))
                await sleepSeconds(0.18)
                guard !Task.isCancelled else { return }
                // Preserve pending/failed/regressed truth while updating timestamps.
                if case .automatic(let source, _, let passingObservation, _) = step.checkSpec {
                    switch current {
                    case .checked:
                        updateStepState(
                            step.id,
                            in: targetID,
                            to: .checked(
                                whenLabel: "Checked just now",
                                exactTime: Self.currentClockLabel(),
                                observed: passingObservation,
                                source: source
                            )
                        )
                    case .regressed(let wasTrueWhen, _, _, let reason, let src):
                        updateStepState(
                            step.id,
                            in: targetID,
                            to: .regressed(
                                wasTrueWhen: wasTrueWhen,
                                failedWhen: "Still failing · checked just now",
                                exactTime: Self.currentClockLabel(),
                                reason: reason,
                                source: src
                            )
                        )
                    case .checkFailed(_, _, let reason, let src):
                        updateStepState(
                            step.id,
                            in: targetID,
                            to: .checkFailed(
                                whenLabel: "Still failing · checked just now",
                                exactTime: Self.currentClockLabel(),
                                reason: reason,
                                source: src
                            )
                        )
                    default:
                        updateStepState(step.id, in: targetID, to: .pending(note: "Checked just now — not set up yet."))
                    }
                }
            }
        }
    }

    func markUncheckableStepDone(stepID: String) {
        let def = activeRunbook
        guard let step = def.steps.first(where: { $0.id == stepID }),
              !step.checkSpec.isAutomatic else {
            return
        }
        updateStepState(
            stepID,
            in: activeRunbookID,
            to: .markedDoneByOwner(whenLabel: "Marked done just now", exactTime: Self.currentClockLabel())
        )
    }

    func undoUncheckableStep(stepID: String) {
        let def = activeRunbook
        guard let step = def.steps.first(where: { $0.id == stepID }),
              !step.checkSpec.isAutomatic else {
            return
        }
        updateStepState(stepID, in: activeRunbookID, to: .pending(note: nil))
    }

    // MARK: - Agent Execution & Approvals

    func startAgentOnStep(_ stepID: String, simulateStuck: Bool = false, in runbookID: String? = nil) {
        let targetID = runbookID ?? activeRunbookID
        let def = runbook(id: targetID)
        guard let step = def.steps.first(where: { $0.id == stepID }),
              let agentSpec = step.agentSpec else {
            return
        }

        selectStep(stepID, in: targetID)
        updateStepState(stepID, in: targetID, to: .agentPreparing(detail: agentSpec.prepDescription))

        let key = "\(targetID):agent:\(stepID)"
        activeTasks[key]?.cancel()
        activeTasks[key] = Task {
            await sleepSeconds(0.7)
            guard !Task.isCancelled else { return }
            if let proposal = agentSpec.approvalIfExternal, !simulateStuck {
                updateStepState(
                    stepID,
                    in: targetID,
                    to: .needsApproval(proposal: proposal, preparedWhen: "Prepared just now")
                )
                return
            }
            await runAgentStagesAndVerify(step: step, agentSpec: agentSpec, simulateStuck: simulateStuck, in: targetID)
        }
    }

    func approveStepAction(_ stepID: String, in runbookID: String? = nil) {
        let targetID = runbookID ?? activeRunbookID
        let def = runbook(id: targetID)
        guard let step = def.steps.first(where: { $0.id == stepID }),
              let agentSpec = step.agentSpec else {
            return
        }

        let key = "\(targetID):agent:\(stepID)"
        activeTasks[key]?.cancel()
        activeTasks[key] = Task {
            await runAgentStagesAndVerify(step: step, agentSpec: agentSpec, simulateStuck: false, in: targetID)
            if waveActiveByRunbook[targetID] == true {
                continueWaveIfNeeded(in: targetID)
            }
        }
    }

    func deferStepApproval(_ stepID: String, in runbookID: String? = nil) {
        let targetID = runbookID ?? activeRunbookID
        activeTasks["\(targetID):agent:\(stepID)"]?.cancel()
        updateStepState(
            stepID,
            in: targetID,
            to: .pending(note: "Postponed — nothing was changed on the outside service.")
        )
    }

    func doEverythingYouCan(in runbookID: String? = nil) {
        let targetID = runbookID ?? activeRunbookID
        waveActiveByRunbook[targetID] = true
        continueWaveIfNeeded(in: targetID)
    }

    func stopAgentWave(in runbookID: String? = nil) {
        let targetID = runbookID ?? activeRunbookID
        waveActiveByRunbook[targetID] = false
        for (key, task) in activeTasks where key.hasPrefix("\(targetID):agent:") || key.hasPrefix("\(targetID):wave") {
            task.cancel()
        }
        let def = runbook(id: targetID)
        for step in def.steps where stepState(step.id, in: targetID).isAgentBusy {
            updateStepState(step.id, in: targetID, to: .pending(note: "Stopped by you."))
        }
    }

    private func continueWaveIfNeeded(in runbookID: String) {
        guard waveActiveByRunbook[runbookID] == true else { return }
        let def = runbook(id: runbookID)

        var launchedAny = false
        for step in def.steps {
            guard let agentSpec = step.agentSpec else { continue }
            let state = stepState(step.id, in: runbookID)
            guard case .pending = state else { continue }

            let prereqsDone = step.prerequisiteIDs.allSatisfy { stepState($0, in: runbookID).isSatisfied }
            guard prereqsDone else { continue }

            // In "Do everything you can", run pure agent steps and "either" steps an agent can do,
            // pausing at approval gates for external changes without crossing them.
            launchedAny = true
            let key = "\(runbookID):agent:\(step.id)"
            updateStepState(step.id, in: runbookID, to: .agentPreparing(detail: agentSpec.prepDescription))
            activeTasks[key]?.cancel()
            activeTasks[key] = Task {
                await sleepSeconds(0.55)
                guard !Task.isCancelled else { return }
                if let proposal = agentSpec.approvalIfExternal {
                    updateStepState(
                        step.id,
                        in: runbookID,
                        to: .needsApproval(proposal: proposal, preparedWhen: "Prepared just now")
                    )
                    selectStep(step.id, in: runbookID)
                    return
                }
                await runAgentStagesAndVerify(step: step, agentSpec: agentSpec, simulateStuck: false, in: runbookID)
                continueWaveIfNeeded(in: runbookID)
            }
            // Launch one wave step at a time on sequential chains so progress reads clearly.
            break
        }

        if !launchedAny {
            let anyStillBusy = def.steps.contains { stepState($0.id, in: runbookID).isAgentBusy }
            let anyAwaitingApproval = def.steps.contains {
                if case .needsApproval = stepState($0.id, in: runbookID) { return true }
                return false
            }
            if !anyStillBusy && !anyAwaitingApproval {
                waveActiveByRunbook[runbookID] = false
            }
        }
    }

    private func runAgentStagesAndVerify(
        step: RunbookStepDefinition,
        agentSpec: AgentActionSpec,
        simulateStuck: Bool,
        in runbookID: String
    ) async {
        let stages = agentSpec.progressStages
        for (index, stage) in stages.enumerated() {
            let fraction = Double(index + 1) / Double(max(1, stages.count + 1))
            updateStepState(
                step.id,
                in: runbookID,
                to: .agentWorking(stageText: stage, fraction: fraction, finishedActionAwaitingCheck: false)
            )
            await sleepSeconds(0.65)
            guard !Task.isCancelled else { return }

            if simulateStuck && index == max(0, stages.count - 2) {
                updateStepState(
                    step.id,
                    in: runbookID,
                    to: .agentStuck(
                        whenLabel: "Handed back just now",
                        doneSoFar: agentSpec.stuckSampleDoneSoFar,
                        whatIsLeft: agentSpec.stuckSampleWhatIsLeft
                    )
                )
                waveActiveByRunbook[runbookID] = false
                return
            }
        }

        // Distinct beat showing that an agent finishing its action is NOT yet "Checked" until the check passes!
        updateStepState(
            step.id,
            in: runbookID,
            to: .agentWorking(
                stageText: "Agent finished action — running check to confirm…",
                fraction: 0.94,
                finishedActionAwaitingCheck: true
            )
        )
        await sleepSeconds(0.55)
        guard !Task.isCancelled else { return }

        if case .automatic(let source, _, let passingObservation, _) = step.checkSpec {
            updateStepState(
                step.id,
                in: runbookID,
                to: .checked(
                    whenLabel: "Checked just now",
                    exactTime: Self.currentClockLabel(),
                    observed: passingObservation,
                    source: source
                )
            )
        }
    }

    private func scheduleBackgroundAgentDemoIfNeeded(for runbookID: String) {
        let def = runbook(id: runbookID)
        for step in def.steps {
            if case .agentWorking(_, _, false) = stepState(step.id, in: runbookID),
               let agentSpec = step.agentSpec {
                let key = "\(runbookID):agent:\(step.id)"
                activeTasks[key]?.cancel()
                activeTasks[key] = Task {
                    await sleepSeconds(4.5)
                    guard !Task.isCancelled else { return }
                    await runAgentStagesAndVerify(step: step, agentSpec: agentSpec, simulateStuck: false, in: runbookID)
                }
            }
        }
    }

    // MARK: - Questions

    func questions(for stepID: String) -> [QuestionExchange] {
        activeSession.questionsByStep[stepID] ?? []
    }

    func askQuestion(on stepID: String, question: String, selectedTerminalExcerpt: String? = nil) {
        let trimmed = question.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        let targetID = activeRunbookID
        let def = runbook(id: targetID)
        guard let step = def.steps.first(where: { $0.id == stepID }) else { return }

        let cleanExcerpt = selectedTerminalExcerpt?.trimmingCharacters(in: .whitespacesAndNewlines)
        let nonEmptyExcerpt = (cleanExcerpt?.isEmpty == false) ? cleanExcerpt : nil
        let answer = Self.sampleAnswer(
            for: trimmed,
            excerpt: nonEmptyExcerpt,
            step: step,
            state: stepState(stepID, in: targetID)
        )
        let exchange = QuestionExchange(
            question: trimmed,
            selectedTerminalExcerpt: nonEmptyExcerpt,
            answer: answer,
            askedWhen: "Answered just now"
        )
        updateSession(for: targetID) { session in
            session.questionsByStep[stepID, default: []].append(exchange)
        }
    }

    private static func sampleAnswer(
        for question: String,
        excerpt: String?,
        step: RunbookStepDefinition,
        state: StepRunState
    ) -> String {
        if let excerpt {
            let lineCount = excerpt.split(whereSeparator: \.isNewline).count
            return "Sample Coordinator answer for \(step.code) (received only the \(lineCount)-line excerpt you approved): Looking at that selected output in the context of \"\(step.title)\", check the highlighted command inputs and run Check now once the command exits 0."
        }
        let lowered = question.lowercased()
        if let exact = step.sampleQuestions.first(where: { $0.question.lowercased() == lowered }) {
            return exact.answer
        }
        if let partial = step.sampleQuestions.first(where: {
            let words = $0.question.lowercased().split(separator: " ").filter { $0.count > 4 }
            return words.contains(where: { lowered.contains($0) })
        }) {
            return partial.answer
        }
        switch step.checkSpec {
        case .automatic(let source, let whatItChecks, _, _):
            let statusNote: String = {
                switch state {
                case .checked(let whenLabel, _, let observed, _):
                    return "Currently passing (\(whenLabel.lowercased())): \(observed)"
                case .checkFailed(_, _, let reason, _), .regressed(_, _, _, let reason, _):
                    return "Current check failure: \(reason)"
                default:
                    return "This step checks itself using \(source)."
                }
            }()
            return "Sample Coordinator answer for \(step.code): \(whatItChecks) \(statusNote)"
        case .notCheckable(let reason):
            return "Sample Coordinator answer for \(step.code): \(reason) Once you verify it yourself, click \"Mark done (not checked)\"."
        }
    }

    // MARK: - Helpers

    private func updateStepState(_ stepID: String, in runbookID: String, to newState: StepRunState) {
        updateSession(for: runbookID) { session in
            session.stepStates[stepID] = newState
        }
    }

    private func updateSession(for runbookID: String, mutate: (inout PersistedRunbookSession) -> Void) {
        var current = session(for: runbookID)
        mutate(&current)
        sessionsByRunbook[runbookID] = current
        persist()
    }

    private func persist() {
        guard !suppressPersistence else { return }
        let snapshot = PersistedPrototypeSnapshot(
            design: design,
            appearance: appearance,
            activeRunbookID: activeRunbookID,
            showsSidebar: showsSidebar,
            showsNeedsAttentionOverview: showsNeedsAttentionOverview,
            terminalOpen: terminal.isOpen,
            terminalPlacementOverride: terminal.placementOverride,
            terminalAutoCheckOnFinish: terminal.autoCheckOnCommandFinish,
            sessionsByRunbook: sessionsByRunbook
        )
        persistence.save(snapshot)
    }

    private func cancelTasks(for runbookID: String) {
        for (key, task) in activeTasks where key.hasPrefix("\(runbookID):") {
            task.cancel()
            activeTasks.removeValue(forKey: key)
        }
    }

    private func sleepSeconds(_ base: Double) async {
        let scaled = base * delayScale
        guard scaled > 0 else { return }
        try? await Task.sleep(for: .milliseconds(Int(scaled * 1_000)))
    }

    private static func currentClockLabel() -> String {
        let calendar = Calendar.current
        let comps = calendar.dateComponents([.hour, .minute], from: Date())
        let hour24 = comps.hour ?? 16
        let minute = comps.minute ?? 0
        let period = hour24 >= 12 ? "PM" : "AM"
        let hour12 = hour24 % 12 == 0 ? 12 : hour24 % 12
        let minPadded = minute < 10 ? "0\(minute)" : "\(minute)"
        return "Today at \(hour12):\(minPadded) \(period)"
    }
}
