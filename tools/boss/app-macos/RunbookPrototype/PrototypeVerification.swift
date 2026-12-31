import AppKit
import Foundation
import SwiftUI

@MainActor
enum PrototypeVerification {
    static func run() async throws {
        try verifyFixtureGroundingAndSecretSafety()
        try verifyPlainLanguageLabelsHaveNoInternalStateLeakage()
        try await verifyOpeningSelfChecksAndCheckedVsClaimedSeparation()
        try await verifyDesignSwitchingPreservesStateAndQuestions()
        try await verifyApprovalNotNowApproveStuckHandbackAndWave()
        try await verifyTerminalStagingAutoCheckPrivacyAndCloseGuard()
        try verifyDiskPersistenceAndReset()
        try await verifyHeadlessRenderingAcrossDesignsAndTerminalPlacements()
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

    private static func verifyDesignSwitchingPreservesStateAndQuestions() async throws {
        let store = RunbookStore(delayScale: 0, autoAdvanceInitialAgent: false)
        store.selectSituation(.halfDone)
        store.selectStep("cluster-secrets")
        store.terminal.isOpen = true
        store.askQuestion(on: "cluster-secrets", question: "Where do secret values go when uploaded?")
        let snapshotBefore = store.activeSession

        for design in RunbookDesign.allCases {
            store.selectDesign(design)
            try expect(store.activeSession == snapshotBefore, "Switching to \(design.rawValue) must not lose runbook state")
            try expect(store.terminal.isOpen, "Terminal open state must persist across design switches")
            try expect(store.questions(for: "cluster-secrets").count == 1, "Step Q&A must survive design switches")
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
        // 1. Single-line, trailing-newline, CRLF, and multi-line commands NEVER press Return and strip trailing newlines.
        let singleTrailing = TerminalStagePlan.make(for: "base64 -i <path-to-cert.p12> | pbcopy\n")
        try expect(!singleTrailing.sendReturn, "Put in terminal must never press Return")
        try expect(!singleTrailing.body.hasSuffix("\n") && !singleTrailing.body.hasSuffix("\r"), "Trailing newline must be stripped")
        try expect(singleTrailing.placeholdersToFillIn == ["<path-to-cert.p12>"], "Expected <path-to-cert.p12> placeholder detected")

        let multiLine = TerminalStagePlan.make(
            for: "HOST='horza' BUDGET_AMOUNT='' BUDGET_EMAIL=''\r\naz group create --name ci-spot-horza\r\n\n"
        )
        try expect(!multiLine.sendReturn, "Multi-line Put in terminal must never press Return")
        try expect(multiLine.isMultiLine, "Expected multi-line command detected")
        try expect(!multiLine.body.contains("\r") && !multiLine.body.hasSuffix("\n"), "CRLF and trailing newlines must be cleaned")
        try expect(multiLine.placeholdersToFillIn == ["BUDGET_AMOUNT='…'", "BUDGET_EMAIL='…'"],
                   "Expected empty env var placeholders detected, got \(multiLine.placeholdersToFillIn)")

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

        let plan = store.terminal.putInTerminal(
            rawCommand: "base64 -i <path-to-exported-cert.p12> | pbcopy\n",
            label: "Encode .p12",
            for: s7
        )
        try expect(store.terminal.isOpen, "Put in terminal must open the terminal")
        try expect(!plan.sendReturn, "Staged command must not auto-run")
        try expect(!store.stepState("cluster-secrets").isCheckedTruth, "Staging alone must not mark step checked")

        // 3. Foreground child PID active -> close confirmation required; child exits back to shell -> auto-check ticks S7!
        store.terminal.applyObservedForegroundPidForTesting(rootPid: 4_000, currentPid: 4_128)
        try expect(store.terminal.shouldConfirmWindowClose, "Window close must ask first while a command is running")

        store.terminal.applyObservedForegroundPidForTesting(rootPid: 4_000, currentPid: 4_000)
        try expect(!store.terminal.shouldConfirmWindowClose, "Window close must not block once shell is idle")
        try await Task.sleep(for: .milliseconds(60))
        try expect(store.stepState("cluster-secrets").isCheckedTruth,
                   "Finishing a terminal command must automatically run S7's check and tick S7")

        // 4. Remote host session offer stages `ssh bduff@horza` without running it.
        store.selectRunbook(CIWorkerFixture.runbookID)
        guard let remote = store.activeRunbook.remoteHostSession else {
            throw PrototypeError("Missing remoteHostSession on horza")
        }
        let sshPlan = store.terminal.prepareRemoteSession(remote, currentStep: store.selectedStep)
        try expect(sshPlan.body == "ssh bduff@horza" && !sshPlan.sendReturn, "Remote host session must stage ssh without running")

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

    private static func verifyDiskPersistenceAndReset() throws {
        // Respect Bazel's hermetic sandbox TEST_TMPDIR when running under `bazel test`.
        let baseTemp: URL
        if let testTmp = ProcessInfo.processInfo.environment["TEST_TMPDIR"], !testTmp.isEmpty {
            baseTemp = URL(fileURLWithPath: testTmp, isDirectory: true)
        } else {
            baseTemp = FileManager.default.temporaryDirectory
        }
        let tempDir = baseTemp.appendingPathComponent("runbook-prototype-verify-\(UUID().uuidString)", isDirectory: true)
        let stateFile = tempDir.appendingPathComponent("state-v1.json")
        defer { try? FileManager.default.removeItem(at: tempDir) }

        let persistence = RunbookPersistence(backend: .file(stateFile))
        let first = RunbookStore(persistence: persistence, delayScale: 0, autoAdvanceInitialAgent: false)
        first.selectDesign(.splitLanes)
        first.appearance = .dark
        first.terminal.isOpen = true
        first.terminal.setPlacement(.beside, for: .splitLanes)
        first.terminal.putInTerminal(
            rawCommand: "SECRET_TOKEN='never-persist-terminal-buffer'",
            label: "Private command",
            for: first.selectedStep
        )
        first.markUncheckableStepDone(stepID: "api-key-role")
        first.askQuestion(on: "cluster-secrets", question: "Custom persisted question?")

        try expect(FileManager.default.fileExists(atPath: stateFile.path), "Expected state file written to disk")
        let rawSavedJSON = try String(contentsOf: stateFile, encoding: .utf8)
        try expect(!rawSavedJSON.contains("never-persist-terminal-buffer"),
                   "Private terminal commands and output must never be written to saved disk state")

        let relaunched = RunbookStore(persistence: persistence, delayScale: 0, autoAdvanceInitialAgent: false)
        try expect(relaunched.design == .splitLanes, "Persisted design was not restored")
        try expect(relaunched.appearance == .dark, "Persisted appearance was not restored")
        try expect(relaunched.terminal.isOpen, "Persisted terminal open preference was not restored")
        try expect(relaunched.terminal.effectivePlacement(for: .splitLanes) == .beside, "Persisted placement was not restored")
        try expect(relaunched.questions(for: "cluster-secrets").contains(where: { $0.question == "Custom persisted question?" }),
                   "Persisted Q&A was not restored")

        relaunched.resetAllToFreshDefaults()
        try expect(relaunched.design == .inPlace && relaunched.appearance == .light && !relaunched.terminal.isOpen,
                   "Reset did not restore defaults")
    }

    private static func verifyHeadlessRenderingAcrossDesignsAndTerminalPlacements() async throws {
        let store = RunbookStore(delayScale: 0, autoAdvanceInitialAgent: false, liveTerminalEnabled: false)
        store.selectSituation(.needsApproval)
        for (idx, design) in RunbookDesign.allCases.enumerated() {
            store.selectDesign(design)
            store.terminal.isOpen = (idx % 2 == 1)
            if store.terminal.isOpen {
                let place = TerminalPlacement.allCases[idx % TerminalPlacement.allCases.count]
                store.terminal.setPlacement(place, for: design)
            }
            let rep = try await PrototypeCapture.renderRetina(
                RunbookPrototypeScreen(store: store),
                pointSize: NSSize(width: 1_280, height: 820),
                dark: design == .splitLanes,
                scale: 1.0
            )
            try expect(rep.pixelsWide == 1_280 && rep.pixelsHigh == 820, "Unexpected rendered dimensions for \(design.rawValue)")
        }
    }
}
