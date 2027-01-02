import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class WorkCardStatusInvariantTests: XCTestCase {
    private struct Row {
        var task: WorkTask
        var context = WorkCardSnapshotContext(column: .review)
        var actor: String
        var ownerActs = false
    }

    private func card() -> WorkTask {
        WorkTask(id: "popover", productID: "fixture", projectID: nil, kind: "chore",
                 name: "Change", description: "", status: "in_review", priority: "medium",
                 ordinal: nil, prURL: "https://github.com/example/repo/pull/42",
                 deletedAt: nil, createdAt: "", updatedAt: "")
    }

    // Exhaustive switch, rather than a second list of kinds: a new kind
    // cannot compile without declaring its behavior rows here.
    private func rows(for kind: WorkCardStatus.Kind) -> [Row] {
        var task = card()
        switch kind {
        case .ci:
            var rows = [Row(task: task, actor: "No CI run")]
            for (state, actor) in [("success", "No CI action"), ("in_progress", "Boss and the build service"),
                                   ("fail", "Boss and the build service")] {
                task.ciRequiredState = state
                rows.append(Row(task: task, actor: actor))
            }
            task.blockedReason = "ci_failure_exhausted"
            rows.append(Row(task: task, actor: "Waiting on you", ownerActs: true))
            task.hasInProgressCiFixRevision = true
            rows.append(Row(task: task, actor: "Boss and the build service"))
            task.hasInProgressRevision = true
            for (actor, label) in [("human", "Waiting on you"), ("external", "external dependency")] {
                task.inProgressRevisionStatus = StatusReasonSummary(
                    tone: "attention", summary: "Revision is waiting", detail: "", nextActor: actor)
                rows.append(Row(task: task, actor: label, ownerActs: actor == "human"))
            }
            return rows
        case .aiReview:
            var rows = [Row(task: task, actor: "No AI review")]
            for (state, actor, ownerActs) in [
                ("reviewing", "Boss", false), ("review_queued", "Boss", false),
                ("reviewed_all_clear", "No review action", false),
                ("reviewed_clean_pending", "No review action", false),
                ("reviewed_with_findings", "Waiting on you", true),
                ("review_not_required", "Waiting on you", true),
                ("not_reviewed", "No AI review", false), ("stale", "No AI review", false),
            ] {
                task.aiReviewState = state
                rows.append(Row(task: task, actor: actor, ownerActs: ownerActs))
            }
            task.aiReviewState = "not_reviewed"
            task.hasInProgressRevision = true
            task.inProgressRevisionStatus = StatusReasonSummary(
                tone: "attention", summary: "Revision is waiting", detail: "", nextActor: "human")
            rows.append(Row(task: task, actor: "Waiting on you", ownerActs: true))
            task.hasInProgressRevision = false
            task.inProgressRevisionStatus = nil
            task.reviewBlockedCategory = "review_gave_up"
            rows.append(Row(task: task, actor: "Waiting on you", ownerActs: true))
            task.reviewBlockedCategory = nil
            for reason in ["focus_mode", "dispatch_paused"] {
                let runtime = WorkTaskRuntime(workItemID: task.id, executionStatus: "queued",
                    runStatus: nil, executionID: nil, dispatchRetryAt: nil,
                    dispatchWaitReason: reason, dispatchWaitSince: nil)
                rows.append(Row(task: task, context: .init(column: .review, runtime: runtime),
                    actor: "Waiting on you", ownerActs: true))
            }
            task.aiReviewState = "review_queued"
            rows.append(Row(task: task, context: .init(column: .review,
                runtime: WorkTaskRuntime(workItemID: task.id, executionStatus: "queued", runStatus: nil,
                    executionID: nil, dispatchRetryAt: nil, dispatchWaitReason: "focus_mode", dispatchWaitSince: nil)),
                actor: "Waiting on you", ownerActs: true))
            var noPR = card()
            noPR.prURL = nil
            var findings = card()
            findings.aiReviewState = "reviewed_with_findings"
            for held in [noPR, findings] {
                for reason in ["dispatch_paused", "external"] {
                    let runtime = WorkTaskRuntime(workItemID: held.id, executionStatus: "queued",
                        runStatus: nil, executionID: nil, dispatchRetryAt: nil,
                        dispatchWaitReason: reason == "external" ? nil : reason, dispatchWaitSince: nil,
                        nextActor: reason == "external" ? "external" : nil)
                    rows.append(Row(task: held, context: .init(column: .review, runtime: runtime),
                        actor: held.prURL == nil ? "No AI review" : "Waiting on you", ownerActs: held.prURL != nil))
                }
            }
            task.aiReviewState = "reviewed_all_clear"
            rows.append(Row(task: task, context: .init(column: .review,
                runtime: WorkTaskRuntime(workItemID: task.id, executionStatus: nil, runStatus: nil,
                    executionID: nil, dispatchRetryAt: nil, dispatchWaitReason: "focus_mode", dispatchWaitSince: nil)),
                actor: "No review action"))
            return rows
        case .merge:
            return WorkMergePopoverAction.allCases.map { action in
                var task = card()
                switch action {
                case .readReviewFindings: task.aiReviewState = "reviewed_with_findings"
                case .openRevision: task.hasInProgressRevision = true
                case .unpark: task.parkedAt = "1"
                case .unparkProject:
                    task.parkedAt = "1"
                    task.parkedVia = "project:fixture"
                case .startReview, .requestMerge, .openPullRequest, .resumeDispatch: break
                }
                task.mergePopoverStatus = WorkMergePopoverStatus.parse([
                    "summary": "Merge: needs attention", "detail": "The merge needs attention.",
                    "tone": "attention", "next_actor": "human", "next_step": "Waiting on you.",
                    "action": action.rawValue,
                ])
                return Row(task: task, actor: "Waiting on you", ownerActs: true)
            }
        case .worker:
            var rows = [Row(task: task, actor: "No worker"),
                    Row(task: task, context: .init(column: .review,
                        runtime: WorkTaskRuntime(workItemID: task.id, executionStatus: "running",
                            runStatus: "running", executionID: "run", dispatchRetryAt: nil,
                            dispatchWaitReason: nil, dispatchWaitSince: nil)), actor: "worker")]
            for activity in [WorkerActivity.working, .waitingForInput, .terminated] {
                let live = WorkerLiveState(name: "Spock", slotId: 1, runId: "worker", model: "gpt-6",
                    shellPid: 0, lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil, activity: activity,
                    liveStatus: "MODEL EVIDENCE: inspect the changes above", liveStatusAt: nil,
                    recoveryStatus: nil, tmuxHosted: true)
                rows.append(Row(task: task, context: .init(column: .review, liveState: live),
                    actor: activity == .waitingForInput ? "Waiting on you" : activity == .terminated ? "No worker" : "worker",
                    ownerActs: activity == .waitingForInput))
            }
            return rows
        case .revision:
            var rows = [Row(task: task, actor: "No revision")]
            task.hasInProgressRevision = true
            for actor in ["boss", "external", "human"] {
                task.inProgressRevisionStatus = StatusReasonSummary(
                    tone: actor == "boss" ? "progress" : "attention", summary: "Revision is waiting",
                    detail: "MODEL EVIDENCE: inspect the changes above", nextActor: actor)
                rows.append(Row(task: task, actor: actor == "human" ? "Waiting on you" : actor == "external" ? "external dependency" : "Boss",
                                ownerActs: actor == "human"))
            }
            return rows
        }
    }

    func testEveryStatusKindNamesTheActorAndOffersItsOwnerStep() throws {
        for kind in WorkCardStatus.Kind.allCases {
            for row in rows(for: kind) {
                let status = try XCTUnwrap(WorkCardStatus.build(task: row.task, context: row.context).first { $0.id == kind })
                XCTAssertTrue(status.nextStep?.contains(row.actor) == true, "\(kind): \(status)")
                XCTAssertEqual(status.waitsOnPerson, row.ownerActs, "\(kind): \(status)")
                let primary = [status.summary, status.detail, status.nextStep ?? ""].joined(separator: "\n")
                for unshown in ["MODEL EVIDENCE", "changes above", "changes below", "differences below"] {
                    XCTAssertFalse(primary.contains(unshown), "\(kind): \(primary)")
                }
                if row.ownerActs {
                    try StatusPopoverTestSupport.assertOwnerAction(status: status, task: row.task)
                }
            }
        }
    }

    func testBackgroundReviewerOnlyOwnsTheHeldWorkerQuestion() throws {
        for state in ["queued", "evaluating", "awaiting_gatekeeper"] {
            var task = card()
            let baseline = WorkCardStatus.build(task: task, context: .init(column: .review))
            if state == "awaiting_gatekeeper" {
                task.status = "blocked"
                task.blockedReason = state
            } else {
                task.backgroundReviewState = state
            }
            for status in WorkCardStatus.build(task: task, context: .init(column: .review)) {
                if state == "awaiting_gatekeeper" && status.id == .worker {
                    XCTAssertEqual(status.presentationState(task: task, context: .init(column: .review)), .workerQuestionHeld)
                    XCTAssertTrue(status.nextStep?.contains("evaluating the worker's question") == true)
                    XCTAssertFalse(status.waitsOnPerson)
                } else {
                    let before = try XCTUnwrap(baseline.first { $0.id == status.id })
                    XCTAssertEqual(status.nextStep, before.nextStep)
                    XCTAssertEqual(status.mergeAction, before.mergeAction)
                    XCTAssertEqual(status.startAIReviewTarget, before.startAIReviewTarget)
                }
            }
        }
    }

    func testEngineMergeStatusOutranksTheBackgroundReviewer() throws {
        let payloads: [(json: [String: Any], waits: Bool, action: WorkMergePopoverAction?)] = [
            (["summary": "Merge: could not pause merging",
              "detail": "Boss could not withdraw the merge from GitHub.", "tone": "attention",
              "next_actor": "human", "next_step": "Waiting on you.", "action": "open_pull_request"],
             true, .openPullRequest),
            (["summary": "Merge: merged", "detail": "The pull request has been merged.", "tone": "good"],
             false, nil),
        ]
        for payload in payloads {
            for state in ["queued", "evaluating"] {
                var task = card()
                task.backgroundReviewState = state
                task.mergePopoverStatus = WorkMergePopoverStatus.parse(payload.json)
                let status = try XCTUnwrap(WorkCardStatus.build(task: task, context: .init(column: .review))
                    .first { $0.id == .merge })
                XCTAssertFalse(status.nextStep?.contains("background reviewer") == true, "\(state): \(status)")
                XCTAssertEqual(status.summary, payload.json["summary"] as? String)
                XCTAssertEqual(status.waitsOnPerson, payload.waits, "\(state): \(status)")
                XCTAssertEqual(status.mergeAction, payload.action, "\(state): \(status)")
            }
        }
    }

    func testReviewEvidenceIsPreservedOutsideThePrimaryMessage() throws {
        let evidence = "MODEL EVIDENCE: inspect the changes above"
        var task = card()
        task.aiReviewState = "reviewing"
        task.reviewBlockedReason = evidence
        task.ciRequiredState = "fail"
        task.ciFailureClassifications = WorkCiFailureClassification.parseList([[
            "id": "judgment", "check_name": "Build", "job_id": "job", "verdict": "infra",
            "decision": "pending_retry", "matched_signature": "bg_coordinator", "display_summary": evidence,
        ]])
        task.mergePopoverStatus = WorkMergePopoverStatus.parse([
            "summary": "Merge: review needed", "detail": "Review the pull request.", "tone": "attention",
            "details": [evidence],
            "repair_review": ["summary": evidence, "detail": evidence, "items": []],
        ])
        let statuses = WorkCardStatus.build(task: task, context: .init(column: .review))
        for kind in [WorkCardStatus.Kind.aiReview, .merge, .ci] {
            let status = try XCTUnwrap(statuses.first { $0.id == kind })
            XCTAssertFalse(status.summary.contains(evidence))
            XCTAssertFalse(status.detail.contains(evidence))
            XCTAssertTrue(status.findingDetails.contains(evidence))
        }
    }
    func testReviewerRaisedYesSendsTheActionWithoutOpeningAnotherStep() throws {
        _ = NSApplication.shared.perform(NSSelectorFromString("accessibilitySetValue:forAttribute:"),
                                         with: NSNumber(value: true), with: "AXEnhancedUserInterface")
        defer {
            _ = NSApplication.shared.perform(NSSelectorFromString("accessibilitySetValue:forAttribute:"),
                                             with: NSNumber(value: false), with: "AXEnhancedUserInterface")
        }
        var task = card()
        task.operatorQuestion = OperatorQuestion.parse([
            "id": "reviewer-question", "text": "Start the proposed work?",
            "answer_type": ["kind": "yes_no"], "explanation": "", "asked_at": "1790000000",
            "execution_id": "", "provenance": ["gatekeeper_event_id": "reviewer-event", "origin": "raised_by_coordinator"],
        ])
        let snapshot = WorkCardSnapshot.build(task: task, context: .init(column: .review))
        let question = try XCTUnwrap(snapshot.operatorQuestion)
        XCTAssertEqual(question.provenance?.origin, .raisedByCoordinator)
        var answers: [OperatorAnswer] = []
        var openedDetails = false
        let view = OperatorQuestionContent(question: question, style: .summary, itemAnswers: .constant(.init()),
            onAnswer: { answers.append($0) }, onShowDetails: { openedDetails = true })
        let host = NSHostingView(rootView: view.frame(width: 420))
        host.frame = NSRect(x: 0, y: 0, width: 420, height: 400)
        host.layoutSubtreeIfNeeded()
        func findYes(_ object: NSObject) -> NSObject? {
            func property(_ name: String) -> Any? {
                let selector = NSSelectorFromString(name)
                return object.responds(to: selector) ? object.perform(selector)?.takeUnretainedValue() : nil
            }
            if property("accessibilityIdentifier") as? String == "operator-question-yes" { return object }
            for child in property("accessibilityChildren") as? [NSObject] ?? [] {
                if let yes = findYes(child) { return yes }
            }
            return nil
        }
        let yes = try XCTUnwrap(findYes(host))
        _ = yes.perform(NSSelectorFromString("accessibilityPerformPress"))
        XCTAssertEqual(answers.count, 1)
        guard case .some(.yesNo(true)) = answers.first else { return XCTFail("Yes must send the final answer") }
        XCTAssertFalse(openedDetails)
    }

}

@MainActor
enum StatusPopoverTestSupport {
    static func content(status: WorkCardStatus, task: WorkTask) -> WorkCardStatusPopoverContent {
        let model = ChatViewModel(socketPath: "/tmp/boss-status-actions-\(UUID().uuidString).sock")
        let row = WorkBoardCardStatusRow.forNavigator(statuses: [status], task: task, model: model)
        return WorkCardStatusPopoverContent(
            status: status, onRequestMerge: row.onRequestMerge, onFocusAgent: row.onFocusAgent,
            onRevealFindings: row.onRevealFindings, onRevealRevision: row.onRevealRevision,
            onGrantCiFixAttempt: row.onGrantCiFixAttempt, onStartAIReview: row.onStartAIReview,
            mergeActions: row.mergeActions
        )
    }

    static func assertAction(_ title: String, status: WorkCardStatus, task: WorkTask,
                             file: StaticString = #filePath, line: UInt = #line) throws {
        try AccessibilityTestHelpers.withAccessibilityTree {
            let host = NSHostingView(rootView: content(status: status, task: task))
            host.frame = NSRect(x: 0, y: 0, width: 440, height: 800)
            host.layoutSubtreeIfNeeded()
            let control = try XCTUnwrap(AccessibilityTestHelpers.findFirst(in: host) {
                ["AXButton", "AXLink"].contains(AccessibilityTestHelpers.role(of: $0) ?? "")
                    && AccessibilityTestHelpers.label(of: $0) == title
            }, "Missing rendered action \(title): \(status)", file: file, line: line)
            XCTAssertTrue(AccessibilityTestHelpers.isEnabled(control), title, file: file, line: line)
        }
    }

    static func assertOwnerAction(status: WorkCardStatus, task: WorkTask,
                                  file: StaticString = #filePath, line: UInt = #line) throws {
        let title: String
        if let action = status.mergeAction {
            title = action.buttonTitle(retryConflictFix: status.retryConflictFix) ?? "Open pull request"
        } else {
            switch status.id {
            case .ci: title = status.grantCiFixWorkItemID != nil ? "Try again" : "Open checks and builds"
            case .aiReview:
                title = status.startAIReviewTarget != nil ? "Start review"
                    : task.aiReviewState == "reviewed_with_findings" ? "Read findings" : "Open pull request"
            case .revision: title = "Show revisions"
            case .worker: title = "View agent"
            case .merge: return XCTFail("Owner action missing", file: file, line: line)
            }
        }
        try assertAction(title, status: status, task: task, file: file, line: line)
    }
}

@MainActor
final class WorkCardStatusStateTests: XCTestCase {
    private struct Fixture {
        var task = WorkTask(id: "status", productID: "fixture", projectID: nil, kind: "chore",
            name: "Change", description: "", status: "in_review", priority: "medium", ordinal: nil,
            prURL: "https://github.com/example/repo/pull/42", deletedAt: nil, createdAt: "", updatedAt: "")
        var context = WorkCardSnapshotContext(column: .review)
        var kind = WorkCardStatus.Kind.ci
        var actor = "Boss"
        var button: String?
    }

    private func fixture(_ state: WorkCardStatus.NextStepState) -> Fixture {
        var row = Fixture()
        switch state {
        case .merge:
            row.kind = .merge
            row.actor = "Waiting on you"
            row.button = "Request merge"
            row.task.mergePopoverStatus = WorkMergePopoverStatus(summary: "Merge: no conflicts",
                detail: "Request the merge when ready.", tone: "good", nextActor: "human",
                nextStep: "Waiting on you. Request merge when ready.", action: "request_merge")
        case .ciRetry, .ciRetryStarting:
            row.task.ciRequiredState = "fail"
            row.task.blockedReason = "ci_failure_exhausted"
            if state == .ciRetryStarting {
                row.context.ciFailureBadge = CiFailureBadge(state: .exhausted, attemptsUsed: 1, budget: 1, grantRequestID: "grant")
            } else {
                row.actor = "Waiting on you"
                row.button = "Try again"
            }
        case .ciRepairHuman, .ciRepairExternal:
            row.task.ciRequiredState = "fail"
            row.task.hasInProgressCiFixRevision = true
            row.task.hasInProgressRevision = true
            row.task.inProgressRevisionStatus = StatusReasonSummary(tone: "attention", summary: "Revision waiting",
                nextActor: state == .ciRepairHuman ? "human" : "external")
            row.actor = state == .ciRepairHuman ? "Waiting on you" : "external dependency"
            row.button = state == .ciRepairHuman ? "Show revisions" : nil
        case .ciRunning: row.task.ciRequiredState = "in_progress"
        case .ciFailure:
            row.task.ciRequiredState = "fail"
            row.context.ciRepairStatus = "failed"
            row.actor = "Waiting on you"
            row.button = "Open checks and builds"
        case .ciPassed:
            row.task.ciRequiredState = "success"
            row.actor = "No CI action"
        case .ciNone: row.actor = "No CI run"
        case .reviewStart, .reviewStarting:
            row.kind = .aiReview
            row.task.aiReviewState = "review_not_required"
            row.context.aiReviewStartInFlight = state == .reviewStarting
            if state == .reviewStart { row.actor = "Waiting on you"; row.button = "Start review" }
        case .reviewDispatchPaused, .reviewProvider, .reviewPending:
            row.kind = .aiReview
            row.task.aiReviewState = "not_reviewed"
            let reason = state == .reviewDispatchPaused ? "dispatch_paused" : "provider_rate_limit"
            row.context.runtime = WorkTaskRuntime(workItemID: row.task.id, executionStatus: "queued",
                runStatus: nil, executionID: nil, dispatchRetryAt: nil, dispatchWaitReason: reason,
                dispatchWaitSince: nil, dispatchWaitLabel: "Review is waiting",
                nextActor: state == .reviewProvider ? "external" : nil)
            if state == .reviewDispatchPaused { row.actor = "Waiting on you"; row.button = "Resume dispatch" }
            if state == .reviewProvider { row.actor = "review provider" }
        case .reviewRevisionHuman, .reviewRevisionExternal:
            row.kind = .aiReview
            row.task.hasInProgressRevision = true
            row.task.inProgressRevisionStatus = StatusReasonSummary(tone: "attention", summary: "Revision waiting",
                nextActor: state == .reviewRevisionHuman ? "human" : "external")
            row.actor = state == .reviewRevisionHuman ? "Waiting on you" : "external dependency"
            row.button = state == .reviewRevisionHuman ? "Show revisions" : nil
        case .reviewRunning:
            row.kind = .aiReview
            row.task.aiReviewState = "reviewing"
        case .reviewFindings:
            row.kind = .aiReview
            row.task.aiReviewState = "reviewed_with_findings"
            row.actor = "Waiting on you"
            row.button = "Read findings"
        case .reviewFailure:
            row.kind = .aiReview
            row.task.reviewBlockedCategory = "review_gave_up"
            row.actor = "Waiting on you"
            row.button = "Open pull request"
        case .reviewClean:
            row.kind = .aiReview
            row.task.aiReviewState = "reviewed_all_clear"
            row.actor = "No review action"
        case .reviewNone:
            row.kind = .aiReview
            row.actor = "No AI review"
        case .workerHuman, .workerRunning:
            row.kind = .worker
            row.context.liveState = WorkerLiveState(name: "Spock", slotId: 1, runId: "worker", model: "gpt-6",
                shellPid: 0, lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil,
                activity: state == .workerHuman ? .waitingForInput : .working,
                liveStatus: nil, liveStatusAt: nil, recoveryStatus: nil, tmuxHosted: true)
            row.actor = state == .workerHuman ? "Waiting on you" : "worker"
            row.button = state == .workerHuman ? "View agent" : nil
        case .workerNone:
            row.kind = .worker
            row.actor = "No worker"
        case .workerQuestionHeld:
            row.kind = .worker
            row.task.status = "blocked"
            row.task.blockedReason = "awaiting_gatekeeper"
            row.actor = "background reviewer"
        case .revisionHuman, .revisionExternal, .revisionRunning:
            row.kind = .revision
            row.task.hasInProgressRevision = true
            let actor = state == .revisionHuman ? "human" : state == .revisionExternal ? "external" : "boss"
            row.task.inProgressRevisionStatus = StatusReasonSummary(tone: "attention", summary: "Revision waiting", nextActor: actor)
            row.actor = state == .revisionHuman ? "Waiting on you" : state == .revisionExternal ? "external dependency" : "Boss"
            row.button = state == .revisionHuman ? "Show revisions" : nil
        case .revisionNone:
            row.kind = .revision
            row.actor = "No revision"
        }
        return row
    }

    func testEveryPresentationHasAnActorAndItsRenderedAction() throws {
        for state in WorkCardStatus.NextStepState.allCases {
            let row = fixture(state)
            let status = try XCTUnwrap(WorkCardStatus.build(task: row.task, context: row.context).first { $0.id == row.kind })
            XCTAssertEqual(status.presentationState(task: row.task, context: row.context), state)
            XCTAssertTrue(status.nextStep?.contains(row.actor) == true, "\(state): \(status)")
            XCTAssertEqual(status.waitsOnPerson, row.button != nil, "\(state)")
            if let button = row.button {
                XCTAssertTrue(status.nextStep?.lowercased().contains(button.lowercased().replacingOccurrences(of: "the ", with: "")) == true
                    || (button == "Open pull request" && status.nextStep?.contains("Open the pull request") == true), "\(state): \(status)")
                try StatusPopoverTestSupport.assertAction(button, status: status, task: row.task)
            }
        }
    }

    func testEveryReviewPhaseHasABehaviorRow() throws {
        for phase in WorkCardStatus.ReviewPhase.allCases {
            let expected: WorkCardStatus.NextStepState
            switch phase {
            case .clean, .cleanPending: expected = .reviewClean
            case .findings: expected = .reviewFindings
            case .running, .queued: expected = .reviewRunning
            case .notRequired: expected = .reviewStart
            case .stale, .notReviewed, .unknown: expected = .reviewNone
            }
            var row = fixture(expected)
            row.task.aiReviewState = phase.rawValue
            let status = try XCTUnwrap(WorkCardStatus.build(task: row.task, context: row.context).first { $0.id == .aiReview })
            XCTAssertEqual(status.presentationState(task: row.task, context: row.context), expected, "\(phase)")
            if let button = row.button { try StatusPopoverTestSupport.assertAction(button, status: status, task: row.task) }
        }
    }

    func testEveryCIPhaseAndRepairStateHasABehaviorRow() throws {
        for phase in WorkCardStatus.CIPhase.allCases {
            let expected: WorkCardStatus.NextStepState
            switch phase {
            case .passed: expected = .ciPassed
            case .failed, .running: expected = .ciRunning
            case .unknown: expected = .ciNone
            }
            var row = fixture(expected)
            row.task.ciRequiredState = phase.rawValue
            let status = try XCTUnwrap(WorkCardStatus.build(task: row.task, context: row.context).first { $0.id == .ci })
            XCTAssertEqual(status.presentationState(task: row.task, context: row.context), expected, "\(phase)")
        }
        for repair in WorkCardStatus.CIRepairState.allCases {
            let expected: WorkCardStatus.NextStepState
            switch repair {
            case .exhausted: expected = .ciRetry
            case .stopped: expected = .ciFailure
            case .repairing, .undiagnosed: expected = .ciRunning
            }
            var row = fixture(expected)
            row.task.ciRequiredState = "fail"
            if repair == .repairing { row.task.blockedReason = "ci_failure" }
            let status = try XCTUnwrap(WorkCardStatus.build(task: row.task, context: row.context).first { $0.id == .ci })
            XCTAssertEqual(status.presentationState(task: row.task, context: row.context), expected, "\(repair)")
            if let button = row.button { try StatusPopoverTestSupport.assertAction(button, status: status, task: row.task) }
        }
    }

    func testEveryWorkerActivityHasABehaviorRow() throws {
        for activity in WorkerActivity.allCases {
            let expected: WorkCardStatus.NextStepState
            switch activity {
            case .waitingForInput, .waitOverdue, .errored: expected = .workerHuman
            case .terminated: expected = .workerNone
            case .spawning, .working, .waitingOnWork, .idle: expected = .workerRunning
            }
            var row = fixture(.workerRunning)
            row.context.liveState = WorkerLiveState(name: "Spock", slotId: 1, runId: "worker", model: "gpt-6",
                shellPid: 0, lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil, activity: activity,
                liveStatus: nil, liveStatusAt: nil, recoveryStatus: nil, tmuxHosted: true)
            let status = try XCTUnwrap(WorkCardStatus.build(task: row.task, context: row.context).first { $0.id == .worker })
            XCTAssertEqual(status.presentationState(task: row.task, context: row.context), expected, "\(activity)")
            if expected == .workerHuman { try StatusPopoverTestSupport.assertAction("View agent", status: status, task: row.task) }
        }
    }

    func testActiveReviewerPreservesUnrelatedOwnerActions() throws {
        for state in [WorkCardStatus.NextStepState.workerHuman, .ciFailure, .ciRetry, .revisionHuman,
                      .reviewStart, .reviewDispatchPaused, .reviewRevisionHuman] {
            for event in ["queued", "evaluating", "awaiting_gatekeeper"] {
                var row = fixture(state)
                let before = try XCTUnwrap(WorkCardStatus.build(task: row.task, context: row.context).first { $0.id == row.kind })
                if event == "awaiting_gatekeeper" {
                    row.task.status = "blocked"
                    row.task.blockedReason = event
                    if state == .ciRetry { row.task.reviewBlockedCategory = "ci_fix_exhausted" }
                } else { row.task.backgroundReviewState = event }
                let after = try XCTUnwrap(WorkCardStatus.build(task: row.task, context: row.context).first { $0.id == row.kind })
                XCTAssertEqual(after.nextStep, before.nextStep, "\(state), \(event)")
                XCTAssertEqual(after.mergeAction, before.mergeAction)
                XCTAssertEqual(after.startAIReviewTarget, before.startAIReviewTarget)
                XCTAssertTrue(after.waitsOnPerson)
                try StatusPopoverTestSupport.assertAction(try XCTUnwrap(row.button), status: after, task: row.task)
            }
        }
    }
}
