import AppKit
import Foundation
import SwiftUI

@MainActor
enum PrototypeVerification {
    static func run() async throws {
        try verifyFixtureGroundingAndSecretSafety()
        try verifyPlainLanguageLabelsHaveNoInternalStateLeakage()
        try await verifyOpeningSelfChecksAndCheckedVsClaimedSeparation()
        try await verifyPlacementSwitchingPreservesStateAndQuestions()
        try await verifyApprovalNotNowApproveStuckHandbackAndWave()
        try await verifyTerminalStagingAutoCheckPrivacyAndCloseGuard()
        try await verifyShellThatNeverReportsRefusesTyping()
        try await verifyOnlyAWholeTypedCommandDecidesItsStep()
        try await verifyShellHookAgainstRealZsh()
        try await verifyTerminalNeverOverwritesApprovalAndStopHolds()
        try await verifyWaveResumesAfterOwnerStartedAgent()
        try await verifyRepeatedCheckAll()
        try await verifyInterruptedStatesSettleOnRelaunch()
        try verifyDiskPersistenceAndReset()
        try await verifyHeadlessRenderingAcrossTerminalPlacements()
        print("runbook_prototype verification passed")
    }

    private static func expect(_ condition: @autoclosure () -> Bool, _ message: String) throws {
        if !condition() {
            throw PrototypeError("Verification failed: \(message)")
        }
    }

    private static func verifyFixtureGroundingAndSecretSafety() throws {
        let store = RunbookStore(delayScale: 0, autoAdvanceInitialAgent: false)
        try expect(store.runbooks.count == 2, "Expected both TestFlight and CI worker runbooks")

        for rb in store.runbooks {
            let ids = rb.steps.map(\.id)
            try expect(Set(ids).count == ids.count, "Duplicate step IDs in \(rb.id)")
            for step in rb.steps {
                for prereq in step.prerequisiteIDs {
                    try expect(ids.contains(prereq) && prereq != step.id, "Invalid prerequisite \(prereq) on \(step.id)")
                }
                let combinedText = ([step.title] + step.instructions + step.snippets.map(\.code)).joined(separator: "\n")
                try expect(!combinedText.contains("-----BEGIN"), "Fixture \(step.id) must never embed PEM private keys")
                try expect(!combinedText.contains("bkua_"), "Fixture \(step.id) must never embed Buildkite tokens")
                try expect(!combinedText.contains("ghp_"), "Fixture \(step.id) must never embed GitHub tokens")
            }
        }

        let tf = TestFlightFixture.definition
        let allTFProse = tf.steps.map { ([$0.title] + $0.instructions + $0.snippets.map(\.code)).joined(separator: " ") }.joined(separator: " ")
        try expect(allTFProse.contains("dev.spinyfin.bossios"), "TestFlight fixture must reference real bundle ID")
        try expect(allTFProse.contains("6ZYE3S7J62"), "TestFlight fixture must reference real Apple team ID")
        try expect(allTFProse.contains("mono-boss-ios-release"), "TestFlight fixture must reference real Buildkite pipeline")
        try expect(tf.steps.contains(where: { !$0.checkSpec.isAutomatic }), "TestFlight fixture must include an honest uncheckable step")
        try expect(tf.steps.contains(where: { $0.snippets.contains(where: \.isShellCommand) }), "TestFlight fixture must include runnable shell commands")

        let horza = CIWorkerFixture.definition
        try expect(horza.steps.count >= 40, "CI worker horza fixture must exercise ~40+ steps (got \(horza.steps.count))")
        try expect(horza.remoteHostSession?.sshCommand == "ssh bduff@horza", "horza runbook must offer remote host SSH session")
    }

    private static func verifyPlainLanguageLabelsHaveNoInternalStateLeakage() throws {
        let store = RunbookStore(delayScale: 0, autoAdvanceInitialAgent: false)
        let forbiddenTokens = [
            "AWAITING_APPROVAL", "AGENT_RUNNING", "UNVERIFIABLE_DONE",
            "BLOCKED", "REGRESSED", "human_driven", "proposal_sha256"
        ]

        for rb in store.runbooks {
            store.selectRunbook(rb.id)
            for situation in RunbookSituation.allCases {
                store.selectSituation(situation, for: rb.id)
                let headline = store.nextUpHeadline(for: rb.id)
                for forbidden in forbiddenTokens {
                    try expect(!headline.title.contains(forbidden) && !headline.detail.contains(forbidden),
                               "Headline leaked internal token \(forbidden) in \(rb.id) situation \(situation)")
                }
                for step in rb.steps {
                    let cat = store.effectiveCategory(for: step, in: rb.id)
                    let state = store.stepState(step.id, in: rb.id)
                    let badge = StepStatusBadge(category: cat, state: state).badgeText
                    for forbidden in forbiddenTokens {
                        try expect(!badge.contains(forbidden) && !cat.shortPlainLabel.contains(forbidden),
                                   "Step badge leaked internal token \(forbidden) on \(step.id)")
                    }
                }
            }
        }
    }

    private static func verifyOpeningSelfChecksAndCheckedVsClaimedSeparation() async throws {
        let store = RunbookStore(delayScale: 0.01, autoAdvanceInitialAgent: false)
        store.selectRunbook(TestFlightFixture.runbookID)
        store.selectSituation(.justOpened)
        try await Task.sleep(for: .milliseconds(120))

        try expect(store.stepState("agreements").isCheckedTruth, "S1 should tick itself on open in Situation 1")
        try expect(store.stepState("app-id").isCheckedTruth, "S2 should tick itself on open in Situation 1")
        try expect(!store.stepState("signing-files").isSatisfied, "S3 should remain unchecked on initial open")

        store.markUncheckableStepDone(stepID: "signing-files")
        try expect(!store.stepState("signing-files").isSatisfied, "Checkable step must not accept manual unverified mark-done")

        store.markUncheckableStepDone(stepID: "api-key-role")
        try expect(store.stepState("api-key-role").isOwnerClaim, "Uncheckable step S4 should record owner claim")
        try expect(!store.stepState("api-key-role").isCheckedTruth, "Owner claim must stay distinct from checked truth")

        let c = store.counts()
        try expect(c.checked == 2 && c.markedDone == 1, "Counts must separate checked (2) from markedDone (1)")

        store.simulateCompletedElsewhere(stepID: "signing-files")
        try await Task.sleep(for: .milliseconds(60))
        try expect(store.stepState("signing-files").isCheckedTruth, "Step completed elsewhere must self-tick via check")

        store.runCheck(stepID: "agreements", outcome: .failWithSampleReason)
        try await Task.sleep(for: .milliseconds(60))
        if case .regressed = store.stepState("agreements") {
            // Expected
        } else {
            throw PrototypeError("Expected previously checked step failing a re-check to enter regressed state")
        }
    }

    private static func verifyPlacementSwitchingPreservesStateAndQuestions() async throws {
        let store = RunbookStore(delayScale: 0, autoAdvanceInitialAgent: false)
        store.selectSituation(.halfDone)
        store.selectStep("cluster-secrets")
        store.terminal.isOpen = true
        store.askQuestion(on: "cluster-secrets", question: "Where do secret values go when uploaded?")
        let snapshotBefore = store.activeSession

        for placement in TerminalPlacement.allCases {
            store.terminal.setPlacement(placement)
            try expect(store.activeSession == snapshotBefore, "Switching to \(placement.rawValue) must not lose runbook state")
            try expect(store.terminal.isOpen, "Terminal open state must persist across placement switches")
            try expect(store.questions(for: "cluster-secrets").count == 1, "Step Q&A must survive placement switches")
        }
    }

    private static func verifyApprovalNotNowApproveStuckHandbackAndWave() async throws {
        let store = RunbookStore(delayScale: 0.01, autoAdvanceInitialAgent: false)
        store.selectRunbook(TestFlightFixture.runbookID)
        store.selectSituation(.justOpened)
        try await Task.sleep(for: .milliseconds(100))

        store.startAgentOnStep("register-pipeline")
        try await Task.sleep(for: .milliseconds(50))
        guard case .needsApproval = store.stepState("register-pipeline") else {
            throw PrototypeError("Outside-service agent action must pause for approval before changing Buildkite")
        }

        store.deferStepApproval("register-pipeline")
        try expect(!store.stepState("register-pipeline").isSatisfied, "Not now must leave step unsatisfied")

        store.startAgentOnStep("register-pipeline")
        try await Task.sleep(for: .milliseconds(50))
        store.approveStepAction("register-pipeline")
        try await Task.sleep(for: .milliseconds(180))
        try expect(store.stepState("register-pipeline").isCheckedTruth, "Approved action must finish via check")

        store.selectSituation(.justOpened)
        try await Task.sleep(for: .milliseconds(100))
        store.startAgentOnStep("register-pipeline", simulateStuck: true)
        try await Task.sleep(for: .milliseconds(180))
        if case .agentStuck(_, let doneSoFar, let whatIsLeft) = store.stepState("register-pipeline") {
            try expect(!doneSoFar.isEmpty && !whatIsLeft.isEmpty, "Stuck handback must include doneSoFar and whatIsLeft")
        } else {
            throw PrototypeError("Expected simulated stuck agent to hand back with remaining work")
        }

        store.selectRunbook(CIWorkerFixture.runbookID)
        store.selectSituation(.justOpened, for: CIWorkerFixture.runbookID)
        try await Task.sleep(for: .milliseconds(120))
        store.doEverythingYouCan(in: CIWorkerFixture.runbookID)
        try await Task.sleep(for: .milliseconds(80))
        if case .needsApproval = store.stepState("a17", in: CIWorkerFixture.runbookID) {
            try expect(!store.stepState("a18", in: CIWorkerFixture.runbookID).isSatisfied, "Wave must not cross unapproved gate into A18")
        } else {
            throw PrototypeError("Expected wave to stop cleanly at A17 external approval gate")
        }
    }

    private static func verifyTerminalStagingAutoCheckPrivacyAndCloseGuard() async throws {
        try verifyEmittedPayloadsCarryNoLineBreaks()

        // 2. Putting a command in terminal opens the terminal, stages without executing, and auto-checks on command finish.
        let store = RunbookStore(delayScale: 0.01, autoAdvanceInitialAgent: false, liveTerminalEnabled: false)
        store.selectRunbook(TestFlightFixture.runbookID)
        store.selectSituation(.halfDone)
        let s7 = try {
            guard let step = store.activeRunbook.steps.first(where: { $0.id == "cluster-secrets" }) else {
                throw PrototypeError("Missing S7 cluster-secrets")
            }
            return step
        }()
        try expect(!store.terminal.isOpen, "Terminal starts closed until wanted")
        try expect(!store.stepState("cluster-secrets").isCheckedTruth, "S7 starts waiting on owner in Situation 2")

        store.terminal.emitOverride = { _ in }
        store.terminal.applyShellEvent("prompt")
        let plan = store.terminal.putInTerminal(
            rawCommand: "base64 -i <path-to-exported-cert.p12> | pbcopy\n",
            label: "Encode .p12",
            for: s7
        )
        try expect(store.terminal.isOpen, "Put in terminal must open the terminal")
        try expect(plan.lines == ["base64 -i <path-to-exported-cert.p12> | pbcopy"], "Expected one payload")
        try expect(!store.stepState("cluster-secrets").isCheckedTruth, "Staging alone must not mark step checked")

        // 3. A finished command auto-checks S7.
        store.terminal.applyShellEvent("submitted")
        store.terminal.applyShellEvent("running")
        try expect(store.terminal.shouldConfirmWindowClose, "Window close must ask first while a command is running")
        store.terminal.applyShellEvent("finished:23")
        try await Task.sleep(for: .milliseconds(50))
        guard case .checkFailed(_, false, let failure, _) = store.stepState("cluster-secrets") else {
            throw PrototypeError("Failed command must leave its step open")
        }
        try expect(failure.contains("23"), "Command failure must show the exit code")
        store.terminal.applyShellEvent("running")
        store.terminal.applyShellEvent("finished:0")
        store.terminal.applyShellEvent("prompt")
        try expect(!store.terminal.shouldConfirmWindowClose, "Window close must not block once shell is idle")
        try await Task.sleep(for: .milliseconds(60))
        guard case .checked(_, _, let observation, let source) = store.stepState("cluster-secrets") else {
            throw PrototypeError("Successful command must trigger the simulated check")
        }
        try expect(observation.contains("Simulated") && source.contains("Simulated"),
                   "Successful command evidence must be visibly labelled simulated")

        // 4. Remote host session offer stages `ssh bduff@horza` without running it.
        store.selectRunbook(CIWorkerFixture.runbookID)
        guard let remote = store.activeRunbook.remoteHostSession else {
            throw PrototypeError("Missing remoteHostSession on horza")
        }
        let sshPlan = store.terminal.prepareRemoteSession(remote, currentStep: store.selectedStep)
        try expect(sshPlan.lines == ["ssh bduff@horza"], "Remote host session must stage ssh without running")

        // 5. Asking about selected output shows exact preview first and only attaches approved excerpt upon send.
        let stepE3 = store.selectedStep
        store.terminal.openSelectionQuestionPreview(selectedText: "KeyExpiry: 2027-06-29\n", for: stepE3)
        try expect(store.terminal.selectionPreview?.selectedOutput == "KeyExpiry: 2027-06-29",
                   "Owner must see exact selected output that will be sent")
        try expect(store.questions(for: stepE3.id).isEmpty, "Opening preview must not send anything before owner confirms")

        store.askQuestion(on: stepE3.id, question: "How do I disable expiry?", selectedTerminalExcerpt: "KeyExpiry: 2027-06-29")
        store.terminal.cancelSelectionQuestion()
        try expect(store.questions(for: stepE3.id).first?.selectedTerminalExcerpt == "KeyExpiry: 2027-06-29",
                   "Confirmed excerpt should attach to step question")
    }

    private static func verifyEmittedPayloadsCarryNoLineBreaks() throws {
        let inputs: [(raw: String, expected: [String])] = [
            ("echo one", ["echo one"]),
            ("echo one\necho two", ["echo one", "echo two"]),
            ("echo one\recho two", ["echo one", "echo two"]),
            ("echo one\r\n\n", ["echo one"]),
            ("az group create \\\n  --name ci-spot", ["az group create   --name ci-spot"]),
        ]
        let step = TestFlightFixture.definition.steps[0]
        for input in inputs {
            let terminal = RunbookTerminalController(liveSurfaceEnabled: false)
            var emitted: [String] = []
            terminal.emitOverride = { emitted.append($0) }
            terminal.applyShellEvent("prompt")
            terminal.putInTerminal(rawCommand: input.raw, label: "Test", for: step)
            for _ in 1..<input.expected.count {
                terminal.requestNextLine()
                try expect(emitted.count == 1 || terminal.shell.promptSerial > 1,
                           "A second line must wait for the owner to run the first")
                terminal.applyShellEvent("submitted")
                terminal.applyShellEvent("prompt")
                terminal.requestNextLine()
            }
            try expect(emitted == input.expected, "Unexpected payloads \(emitted) for \(input.raw.debugDescription)")
            try expect(emitted.allSatisfy { !$0.utf8.contains { $0 < 0x20 || $0 == 0x7F } },
                       "No payload may contain a line break or control byte")
        }
        try expect(TerminalStagePlan.make(for: "echo \u{3}hi").lines.isEmpty, "Control bytes must be refused")
        try expect(TerminalStagePlan.make(for: "echo \u{202E}hi").lines.isEmpty, "Invisible characters must be refused")

        let busy = RunbookTerminalController(liveSurfaceEnabled: false)
        var emitted: [String] = []
        busy.emitOverride = { emitted.append($0) }
        busy.applyShellEvent("prompt")
        busy.applyShellEvent("running")
        busy.putInTerminal(rawCommand: "echo one", label: "Test", for: step)
        try expect(emitted.isEmpty && busy.stagedNotice?.confirmation != nil,
                   "Typing into a running program must ask first")
        busy.typeNextLine()
        try expect(emitted == ["echo one"], "The owner can still choose to type it")

        busy.applyShellEvent("finished:0")
        busy.applyShellEvent("prompt")
        busy.putInTerminal(rawCommand: "echo two", label: "Test", for: step)
        busy.putInTerminal(rawCommand: "echo three", label: "Test", for: step)
        try expect(emitted == ["echo one", "echo two"] && busy.stagedNotice?.confirmation != nil,
                   "A second command must not be appended to one still typed at the prompt")
    }

    private static func verifyShellThatNeverReportsRefusesTyping() async throws {
        let terminal = RunbookTerminalController(liveSurfaceEnabled: false)
        var emitted: [String] = []
        terminal.emitOverride = { emitted.append($0) }
        terminal.readinessWait = .milliseconds(20)
        terminal.putInTerminal(rawCommand: "echo one\necho two", label: "Test", for: TestFlightFixture.definition.steps[0])
        try await Task.sleep(for: .milliseconds(200))
        try expect(emitted.isEmpty && terminal.stagedNotice?.confirmation != nil,
                   "A shell that is not ready must refuse typing")
        terminal.typeNextLine()
        try expect(emitted.isEmpty && terminal.stagedNotice?.readinessRefused == true,
                   "Even a direct typing request must not bypass missing prompt readiness")
    }

    private static func verifyOnlyAWholeTypedCommandDecidesItsStep() async throws {
        let store = RunbookStore(delayScale: 0, autoAdvanceInitialAgent: false)
        store.selectRunbook(TestFlightFixture.runbookID)
        store.selectSituation(.halfDone)
        store.selectStep("cluster-secrets")
        let step = store.selectedStep
        let terminal = store.terminal
        var emitted: [String] = []
        terminal.emitOverride = { emitted.append($0) }
        terminal.applyShellEvent("prompt")

        func finish(_ code: Int) async throws {
            for event in ["submitted", "running", "finished:\(code)", "prompt"] {
                terminal.applyShellEvent(Substring(event))
            }
            try await Task.sleep(for: .milliseconds(30))
        }
        func put() {
            terminal.putInTerminal(rawCommand: "NAME=ci\nmake-it", label: "Two lines", for: step)
        }

        let before = store.stepState(step.id)
        try await finish(1)
        try expect(store.stepState(step.id) == before, "An unrelated failure must leave the selected step unchanged")

        // A busy shell: the command waits for the owner, so the program's exit is not the step's.
        terminal.applyShellEvent("running")
        put()
        for code in [1, 0] {
            try await finish(code)
            try expect(emitted.isEmpty && store.stepState(step.id) == before,
                       "A command still waiting to be typed must not receive an exit status")
        }

        terminal.dismissStagedNotice()
        put()
        try await finish(0)
        try expect(store.stepState(step.id) == before, "Line 1 of 2 succeeding must leave the step open")
        terminal.dismissStagedNotice()
        try await finish(0)
        try expect(store.stepState(step.id) == before, "Dismissing part-way must not let a later command tick the step")

        put()
        try await finish(0)
        terminal.requestNextLine()
        try await finish(2)
        guard case .checkFailed(_, false, _, _) = store.stepState(step.id) else {
            throw PrototypeError("A failing line 2 must keep the step open")
        }

        put()
        try await finish(0)
        terminal.requestNextLine()
        try await finish(0)
        try expect(store.stepState(step.id).isCheckedTruth, "A successful last line must tick the step")

        store.selectSituation(.failedAndRegressed)
        guard let regressed = store.activeRunbook.steps.first(where: {
            if case .regressed = store.stepState($0.id) { return $0.checkSpec.isAutomatic }
            return false
        }) else {
            throw PrototypeError("Expected a regressed step in the fixture")
        }
        let history = store.stepState(regressed.id)
        terminal.putInTerminal(rawCommand: "make-it", label: "One line", for: regressed)
        try await finish(1)
        try expect(store.stepState(regressed.id) == history, "A failed command must not replace a regression's record")
    }

    private static func verifyTerminalNeverOverwritesApprovalAndStopHolds() async throws {
        let store = RunbookStore(delayScale: 0.05, autoAdvanceInitialAgent: false)
        store.selectRunbook(CIWorkerFixture.runbookID)
        store.selectSituation(.justOpened, for: CIWorkerFixture.runbookID)
        try await Task.sleep(for: .milliseconds(200))
        store.doEverythingYouCan()
        try await Task.sleep(for: .milliseconds(200))
        guard case .needsApproval = store.stepState("a17") else {
            throw PrototypeError("Expected A17 waiting for approval")
        }
        store.selectStep("a17")
        store.terminal.applyShellEvent("running")
        store.terminal.applyShellEvent("finished:0")
        try await Task.sleep(for: .milliseconds(100))
        guard case .needsApproval = store.stepState("a17") else {
            throw PrototypeError("A finished terminal command must leave an approval step waiting")
        }

        store.approveStepAction("a17")
        try await Task.sleep(for: .milliseconds(10))
        try expect(store.stepState("a17").isAgentBusy, "Expected A17's agent to be working")
        store.stopStepAgent("a17")
        try await Task.sleep(for: .milliseconds(300))
        try expect(store.stepState("a17") == .pending(note: RunbookStore.agentStoppedNote),
                   "A step stopped during a wave must stay stopped")
    }

    private static func verifyWaveResumesAfterOwnerStartedAgent() async throws {
        let store = RunbookStore(delayScale: 0.05, autoAdvanceInitialAgent: false)
        store.selectRunbook(CIWorkerFixture.runbookID)
        store.selectSituation(.justOpened, for: CIWorkerFixture.runbookID)
        try await Task.sleep(for: .milliseconds(200))
        store.startAgentOnStep("a16")
        store.doEverythingYouCan()
        try await Task.sleep(for: .milliseconds(500))
        guard case .needsApproval = store.stepState("a17") else {
            throw PrototypeError("A wave must carry on once an owner-started agent finishes")
        }
    }

    private static func verifyRepeatedCheckAll() async throws {
        let store = RunbookStore(delayScale: 0.01, autoAdvanceInitialAgent: false)
        store.selectSituation(.justOpened)
        try await Task.sleep(for: .milliseconds(100))
        store.startAgentOnStep("register-pipeline", simulateStuck: true)
        try await Task.sleep(for: .milliseconds(100))
        let stuck = store.stepState("register-pipeline")
        let checkedBefore = store.activeRunbook.steps.filter { store.stepState($0.id).isCheckedTruth }.map(\.id)
        store.checkAllSteps()
        store.checkAllSteps()
        try await Task.sleep(for: .milliseconds(300))
        try expect(store.checkingAllRunbooks.isEmpty, "Check all must finish")
        try expect(checkedBefore.allSatisfy { store.stepState($0).isCheckedTruth },
                   "A second Check all must not untick a step")
        try expect(store.stepState("register-pipeline") == stuck, "Check all must keep the stuck handback")
    }

    private static func verifyInterruptedStatesSettleOnRelaunch() async throws {
        let stateFile = try verificationDirectory().appendingPathComponent("state-v1.json")
        defer { try? FileManager.default.removeItem(at: stateFile.deletingLastPathComponent()) }
        let persistence = RunbookPersistence(backend: .file(stateFile))

        var testFlight = TestFlightFixture.initialSession(for: .halfDone)
        testFlight.stepStates["cluster-secrets"] = .checking(reason: "Checking…")
        testFlight.stepStates["register-pipeline"] = .agentPreparing(detail: "Preparing…")
        var worker = CIWorkerFixture.initialSession(for: .halfDone)
        worker.stepStates["a17"] = .agentWorking(stageText: "…", fraction: 0.9, finishedActionAwaitingCheck: true)
        persistence.save(PersistedPrototypeSnapshot(
            appearance: .light,
            activeRunbookID: TestFlightFixture.runbookID,
            showsSidebar: true,
            showsNeedsAttentionOverview: false,
            terminalOpen: false,
            terminalPlacementOverride: nil,
            terminalAutoCheckOnFinish: true,
            sessionsByRunbook: [TestFlightFixture.runbookID: testFlight, CIWorkerFixture.runbookID: worker]
        ))

        let store = RunbookStore(persistence: persistence, delayScale: 0.01)
        for (stepID, runbookID) in [
            ("cluster-secrets", TestFlightFixture.runbookID),
            ("register-pipeline", TestFlightFixture.runbookID),
            ("a17", CIWorkerFixture.runbookID),
        ] {
            guard case .pending = store.stepState(stepID, in: runbookID) else {
                throw PrototypeError("\(stepID) must settle to a retryable state on relaunch")
            }
        }
        // The inactive runbook's half-done agent step (E8) resumes when it is opened.
        store.selectRunbook(CIWorkerFixture.runbookID)
        try await Task.sleep(for: .milliseconds(400))
        try expect(!store.stepState("e8", in: CIWorkerFixture.runbookID).isAgentBusy,
                   "Opening a runbook must resume its half-done agent step")
    }

    /// Drives a real zsh, with the terminal's hook, on a pseudo-terminal.
    private static func verifyShellHookAgainstRealZsh() async throws {
        let home = try verificationDirectory()
        defer { try? FileManager.default.removeItem(at: home) }
        let hook = try RunbookShellHook()
        let release = home.appendingPathComponent("release-startup")
        let marker = home.appendingPathComponent("command-ran")
        try "while [[ ! -f '\(release.path)' ]]; do /bin/sleep 0.02; done\n".write(
            to: home.appendingPathComponent(".zshrc"), atomically: false, encoding: .utf8)

        var master: Int32 = 0
        var slave: Int32 = 0
        try expect(openpty(&master, &slave, nil, nil, nil) == 0, "Could not open a pseudo-terminal")
        _ = fcntl(master, F_SETFL, O_NONBLOCK)
        let terminalEnd = FileHandle(fileDescriptor: slave, closeOnDealloc: true)
        let zsh = Process()
        zsh.executableURL = URL(fileURLWithPath: "/bin/zsh")
        zsh.arguments = ["-i"]
        zsh.environment = hook.environment.merging(
            ["HOME": home.path, "RUNBOOK_ORIG_ZDOTDIR": home.path, "PATH": "/usr/bin:/bin", "TERM": "xterm-256color"]
        ) { _, new in new }
        zsh.standardInput = terminalEnd
        zsh.standardOutput = terminalEnd
        zsh.standardError = terminalEnd
        try zsh.run()
        defer {
            kill(zsh.processIdentifier, SIGKILL)
            close(master)
        }

        let terminal = RunbookTerminalController(liveSurfaceEnabled: false)
        var finished = 0
        terminal.onActiveStepLookup = { TestFlightFixture.definition.steps[0] }
        terminal.onAutoCheckStepRequested = { _, _ in finished += 1 }

        func wait(_ what: String, until condition: () -> Bool) async throws {
            for _ in 0..<500 {
                var buffer = [UInt8](repeating: 0, count: 4_096)
                while read(master, &buffer, buffer.count) > 0 {}
                hook.newEvents().forEach(terminal.applyShellEvent)
                if condition() { return }
                try await Task.sleep(for: .milliseconds(20))
            }
            throw PrototypeError("Timed out waiting for \(what); state \(terminal.shell.state), finished \(finished)")
        }
        func type(_ text: String) {
            _ = text.withCString { write(master, $0, strlen($0)) }
        }

        var payloads: [String] = []
        terminal.emitOverride = { payloads.append($0); type($0) }
        terminal.putInTerminal(
            rawCommand: "print first > '\(marker.path)'\nprint second >> '\(marker.path)'",
            label: "Multiline startup regression", for: TestFlightFixture.definition.steps[0])
        try await Task.sleep(for: .milliseconds(100))
        hook.newEvents().forEach(terminal.applyShellEvent)
        try expect(payloads.isEmpty && !FileManager.default.fileExists(atPath: marker.path),
                   "A closed terminal must not receive any line before its prompt signal")
        try Data().write(to: release)
        try await wait("the first prompt and staged line") {
            terminal.shell.state == .atPrompt && payloads.count == 1
        }
        try await Task.sleep(for: .milliseconds(100))
        try expect(!FileManager.default.fileExists(atPath: marker.path),
                   "Neither line of a multiline command may run without Return")
        // Clear the staged line using the owner's normal line-editor action.
        type("\u{15}")
        // The first line was never run, so re-stage a whole command to leave nothing partly typed.
        terminal.putInTerminal(rawCommand: "true", label: "Reset", for: TestFlightFixture.definition.steps[0])
        terminal.typeNextLine()
        type("\u{15}")
        terminal.dismissStagedNotice()
        try expect(!terminal.shouldConfirmWindowClose, "An idle prompt closes without asking")

        type("/usr/bin/true\r")
        try await wait("an external command") { finished == 1 && terminal.shell.state == .atPrompt }

        let serial = terminal.shell.promptSerial
        type("\r")
        try await wait("an empty Return") { terminal.shell.promptSerial > serial }
        try expect(finished == 1, "An empty Return is not a finished command")

        type("echo 'unfinished\r")
        try await wait("a continuation prompt") { terminal.shell.state == .continuation }
        try expect(finished == 1 && terminal.shouldConfirmWindowClose,
                   "Unfinished input is not a finished command, and closing asks")
        type("'\r")
        try await wait("the completed command") { finished == 2 && terminal.shell.state == .atPrompt }

        type("read answer\r")
        try await wait("a blocking builtin") { terminal.shell.state == .running }
        try await Task.sleep(for: .milliseconds(500))
        hook.newEvents().forEach(terminal.applyShellEvent)
        try expect(finished == 2 && terminal.shouldConfirmWindowClose,
                   "A waiting builtin is still running, and closing asks")
        type("yes\r")
        try await wait("the builtin to end") { finished == 3 }
        for (command, answer) in [("vared -c answer", "x"), ("select choice in one; do break; done", "1")] {
            let before = finished
            type("\(command)\r")
            try await wait("\(command) to start") { terminal.shell.state == .running }
            try await Task.sleep(for: .milliseconds(300))
            hook.newEvents().forEach(terminal.applyShellEvent)
            try expect(terminal.shell.state == .running, "The line editor inside \(command) is not a ready prompt")
            type("\(answer)\r")
            try await wait("\(command) to end") { finished == before + 1 && terminal.shell.state == .atPrompt }
        }
        terminal.putInTerminal(
            rawCommand: "/usr/bin/false", label: "Failing", for: TestFlightFixture.definition.steps[0])
        try await wait("the staged command") { payloads.last == "/usr/bin/false" }
        type("\r")
        try await wait("a failed command") { finished == 6 && terminal.shell.state == .atPrompt }
        try expect(terminal.shell.lastExitCode == 1, "The shell hook must preserve a nonzero exit status")
    }

    private static func verificationDirectory() throws -> URL {
        // Respect Bazel's hermetic sandbox TEST_TMPDIR when running under `bazel test`.
        let base = ProcessInfo.processInfo.environment["TEST_TMPDIR"].map { URL(fileURLWithPath: $0, isDirectory: true) }
            ?? FileManager.default.temporaryDirectory
        let directory = base.appendingPathComponent("runbook-prototype-verify-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        return directory
    }

    private static func verifyDiskPersistenceAndReset() throws {
        let stateFile = try verificationDirectory().appendingPathComponent("state-v1.json")
        defer { try? FileManager.default.removeItem(at: stateFile.deletingLastPathComponent()) }

        let persistence = RunbookPersistence(backend: .file(stateFile))
        let first = RunbookStore(persistence: persistence, delayScale: 0, autoAdvanceInitialAgent: false)
        first.appearance = .dark
        first.terminal.isOpen = true
        first.terminal.setPlacement(.beside)
        first.terminal.putInTerminal(
            rawCommand: "SECRET_TOKEN='never-persist-terminal-buffer'",
            label: "Private command",
            for: first.selectedStep
        )
        first.markUncheckableStepDone(stepID: "api-key-role")
        first.askQuestion(on: "cluster-secrets", question: "Custom persisted question?",
                          selectedTerminalExcerpt: "excerpt-that-stays-in-memory")

        try expect(FileManager.default.fileExists(atPath: stateFile.path), "Expected state file written to disk")
        let rawSavedJSON = try String(contentsOf: stateFile, encoding: .utf8)
        try expect(!rawSavedJSON.contains("never-persist-terminal-buffer"),
                   "Private terminal commands and output must never be written to saved disk state")
        try expect(!rawSavedJSON.contains("excerpt-that-stays-in-memory"), "Terminal excerpts must not be saved")

        let relaunched = RunbookStore(persistence: persistence, delayScale: 0, autoAdvanceInitialAgent: false)
        try expect(relaunched.appearance == .dark, "Persisted appearance was not restored")
        try expect(relaunched.terminal.isOpen, "Persisted terminal open preference was not restored")
        try expect(relaunched.terminal.effectivePlacement == .beside, "Persisted placement was not restored")
        try expect(relaunched.questions(for: "cluster-secrets").contains(where: { $0.question == "Custom persisted question?" }),
                   "Persisted Q&A was not restored")

        relaunched.resetAllToFreshDefaults()
        try expect(relaunched.appearance == .light && !relaunched.terminal.isOpen,
                   "Reset did not restore defaults")
    }

    private static func verifyHeadlessRenderingAcrossTerminalPlacements() async throws {
        let store = RunbookStore(delayScale: 0, autoAdvanceInitialAgent: false, liveTerminalEnabled: false)
        store.selectSituation(.needsApproval)
        for placement in TerminalPlacement.allCases {
            store.terminal.isOpen = true
            store.terminal.setPlacement(placement)
            let rep = try await PrototypeCapture.renderRetina(
                RunbookPrototypeScreen(store: store),
                pointSize: NSSize(width: 1_280, height: 820),
                dark: placement == .beside,
                scale: 1.0
            )
            try expect(rep.pixelsWide == 1_280 && rep.pixelsHigh == 820, "Unexpected rendered dimensions for \(placement.rawValue)")
        }
    }
}
