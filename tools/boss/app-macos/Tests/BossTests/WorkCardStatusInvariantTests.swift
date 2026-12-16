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
                    switch kind {
                    case .ci: XCTAssertTrue(status.grantCiFixWorkItemID != nil || status.link != nil)
                    case .aiReview: XCTAssertTrue(status.startAIReviewTarget != nil || status.mergeAction != nil || status.link != nil)
                    case .merge:
                        let action = try XCTUnwrap(status.mergeAction)
                        let model = ChatViewModel(socketPath: "/tmp/boss-popover-actions-\(UUID().uuidString).sock")
                        let renderedRow = WorkBoardCardStatusRow.forNavigator(statuses: [status], task: row.task, model: model)
                        if action == .openPullRequest {
                            XCTAssertNotNil(status.link)
                        } else {
                            XCTAssertNotNil(WorkCardMergeNextStep.offeredButton(status: status, handlers: renderedRow.mergeActions))
                        }
                    case .worker: XCTAssertNotNil(status.workerRunID)
                    case .revision: XCTAssertTrue(row.task.hasInProgressRevision)
                    }
                }
            }
        }
    }

    func testBackgroundReviewerOwnsQueuedEvaluatingAndHeldQuestions() throws {
        for state in ["queued", "evaluating", "awaiting_gatekeeper"] {
            var task = card()
            if state == "awaiting_gatekeeper" {
                task.status = "blocked"
                task.blockedReason = state
            } else {
                task.backgroundReviewState = state
            }
            for status in WorkCardStatus.build(task: task, context: .init(column: .review)) {
                XCTAssertTrue(status.nextStep?.contains("background reviewer is evaluating") == true)
                XCTAssertFalse(status.waitsOnPerson)
                XCTAssertNil(status.mergeAction)
                XCTAssertNil(status.startAIReviewTarget)
                XCTAssertFalse(status.requestMerge)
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
