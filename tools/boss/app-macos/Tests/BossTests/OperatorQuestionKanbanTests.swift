import XCTest
@testable import Boss

/// A task with an engine-projected open question sits in Review / Needs Attention, ordered
/// oldest question first, and can still be answered with Yes/No from the card.
@MainActor
final class OperatorQuestionKanbanTests: XCTestCase {

    // MARK: - Parser

    func testParseTaskDecodesOperatorQuestion() throws {
        let client = EngineClient(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        var payload = basePayload()
        payload["status"] = "blocked"
        payload["blocked_reason"] = "awaiting_operator_answer"
        payload["operator_question"] = [
            "id": "oq_1",
            "text": "Approve bypass of the 30 max file limit (48 needed)?",
            "answer_type": ["kind": "yes_no"],
            "explanation": "Sweeps 48 files.",
            "asked_at": "1790000000",
            "execution_id": "exec_1",
            "run_summary": "Prepared the migration; awaiting permission to expand its scope.",
        ] as [String: Any]

        let task = try XCTUnwrap(client.parseTask(payload))

        let question = try XCTUnwrap(task.operatorQuestion)
        XCTAssertEqual(question.id, "oq_1")
        XCTAssertEqual(question.text, "Approve bypass of the 30 max file limit (48 needed)?")
        XCTAssertEqual(question.answerType, .yesNo)
        XCTAssertEqual(question.explanation, "Sweeps 48 files.")
        XCTAssertEqual(question.askedAt, "1790000000")
        XCTAssertEqual(question.executionID, "exec_1")
        let snapshot = WorkCardSnapshot.build(task: task, context: WorkCardSnapshotContext(column: .review))
        XCTAssertEqual(snapshot.operatorQuestion?.runSummary, "Prepared the migration; awaiting permission to expand its scope.")
        XCTAssertNotEqual(snapshot.operatorQuestion?.runSummary, question.explanation)
    }

    func testParsePerItemQuestionKeepsItemFileDetailAndSubject() throws {
        let client = EngineClient(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        var payload = basePayload()
        payload["status"] = "blocked"
        payload["blocked_reason"] = "awaiting_operator_answer"
        payload["operator_question"] = [
            "id": "oq_scope",
            "text": "2 review findings go beyond what PR #42 set out to do. What should happen to each?",
            "answer_type": [
                "kind": "per_item_choice",
                "items": [
                    ["id": "F1", "label": "Retry loop never backs off", "file": "src/net.rs", "detail": "Suggest exponential backoff."],
                    ["id": "F2", "label": "Plain item"],
                ],
                "choices": ["In scope: add to a revision", "Out of scope: drop", "Separate work: propose a follow-up"],
                "subject": [
                    "pr_number": 42,
                    "pr_url": "https://github.com/o/r/pull/42",
                    "work_item_id": "task_1",
                    "work_item_name": "Rework the importer",
                ],
            ] as [String: Any],
            "explanation": "Held until you decide.",
            "asked_at": "1790000000",
            "execution_id": "exec_1",
        ] as [String: Any]

        let question = try XCTUnwrap(client.parseTask(payload)?.operatorQuestion)

        XCTAssertEqual(question.choiceItems.map(\.id), ["F1", "F2"], "ids stay in data as the answer keys")
        XCTAssertEqual(question.choiceItems[0].label, "Retry loop never backs off")
        XCTAssertEqual(question.choiceItems[0].file, "src/net.rs")
        XCTAssertEqual(question.choiceItems[0].detail, "Suggest exponential backoff.")
        XCTAssertNil(question.choiceItems[1].file)
        XCTAssertNil(question.choiceItems[1].detail)
        let subject = try XCTUnwrap(question.subject)
        XCTAssertEqual(subject.prNumber, 42)
        XCTAssertEqual(subject.prURL, "https://github.com/o/r/pull/42")
        XCTAssertEqual(subject.workItemID, "task_1")
        XCTAssertEqual(subject.workItemName, "Rework the importer")
        XCTAssertEqual(subject.prLabel, "PR #42")
    }

    func testParseScopeDispositionPerFindingItemsAndBulkLabels() throws {
        let client = EngineClient(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        var payload = basePayload()
        payload["status"] = "blocked"
        payload["blocked_reason"] = "awaiting_operator_answer"
        payload["operator_question"] = [
            "id": "oq_scope_disp",
            "text": "Decide whether to leave 2 review findings out of this PR?",
            "answer_type": [
                "kind": "per_item_choice",
                "items": [
                    [
                        "id": "C2",
                        "label": "Full-stack gaps described only in prose",
                        "severity": "high",
                        "summary": "Integration tests skip coordinator RPC routing.",
                        "file": "tools/boss/engine/core/src/coordinator.rs",
                        "evidence": "Partial harness at src/coordinator.rs:42.",
                        "recommendation": "Automatable in this PR.",
                        "recommended_choice": "Fix in this PR",
                        "source_url": "https://github.com/spinyfin/mono/pull/4315",
                        "source_label": "PR #4315 review",
                    ],
                    [
                        "id": "C3",
                        "label": "Production calibration snapshot not performed",
                        "severity": "high",
                        "summary": "Requires live production database metrics.",
                        "evidence": "Sandbox has no production DB access.",
                        "recommendation": "Worker cannot do this: requires production data.",
                        "recommended_choice": "Accept: leave out of this PR",
                        "source_url": "https://github.com/spinyfin/mono/pull/4315#discussion_r987654",
                        "source_label": "Review comment",
                    ],
                ],
                "choices": ["Accept: leave out of this PR", "Fix in this PR"],
                "bulk_labels": ["Accept all", "Fix all"],
                "subject": [
                    "pr_number": 4315,
                    "pr_url": "https://github.com/spinyfin/mono/pull/4315",
                    "work_item_id": "rev_1",
                    "work_item_name": "PR #4315 review findings",
                ],
            ] as [String: Any],
            "explanation": "Review each finding before deciding.",
            "asked_at": "1790000000",
            "execution_id": "exec_1",
        ] as [String: Any]

        let question = try XCTUnwrap(client.parseTask(payload)?.operatorQuestion)
        XCTAssertEqual(question.bulkLabels, ["Accept all", "Fix all"])
        XCTAssertEqual(question.choiceItems.count, 2)
        XCTAssertEqual(question.choiceItems[0].id, "C2")
        XCTAssertEqual(question.choiceItems[0].severity, "high")
        XCTAssertEqual(question.choiceItems[0].summary, "Integration tests skip coordinator RPC routing.")
        XCTAssertEqual(question.choiceItems[0].evidence, "Partial harness at src/coordinator.rs:42.")
        XCTAssertEqual(question.choiceItems[0].recommendation, "Automatable in this PR.")
        XCTAssertEqual(question.choiceItems[0].recommendedChoice, "Fix in this PR")
        XCTAssertEqual(question.choiceItems[0].sourceURL, "https://github.com/spinyfin/mono/pull/4315")
        XCTAssertEqual(question.choiceItems[0].sourceLabel, "PR #4315 review")
        XCTAssertEqual(question.choiceItems[1].sourceLabel, "Review comment")
        XCTAssertEqual(question.choiceItems[1].recommendedChoice, "Accept: leave out of this PR")
    }

    func testParsePerItemQuestionStoredWithoutSubjectOrDetailsStillParses() throws {
        let client = EngineClient(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        var payload = basePayload()
        payload["status"] = "blocked"
        payload["blocked_reason"] = "awaiting_operator_answer"
        payload["operator_question"] = [
            "id": "oq_old",
            "text": "Decide each",
            "answer_type": [
                "kind": "per_item_choice",
                "items": [["id": "F1", "label": "Old label"]],
                "choices": ["In", "Out"],
            ] as [String: Any],
            "explanation": "",
            "asked_at": "1790000000",
            "execution_id": "exec_1",
        ] as [String: Any]

        let question = try XCTUnwrap(client.parseTask(payload)?.operatorQuestion)

        XCTAssertNil(question.subject)
        XCTAssertEqual(question.choiceItems.count, 1)
    }

    func testFileLinkPointsAtPRHeadIncludingUnchangedFiles() throws {
        let subject = OperatorQuestionSubject(prNumber: 42, prURL: "https://github.com/o/r/pull/42")
        let url = try XCTUnwrap(subject.fileURL("src/net.rs"))
        XCTAssertEqual(url.absoluteString, "https://github.com/o/r/blob/refs/pull/42/head/src/net.rs")
        XCTAssertNotNil(subject.fileURL("README.md"))
        XCTAssertNil(subject.fileURL("PR description"))
        XCTAssertNil(subject.fileURL("../secret.rs"))
        XCTAssertNil(subject.fileURL("/tmp/file.rs"))
        XCTAssertNil(OperatorQuestionSubject(prNumber: 42).fileURL("src/net.rs"))
    }

    func testParseTaskWithoutOperatorQuestionDecodesNil() throws {
        let client = EngineClient(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        let task = try XCTUnwrap(client.parseTask(basePayload()))
        XCTAssertNil(task.operatorQuestion)
    }

    /// The card can only answer the kinds it has buttons for, so a question it
    /// cannot answer must not decode into a Needs Attention card nobody can
    /// answer: an unknown kind, or a multiple-choice question whose options
    /// are missing or cannot be rendered as two to six distinct buttons.
    func testParseTaskDropsQuestionWithUnsupportedAnswerType() throws {
        let client = EngineClient(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        let unanswerable: [[String: Any]] = [
            ["kind": "not_a_real_kind"],
            ["kind": "multiple_choice"],
            ["kind": "multiple_choice", "choices": ["only one"]],
            ["kind": "multiple_choice", "choices": ["a", "a"]],
            ["kind": "multiple_choice", "choices": ["a", ""]],
            ["kind": "multiple_choice", "choices": ["a", "b", "c", "d", "e", "f", "g"]],
        ]
        for answerType in unanswerable {
            var payload = basePayload()
            payload["status"] = "blocked"
            payload["blocked_reason"] = "awaiting_operator_answer"
            payload["operator_question"] = [
                "id": "oq_1", "text": "Pick one", "answer_type": answerType,
                "explanation": "", "asked_at": "1790000000", "execution_id": "exec_1",
            ] as [String: Any]
            let task = try XCTUnwrap(client.parseTask(payload))
            XCTAssertNil(task.operatorQuestion, "\(answerType)")
            XCTAssertEqual(task.boardColumn, .backlog, "an unanswerable question falls back to the plain blocked card")
        }
    }

    func testParseTaskDecodesMultipleChoiceQuestionWithItsOptionsInOrder() throws {
        let client = EngineClient(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        var payload = basePayload()
        payload["status"] = "blocked"
        payload["blocked_reason"] = "awaiting_operator_answer"
        payload["operator_question"] = [
            "id": "oq_1",
            "text": "Which rollout should I use?",
            "answer_type": ["kind": "multiple_choice", "choices": ["Gradual", "All at once", "Behind a flag"]],
            "explanation": "The brief allows each.",
            "asked_at": "1790000000",
            "execution_id": "exec_1",
        ] as [String: Any]

        payload["review_section"] = "needs_attention"
        let task = try XCTUnwrap(client.parseTask(payload))

        let question = try XCTUnwrap(task.operatorQuestion)
        XCTAssertEqual(question.answerType, .multipleChoice)
        XCTAssertEqual(question.choices, ["Gradual", "All at once", "Behind a flag"])
        XCTAssertEqual(task.boardColumn, .review, "same Needs Attention routing as the Yes/No question")
        let snapshot = WorkCardSnapshot.build(task: task, context: WorkCardSnapshotContext(column: .review))
        XCTAssertEqual(snapshot.operatorQuestion?.choices, question.choices)
        XCTAssertEqual(OperatorAnswer.multipleChoice("All at once").wirePayload["kind"] as? String, "multiple_choice")
        XCTAssertEqual(OperatorAnswer.multipleChoice("All at once").wirePayload["value"] as? String, "All at once")
    }

    func testMultipleChoiceAnswerRequestEncodingMatchesTheEngineWireShape() throws {
        let client = EngineClient(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        var sent: [[String: Any]] = []
        client.outboundRecorder = { sent.append($0) }

        client.sendAnswerOperatorQuestion(id: "oq_1", answer: .multipleChoice("All at once"))

        let data = try JSONSerialization.data(withJSONObject: try XCTUnwrap(sent.first), options: [.sortedKeys])
        XCTAssertEqual(
            String(decoding: data, as: UTF8.self),
            #"{"answer":{"kind":"multiple_choice","value":"All at once"},"id":"oq_1","type":"answer_operator_question"}"#
        )
    }

    func testConflictMessageNamesTheRecordedChoice() {
        let message = OperatorQuestionFailure.message(from: [
            "code": "conflict", "state": "answered",
            "answer": ["kind": "multiple_choice", "value": "Gradual"],
        ] as [String: Any])
        XCTAssertTrue(message.contains("Recorded answer: Gradual."), message)
    }

    /// A "create a prerequisite task" question reads and routes exactly like
    /// the Yes/No one; the proposal rides along for the full-question sheet.
    func testParseTaskDecodesPrerequisiteTaskQuestion() throws {
        let client = EngineClient(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        var payload = basePayload()
        payload["status"] = "blocked"
        payload["blocked_reason"] = "awaiting_operator_answer"
        payload["operator_question"] = [
            "id": "oq_2",
            "text": "Create prerequisite task 'Fix fixture race'? This task will wait for it.",
            "answer_type": [
                "kind": "create_prerequisite_task",
                "name": "Fix fixture race",
                "brief": "The shared fixture races retention cleanup. Fix it on main.",
            ] as [String: Any],
            "explanation": "CI cannot go green until the fixture is fixed.",
            "asked_at": "1790000000",
            "execution_id": "exec_1",
        ] as [String: Any]

        payload["review_section"] = "needs_attention"
        let task = try XCTUnwrap(client.parseTask(payload))

        let question = try XCTUnwrap(task.operatorQuestion)
        XCTAssertEqual(question.answerType, .createPrerequisiteTask)
        XCTAssertEqual(question.prerequisiteTask?.name, "Fix fixture race")
        XCTAssertEqual(question.prerequisiteTask?.brief, "The shared fixture races retention cleanup. Fix it on main.")
        XCTAssertEqual(task.boardColumn, .review, "same Needs Attention routing as the Yes/No question")
        let snapshot = WorkCardSnapshot.build(task: task, context: WorkCardSnapshotContext(column: .review))
        XCTAssertEqual(snapshot.operatorQuestion?.text, question.text)
        XCTAssertEqual(snapshot.operatorQuestion?.prerequisiteTask, question.prerequisiteTask)
        // The answer is the same Yes/No wire object.
        XCTAssertEqual(OperatorAnswer.yesNo(true).wirePayload["kind"] as? String, "yes_no")
    }

    func testParseTaskDecodesLinkPrerequisiteQuestionWithTheExistingTask() throws {
        let client = EngineClient(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        var payload = basePayload()
        payload["status"] = "blocked"
        payload["blocked_reason"] = "awaiting_operator_answer"
        payload["operator_question"] = [
            "id": "oq_link",
            "text": "Wait for 'Land the wiring' (acme/widget#9)? This task will wait for it.",
            "answer_type": [
                "kind": "link_prerequisite_task",
                "existing_pr": "https://github.com/acme/widget/pull/9",
                "work_item_id": "task_abc",
                "name": "Land the wiring",
                "pr_url": "https://github.com/acme/widget/pull/9",
            ] as [String: Any],
            "explanation": "The other change is already in review.",
            "asked_at": "1790000000",
            "execution_id": "exec_1",
        ] as [String: Any]

        payload["review_section"] = "needs_attention"
        let task = try XCTUnwrap(client.parseTask(payload))
        let question = try XCTUnwrap(task.operatorQuestion)
        XCTAssertEqual(question.answerType, .linkPrerequisiteTask)
        XCTAssertEqual(question.prerequisiteTask?.name, "Land the wiring")
        XCTAssertEqual(question.prerequisiteTask?.brief, "")
        XCTAssertEqual(question.prerequisiteTask?.pullRequest, "https://github.com/acme/widget/pull/9")
        XCTAssertEqual(question.prerequisiteTask?.existing, true)
        XCTAssertEqual(task.boardColumn, .review)
        let snapshot = WorkCardSnapshot.build(task: task, context: WorkCardSnapshotContext(column: .review))
        XCTAssertEqual(snapshot.operatorQuestion?.prerequisiteTask, question.prerequisiteTask)
        XCTAssertEqual(OperatorAnswer.yesNo(true).wirePayload["kind"] as? String, "yes_no")
    }

    /// The engine names the two answers of a split-vs-bypass question; the app
    /// carries those names to the card verbatim and attaches no meaning to them.
    func testParseTaskCarriesTheEnginesOptionNamesToTheCard() throws {
        let client = EngineClient(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        func parsed(labels: Any?) throws -> WorkTask {
            var answerType: [String: Any] = [
                "kind": "create_prerequisite_task",
                "name": "Extract the first capability",
                "brief": "Land the first capability as its own PR.",
                "file_count_bypass": ["files": 48, "limit": 30],
            ]
            if let labels { answerType["option_labels"] = labels }
            var payload = basePayload()
            payload["status"] = "blocked"
            payload["blocked_reason"] = "awaiting_operator_answer"
            payload["operator_question"] = [
                "id": "oq_split",
                "text": "Split this 48-file change (limit 30) by landing 'Extract the first capability' first, or bypass the limit and keep it in one PR?",
                "answer_type": answerType,
                "explanation": "Context:\nToo big.\nSplit:\nLand the first PR.\nBypass limit:\nKeep one PR.\nRecommendation:\nI recommend Bypass limit because it is one unit.",
                "asked_at": "1790000000",
                "execution_id": "exec_1",
            ] as [String: Any]
            return try XCTUnwrap(client.parseTask(payload))
        }

        let named = try XCTUnwrap(parsed(labels: ["yes": "Split", "no": "Bypass limit"]).operatorQuestion)
        XCTAssertEqual(named.optionLabels, AnswerOptionLabels(yes: "Split", no: "Bypass limit"))
        let snapshot = WorkCardSnapshot.build(
            task: try parsed(labels: ["yes": "Split", "no": "Bypass limit"]),
            context: WorkCardSnapshotContext(column: .review)
        )
        XCTAssertEqual(snapshot.operatorQuestion?.optionLabels, AnswerOptionLabels(yes: "Split", no: "Bypass limit"))

        // A question stored before options were named keeps Yes / No, and so
        // does one whose names are unusable; both stay answerable.
        for labels: Any? in [nil, ["yes": "Split"], ["yes": "Same", "no": "Same"], ["yes": "", "no": "No"], "Split"] {
            let question = try XCTUnwrap(parsed(labels: labels).operatorQuestion)
            XCTAssertNil(question.optionLabels, "\(String(describing: labels))")
            XCTAssertEqual(question.answerType, .createPrerequisiteTask)
        }
        // Both buttons answer with the same wire object a Yes/No question uses.
        XCTAssertEqual(OperatorAnswer.yesNo(false).wirePayload["value"] as? Bool, false)
    }

    /// A proposal with no name or brief cannot be displayed in the
    /// full-question sheet, so it falls back to the plain blocked card.
    func testParseTaskDropsPrerequisiteQuestionMissingItsProposal() throws {
        let client = EngineClient(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        var payload = basePayload()
        payload["status"] = "blocked"
        payload["blocked_reason"] = "awaiting_operator_answer"
        payload["operator_question"] = [
            "id": "oq_2",
            "text": "Create prerequisite task 'X'? This task will wait for it.",
            "answer_type": ["kind": "create_prerequisite_task", "name": "X"] as [String: Any],
            "explanation": "",
            "asked_at": "1790000000",
            "execution_id": "exec_1",
        ] as [String: Any]

        let task = try XCTUnwrap(client.parseTask(payload))

        XCTAssertNil(task.operatorQuestion)
        XCTAssertEqual(task.boardColumn, .backlog)
    }

    // MARK: - boardColumn routing

    func testBlockedAwaitingAnswerWithQuestionRoutesToReview() {
        let task = makeTask(status: "blocked", reason: "awaiting_operator_answer", question: makeQuestion())
        XCTAssertEqual(task.boardColumn, .review)
    }

    func testBlockedAwaitingAnswerReasonWithoutQuestionDoesNotRouteToDoing() {
        let task = makeTask(status: "blocked", reason: "awaiting_operator_answer", question: nil)
        XCTAssertEqual(task.boardColumn, .backlog)
    }

    /// An open question can accompany any stored task status.
    func testOpenQuestionOnTodoTaskUsesEngineReviewPlacement() {
        let task = makeTask(status: "todo", reason: "awaiting_operator_answer", question: makeQuestion())
        XCTAssertEqual(task.boardColumn, .review)
    }

    func testOpenQuestionWithOtherBlockedReasonUsesEngineReviewPlacement() {
        let task = makeTask(status: "blocked", reason: "worker_failed", question: makeQuestion())
        XCTAssertEqual(task.boardColumn, .review)
    }

    func testReviewPhaseBlockedStillRoutesToReview() {
        let task = makeTask(status: "blocked", reason: "merge_conflict", question: nil)
        XCTAssertEqual(task.boardColumn, .review)
    }

    func testBlockedBadgeLabelsNeedsAnswer() {
        XCTAssertEqual(WorkBlockedBadge.label(forReason: "awaiting_operator_answer"), "Needs Answer")
        let task = makeTask(status: "blocked", reason: "awaiting_operator_answer", question: makeQuestion())
        XCTAssertEqual(WorkBlockedBadge.badgeText(for: task), "Needs Answer")
        // The tooltip carries `blocked_detail` — the question text.
        XCTAssertEqual(
            WorkBlockedBadge.badgeTooltip(for: task),
            "Approve bypass of the 30 max file limit (48 needed)?"
        )
    }

    // MARK: - needsAttentionSection

    func testNeedsAttentionSectionIsNilForEmptyItems() {
        XCTAssertNil(ChatViewModel.needsAttentionSection(items: []))
    }

    func testNeedsAttentionSectionShapeAndDecisionCount() throws {
        let one = try XCTUnwrap(ChatViewModel.needsAttentionSection(items: [awaiting(id: "task_a")]))
        XCTAssertEqual(one.id, "review-needs_attention")
        XCTAssertEqual(one.title, "Needs Attention")
        XCTAssertTrue(one.isCollapsible)
        XCTAssertTrue(one.defaultExpanded)
        XCTAssertNil(one.groupKey)
        XCTAssertEqual(one.countLabel, "1 decision waiting")
        let two = try XCTUnwrap(ChatViewModel.needsAttentionSection(items: [awaiting(id: "task_a"), awaiting(id: "task_b")]))
        XCTAssertEqual(two.countLabel, "2 decisions waiting")
    }

    func testNeedsAttentionSectionOrdersOldestQuestionFirst() throws {
        let newest = awaiting(id: "task_a", askedAt: "1790000300")
        let oldest = awaiting(id: "task_c", askedAt: "1790000100")
        let middle = awaiting(id: "task_b", askedAt: "1790000200")

        let section = try XCTUnwrap(ChatViewModel.needsAttentionSection(items: [newest, oldest, middle]))

        XCTAssertEqual(section.items.map(\.id), ["task_c", "task_b", "task_a"])
    }

    func testNeedsAttentionSectionComparesInstantsAcrossTimestampFormats() throws {
        // 2026-10-05T00:00:00Z is epoch 1791158400; the RFC 3339 row is
        // earlier than the epoch row despite sorting later as a string.
        let epoch = awaiting(id: "task_a", askedAt: "1791158500")
        let rfc = awaiting(id: "task_b", askedAt: "2026-10-05T00:00:00Z")

        let section = try XCTUnwrap(ChatViewModel.needsAttentionSection(items: [epoch, rfc]))

        XCTAssertEqual(section.items.map(\.id), ["task_b", "task_a"])
    }

    func testNeedsAttentionSectionBreaksTiesAndSortsUnparseableLastByTaskID() throws {
        let tieB = awaiting(id: "task_b", askedAt: "1790000100")
        let tieA = awaiting(id: "task_a", askedAt: "1790000100")
        let garbage = awaiting(id: "task_0", askedAt: "not-a-time")

        let section = try XCTUnwrap(ChatViewModel.needsAttentionSection(items: [garbage, tieB, tieA]))

        XCTAssertEqual(section.items.map(\.id), ["task_a", "task_b", "task_0"])
    }

    func testNeedsAttentionPlacesActionableHumanTasksAfterQuestionsWithoutDuplicates() throws {
        func human(id: String, status: String, createdAt: String, actionable: Bool) -> WorkTask {
            var task = makeTask(id: id, status: status, reason: nil, question: nil)
            task.humanDriven = true
            task.createdAt = createdAt
            task.reviewSection = actionable ? .needsAttention : nil
            task.reviewSectionReported = true
            task.navigator = NavigatorProjection.parse([
                "version": 1,
                "root_task_id": id,
                "root": [
                    "section": actionable ? "needs_attention" : "backlog",
                    "sort_key": actionable ? "2|002|\(id)" : "3|001|\(id)",
                    "default_detail": "activity",
                    "reason": actionable
                        ? (["type": "human", "action": "human_task"] as [String: Any])
                        : (["type": "waiting", "wait": ["kind": "human_work"]] as [String: Any]),
                    "reason_label": actionable ? "Your task" : "Human work",
                    "revisions": ["open": 0, "total": 0],
                    "actions": actionable
                        ? [["type": "attention", "attention_id": "human_task:\(id)", "kind": "human_task", "task_id": id]]
                        : [],
                ] as [String: Any],
            ])
            return task
        }

        let q = awaiting(id: "task_q", askedAt: "1790000100")
        let waiting = human(id: "task_wait", status: "todo", createdAt: "2026-10-01T00:00:00Z", actionable: false)
        let readyTodo = human(id: "task_ready", status: "todo", createdAt: "2026-10-06T00:00:00Z", actionable: true)
        let readyActive = human(id: "task_active_human", status: "active", createdAt: "2026-10-07T00:00:00Z", actionable: true)

        let model = makeModel()
        model.choresByProductID = ["prod_test": [waiting, readyActive, q, readyTodo]]

        let reviewItems = model.workSections(in: .review).flatMap(\.items).map(\.id)
        XCTAssertEqual(reviewItems, ["task_q", "task_ready", "task_active_human"])
        XCTAssertEqual(model.workItems(in: .backlog).map(\.id), ["task_wait"])
        XCTAssertTrue(model.workItems(in: .doing).isEmpty)

        let mixed = try XCTUnwrap(ChatViewModel.needsAttentionSection(items: [readyActive, readyTodo, q]))
        XCTAssertEqual(mixed.countLabel, "1 decision, 2 tasks")
        let humanOnly = try XCTUnwrap(ChatViewModel.needsAttentionSection(items: [readyActive, readyTodo]))
        XCTAssertEqual(humanOnly.countLabel, "2 tasks")
        XCTAssertEqual(model.navigatorSection(for: readyTodo), .needsAttention)
        XCTAssertEqual(model.navigatorSection(for: readyActive), .needsAttention)
        XCTAssertEqual(model.navigatorSection(for: waiting), .backlog)
    }

    func testNeedsAttentionSortsHumanTasksByPriorityBeforeCreationDate() throws {
        func human(id: String, priority: String, createdAt: String) -> WorkTask {
            var task = WorkTask(
                id: id,
                productID: "prod_test",
                projectID: nil,
                kind: "chore",
                name: id,
                description: "",
                status: "todo",
                priority: priority,
                ordinal: nil,
                prURL: nil,
                deletedAt: nil,
                createdAt: createdAt,
                updatedAt: createdAt,
                autostart: false
            )
            task.humanDriven = true
            task.reviewSection = .needsAttention
            task.reviewSectionReported = true
            return task
        }

        let olderLow = human(id: "low_old", priority: "low", createdAt: "2026-10-01T00:00:00Z")
        let olderMedium = human(id: "med_old", priority: "medium", createdAt: "2026-10-02T00:00:00Z")
        let newerMedium = human(id: "med_new", priority: "medium", createdAt: "2026-10-03T00:00:00Z")
        let newerHigh = human(id: "high_new", priority: "high", createdAt: "2026-10-04T00:00:00Z")
        let newestCritical = human(id: "crit_new", priority: "critical", createdAt: "2026-10-05T00:00:00Z")

        let section = try XCTUnwrap(
            ChatViewModel.needsAttentionSection(items: [olderLow, newerMedium, newerHigh, olderMedium, newestCritical])
        )
        XCTAssertEqual(
            section.items.map(\.id),
            ["crit_new", "high_new", "med_old", "med_new", "low_old"]
        )
    }

    // MARK: - workSections(in: .doing)

    func testDoingFlatGroupingSplitsQuestionsFromOtherCardsWithoutWorkers() {
        let model = makeModel()
        model.choresByProductID = ["prod_test": [
            awaiting(id: "task_q"),
            makeTask(id: "task_active", status: "active", reason: nil, question: nil),
        ]]

        let sections = model.workSections(in: .doing)

        XCTAssertEqual(sections.map(\.title), ["Queued"])
        XCTAssertEqual(sections[0].items.map(\.id), ["task_active"])
        XCTAssertEqual(model.workSections(in: .review).flatMap(\.items).map(\.id), ["task_q"])
    }

    func testOrdinaryDoingCardWithoutWorkerRendersQueued() {
        let model = makeModel()
        model.choresByProductID = ["prod_test": [
            makeTask(id: "task_active", status: "active", reason: nil, question: nil),
            makeTask(id: "task_noq", status: "blocked", reason: "awaiting_operator_answer", question: nil),
        ]]

        let sections = model.workSections(in: .doing)

        XCTAssertEqual(sections.map(\.title), ["Queued"])
        XCTAssertEqual(sections.flatMap(\.items).map(\.id), ["task_active"])
    }

    func testDoingWithOnlyAQuestionMovesItToReview() {
        let model = makeModel()
        model.choresByProductID = ["prod_test": [awaiting(id: "task_q")]]

        let sections = model.workSections(in: .doing)

        XCTAssertTrue(sections.isEmpty)
        XCTAssertEqual(model.workSections(in: .review).map(\.title), ["Needs Attention"])
    }

    func testDoingProjectGroupingStillSplitsQuestionsFromOtherCardsWithoutWorkers() {
        let model = makeModel()
        model.workBoardGrouping = .project
        model.choresByProductID = ["prod_test": [
            makeTask(id: "task_active", status: "active", reason: nil, question: nil),
            awaiting(id: "task_q"),
        ]]

        let sections = model.workSections(in: .doing)

        XCTAssertEqual(sections.map(\.title), ["Queued"])
        XCTAssertEqual(sections.flatMap(\.items).map(\.id), ["task_active"], "question cards are in Review")
    }

    func testBoardGroupIsNilForDoingCards() {
        let model = makeModel()
        let task = awaiting(id: "task_q")
        let active = makeTask(id: "task_active", status: "active", reason: nil, question: nil)
        model.choresByProductID = ["prod_test": [task, active]]

        XCTAssertNil(model.boardGroup(for: task))
        XCTAssertNil(model.boardGroup(for: active))
    }

    // MARK: - Wire

    func testDismissQuestionSendsNoAnswerAndSettlesFromEngineUpdate() {
        let model = makeModel()
        model.engine.simulateConnectedForTesting = true
        let task = awaiting(id: "task_q")
        model.choresByProductID = ["prod_test": [task]]
        var sent: [[String: Any]] = []
        model.engine.outboundRecorder = { sent.append($0) }
        XCTAssertTrue(model.dismissOperatorQuestion(for: task))
        XCTAssertEqual(sent.count, 1)
        XCTAssertEqual(sent[0]["type"] as? String, "dismiss_operator_question")
        XCTAssertEqual(sent[0]["id"] as? String, task.operatorQuestion?.id)
        XCTAssertNil(sent[0]["answer"])
        XCTAssertFalse(model.answerOperatorQuestion(for: task, answer: .yesNo(true)))
        XCTAssertFalse(model.dismissOperatorQuestion(for: task))

        var dismissed = task
        dismissed.blockedReason = "question_dismissed"
        dismissed.operatorQuestion = nil
        dismissed.reviewSection = nil
        model.applyEventForTest(.workItemUpdated(item: .chore(dismissed)))
        XCTAssertNil(model.operatorAnswerInFlightByTaskID[task.id])
        XCTAssertEqual(WorkBlockedBadge.label(forReason: dismissed.blockedReason!), "Question Dismissed")
    }

    func testDismissWhileDisconnectedIsSavedForExplicitRetry() {
        let model = makeModel()
        let task = awaiting(id: "task_q")
        model.isConnected = false
        XCTAssertFalse(model.dismissOperatorQuestion(for: task))
        XCTAssertTrue(model.engine.hasUnsentAction(kind: "dismiss_operator_question"))
        XCTAssertEqual(model.operatorAnswerErrorByTaskID[task.id], "Dismissal saved. Use Retry after reconnecting to send it.")
    }

    func testAnswerOperatorQuestionRequestEncoding() throws {
        let client = EngineClient(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        var sent: [[String: Any]] = []
        client.outboundRecorder = { sent.append($0) }

        client.sendAnswerOperatorQuestion(id: "oq_1", answer: .yesNo(true))
        client.sendAnswerOperatorQuestion(id: "task_9", answer: .yesNo(false))

        XCTAssertEqual(sent.count, 2)
        for payload in sent {
            XCTAssertEqual(payload["type"] as? String, "answer_operator_question")
        }
        XCTAssertEqual(sent[0]["id"] as? String, "oq_1")
        let yes = try XCTUnwrap(sent[0]["answer"] as? [String: Any])
        XCTAssertEqual(yes["kind"] as? String, "yes_no")
        XCTAssertEqual(yes["value"] as? Bool, true)
        XCTAssertEqual(sent[1]["id"] as? String, "task_9")
        let no = try XCTUnwrap(sent[1]["answer"] as? [String: Any])
        XCTAssertEqual(no["value"] as? Bool, false)

        // The exact JSON the engine's serde `OperatorAnswer` accepts.
        let data = try JSONSerialization.data(withJSONObject: sent[0], options: [.sortedKeys])
        XCTAssertEqual(
            String(decoding: data, as: UTF8.self),
            #"{"answer":{"kind":"yes_no","value":true},"id":"oq_1","type":"answer_operator_question"}"#
        )
    }

    func testOperatorQuestionErrorEventCarriesTheRefusalAndRequestID() {
        let client = EngineClient(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        let delivered = expectation(description: "operator_question_error delivered")
        client.onEvent = { event in
            guard case .operatorQuestionError(let message, let requestId) = event else {
                XCTFail("expected operatorQuestionError, got \(event)")
                return
            }
            XCTAssertEqual(requestId, "req-1")
            XCTAssertEqual(
                message,
                "This question can no longer be answered (it was answered). Recorded answer: Yes."
            )
            delivered.fulfill()
        }

        client.consumeLineForTesting("""
        {"request_id":"req-1","payload":{"type":"operator_question_error","error":{"code":"conflict","state":"answered","answer":{"kind":"yes_no","value":true}}}}
        """)

        wait(for: [delivered], timeout: 2)
    }

    func testOperatorQuestionFailureMessages() {
        XCTAssertEqual(
            OperatorQuestionFailure.message(from: ["code": "not_found"]),
            "This question no longer exists."
        )
        XCTAssertEqual(
            OperatorQuestionFailure.message(from: ["code": "validation_failed", "message": "kind mismatch"]),
            "The engine rejected the answer: kind mismatch"
        )
        XCTAssertEqual(OperatorQuestionFailure.message(from: nil), "The engine refused the answer.")
    }

    // MARK: - Answer flow (view model)

    func testAnswerIsRefusedWithoutAnOpenQuestion() {
        let model = makeModel()
        let plain = makeTask(id: "task_plain", status: "blocked", reason: "worker_failed", question: nil)

        XCTAssertFalse(model.answerOperatorQuestion(for: plain, answer: .yesNo(true)))
        XCTAssertTrue(model.operatorAnswerInFlightByTaskID.isEmpty)
    }

    func testAnswerWhileDisconnectedIsSavedForExplicitRetry() {
        let model = makeModel()
        let task = awaiting(id: "task_q")
        model.isConnected = false

        XCTAssertFalse(model.answerOperatorQuestion(for: task, answer: .yesNo(true)))

        XCTAssertEqual(
            model.operatorAnswerErrorByTaskID["task_q"],
            "Answer saved. Use Retry after reconnecting to send it."
        )
        XCTAssertTrue(model.engine.hasUnsentAction(kind: "answer_operator_question"))
        XCTAssertTrue(model.hasUnsentActions)
        XCTAssertNil(model.operatorAnswerInFlightByTaskID["task_q"])
    }

    func testSecondClickIsIgnoredWhileAnAnswerIsInFlight() {
        let model = makeModel()
        let task = awaiting(id: "task_q")
        model.isConnected = true
        model.operatorAnswerInFlightByTaskID["task_q"] = "req-1"
        var sent = 0
        model.engine.outboundRecorder = { _ in sent += 1 }

        XCTAssertFalse(model.answerOperatorQuestion(for: task, answer: .yesNo(false)))

        XCTAssertEqual(sent, 0)
    }

    func testRefusalReEnablesTheCardAndShowsWhy() {
        let model = makeModel()
        model.operatorAnswerInFlightByTaskID["task_q"] = "req-1"

        model.handleOperatorQuestionError(message: "This question no longer exists.", requestId: "req-1")

        XCTAssertNil(model.operatorAnswerInFlightByTaskID["task_q"])
        XCTAssertEqual(model.operatorAnswerErrorByTaskID["task_q"], "This question no longer exists.")
    }

    func testDeclaredIncompleteEditOpensOnlyAfterEngineConfirmsTheHold() {
        let model = makeModel()
        // Opening the editor persists the view mode, which later tests read.
        defer { model.setWorkViewMode(.kanban) }
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        var task = awaiting(id: "task_q")
        task.operatorQuestion = OperatorQuestion(
            id: "oq_incomplete_test", text: "What should happen next?", answerType: .multipleChoice,
            explanation: "The worker needs a scope decision.", askedAt: "1790000000", executionID: "exec_1",
            choices: ["Re-run as is", "Edit brief and re-run", "Park"])
        model.choresByProductID = ["prod_test": [task]]
        XCTAssertTrue(model.answerOperatorQuestion(for: task, answer: .multipleChoice("Edit brief and re-run")))
        XCTAssertFalse(model.navigatorBriefIsEditing(task.id))

        var editing = task
        editing.operatorQuestion = nil
        editing.blockedReason = "awaiting_brief_edit"
        editing.reviewSection = nil
        model.applyEventForTest(.workItemUpdated(item: .chore(editing)))

        XCTAssertTrue(model.navigatorBriefIsEditing(task.id))
        XCTAssertEqual(model.navigatorBriefText(for: editing), task.description)
        XCTAssertNil(model.operatorAnswerInFlightByTaskID[task.id])

        var requests: [[String: Any]] = []
        model.engine.outboundRecorder = { requests.append($0) }
        model.cancelNavigatorBriefEdit(editing)
        XCTAssertEqual(requests.last?["type"] as? String, "update_work_item")
        XCTAssertEqual(requests.last?["patch"] as? [String: String], ["description": task.description])
    }

    func testWorkItemUpdatedSettlesTheInFlightAnswer() {
        let model = makeModel()
        let task = awaiting(id: "task_q")
        model.choresByProductID = ["prod_test": [task]]
        model.operatorAnswerInFlightByTaskID["task_q"] = "req-1"
        model.operatorAnswerErrorByTaskID["task_q"] = "stale"

        var answered = task
        answered.status = "todo"
        answered.blockedReason = nil
        answered.operatorQuestion = nil
        answered.reviewSection = nil
        answered.autostart = true
        model.applyEventForTest(.workItemUpdated(item: .chore(answered)))

        XCTAssertNil(model.operatorAnswerInFlightByTaskID["task_q"])
        XCTAssertNil(model.operatorAnswerErrorByTaskID["task_q"])
        XCTAssertEqual(model.task(withID: "task_q")?.boardColumn, .doing)
        XCTAssertEqual(model.workSections(in: .doing).map(\.title), ["Queued"])
    }

    func testBoardApplySettlesAnAnswerForAQuestionAnotherItemOwns() {
        let model = makeModel()
        let card = awaiting(id: "task_pr")
        model.choresByProductID = ["prod_test": [card]]
        model.operatorAnswerInFlightByTaskID["task_pr"] = "req-1"
        model.beginOperatorAnswerTiming(taskID: "task_pr", questionID: "oq_1", requestID: "req-1", isDismissal: false)

        model.reconcileOperatorAnswers(from: [card])
        XCTAssertEqual(model.operatorAnswerInFlightByTaskID["task_pr"], "req-1", "the question is still open")

        var cleared = card
        cleared.operatorQuestion = nil
        model.choresByProductID = ["prod_test": [cleared]]
        model.reconcileOperatorAnswers(from: [cleared])
        XCTAssertNil(model.operatorAnswerInFlightByTaskID["task_pr"])
    }

    /// The click-to-board path on the app side: the engine's reply alone moves
    /// the card, in the same main-actor turn it arrives in. It must not wait
    /// for the coalesced board refetch or any timer.
    func testAnswerReplyMovesTheCardWithoutWaitingForARefetch() throws {
        let model = makeModel()
        model.engine.simulateConnectedForTesting = true
        let task = awaiting(id: "task_q")
        model.choresByProductID = ["prod_test": [task]]
        var sent: [[String: Any]] = []
        model.engine.outboundRecorder = { sent.append($0) }
        XCTAssertEqual(model.workSections(in: .review).map(\.title), ["Needs Attention"])

        let clicked = ContinuousClock.now
        XCTAssertTrue(model.answerOperatorQuestion(for: task, answer: .yesNo(true)))
        let timing = try XCTUnwrap(model.operatorAnswerTimingByTaskID["task_q"])
        XCTAssertEqual(timing.questionID, "oq_1")
        XCTAssertEqual(timing.requestID, model.operatorAnswerInFlightByTaskID["task_q"])
        XCTAssertNil(timing.replyAppliedAt)

        var answered = task
        answered.status = "todo"
        answered.blockedReason = nil
        answered.blockedDetail = nil
        answered.operatorQuestion = nil
        answered.reviewSection = nil
        answered.autostart = true
        model.applyEventForTest(.workItemUpdated(item: .chore(answered)))

        // No await between the reply and these reads: nothing is deferred.
        let sections = model.workSections(in: .doing)
        let elapsed = clicked.duration(to: .now)
        XCTAssertEqual(sections.map(\.title), ["Queued"])
        XCTAssertEqual(sections[0].items.map(\.id), ["task_q"])
        let snapshot = WorkCardSnapshot.build(
            task: try XCTUnwrap(model.task(withID: "task_q")), context: WorkCardSnapshotContext(column: .doing))
        XCTAssertNil(WorkBoardCardOperatorQuestionSlice(snapshot: snapshot))
        XCTAssertNil(model.operatorAnswerInFlightByTaskID["task_q"])
        XCTAssertLessThan(elapsed, .milliseconds(300))
        XCTAssertEqual(sent.compactMap { $0["type"] as? String }, ["answer_operator_question"],
            "the card moved on the reply alone: no board refetch was needed")
        XCTAssertTrue(model.pendingWorkTreeRefetchTasks.isEmpty)

        // The reply hop is recorded; the card reporting it repainted ends the timing.
        XCTAssertNotNil(model.operatorAnswerTimingByTaskID["task_q"]?.replyAppliedAt)
        model.recordOperatorQuestionCardCleared(taskID: "task_q")
        XCTAssertNil(model.operatorAnswerTimingByTaskID["task_q"])
    }

    func testQuestionBlockLeavingTheViewBeforeTheReplyDoesNotEndTheTiming() {
        let model = makeModel()
        model.engine.simulateConnectedForTesting = true
        let task = awaiting(id: "task_q")
        model.choresByProductID = ["prod_test": [task]]
        XCTAssertTrue(model.answerOperatorQuestion(for: task, answer: .yesNo(true)))

        // Scrolled off screen while the question is still open.
        model.recordOperatorQuestionCardCleared(taskID: "task_q")
        XCTAssertNotNil(model.operatorAnswerTimingByTaskID["task_q"])

        model.handleOperatorQuestionError(
            message: "This question no longer exists.",
            requestId: model.operatorAnswerInFlightByTaskID["task_q"])
        XCTAssertNil(model.operatorAnswerTimingByTaskID["task_q"], "a refusal has no repaint to wait for")
    }

    func testUnrelatedUpdateKeepsAnswerPendingUntilItsRefusalArrives() {
        let model = makeModel()
        let task = awaiting(id: "task_q")
        model.choresByProductID = ["prod_test": [task]]
        model.isConnected = true
        model.operatorAnswerInFlightByTaskID[task.id] = "req-1"
        var updated = task
        updated.name = "Renamed while answering"
        model.applyEventForTest(.workItemUpdated(item: .chore(updated)))

        XCTAssertEqual(model.operatorAnswerInFlightByTaskID[task.id], "req-1")
        XCTAssertFalse(model.answerOperatorQuestion(for: updated, answer: .yesNo(false)))
        model.applyEventForTest(.operatorQuestionError(message: "Answer refused", requestId: "req-1"))
        XCTAssertEqual(model.operatorAnswerErrorByTaskID[task.id], "Answer refused")
        XCTAssertNil(model.operatorAnswerInFlightByTaskID[task.id])
        model.applyEventForTest(.workItemUpdated(item: .chore(updated)))
        XCTAssertEqual(model.operatorAnswerErrorByTaskID[task.id], "Answer refused")
    }

    func testChangedQuestionSettlesOldAnswer() {
        let model = makeModel()
        var task = awaiting(id: "task_q")
        model.choresByProductID = ["prod_test": [task]]
        model.operatorAnswerInFlightByTaskID[task.id] = "req-1"
        task.operatorQuestion = OperatorQuestion(
            id: "oq_new", text: "Approve new scope?", answerType: .yesNo,
            explanation: "Scope changed", askedAt: "1790000100", executionID: "exec_2"
        )
        model.applyEventForTest(.workItemUpdated(item: .chore(task)))
        XCTAssertNil(model.operatorAnswerInFlightByTaskID[task.id])
    }

    func testDoingDropOnNeedsAttentionSendsNothing() {
        let model = makeModel()
        let task = makeTask(id: "task_active", status: "active", reason: nil, question: nil)
        model.choresByProductID = ["prod_test": [task]]
        var sent: [[String: Any]] = []
        model.engine.outboundRecorder = { sent.append($0) }

        XCTAssertTrue(model.attemptDrop(task.id, onColumn: .doing, group: nil))
        XCTAssertTrue(sent.isEmpty)
        XCTAssertNil(model.optimisticColumnByTaskID[task.id])
        XCTAssertNil(model.pendingDragAdmissionCheck)
    }

    func testUnattributedErrorWhileAnsweringDoesNotBlameViewer() {
        let model = makeModel()
        model.operatorAnswerInFlightByTaskID["task_q"] = "req-1"
        model.executionsInFlightTaskIDs.insert("task_viewer")
        model.attachmentsInFlightTaskIDs.insert("task_viewer")

        model.applyEventForTest(.workError(message: "Answer request failed", requestId: nil))

        XCTAssertEqual(model.executionsLoadFailureByTaskID["task_viewer"], "Loading failed. Retry?")
        XCTAssertEqual(model.attachmentsLoadFailureByTaskID["task_viewer"], "Loading failed. Retry?")
        XCTAssertEqual(model.operatorAnswerInFlightByTaskID["task_q"], "req-1")
    }

    // MARK: - Card snapshot

    func testMatchingAnswerErrorSettlesAnswerWithoutBlamingViewer() {
        let model = makeModel()
        model.operatorAnswerInFlightByTaskID["task_q"] = "req-1"
        model.executionsInFlightTaskIDs.insert("task_viewer")
        model.attachmentsInFlightTaskIDs.insert("task_viewer")

        model.applyEventForTest(.workError(message: "Answer request failed", requestId: "req-1"))

        XCTAssertNil(model.operatorAnswerInFlightByTaskID["task_q"])
        XCTAssertEqual(model.operatorAnswerErrorByTaskID["task_q"], "Answer request failed")
        XCTAssertTrue(model.executionsInFlightTaskIDs.contains("task_viewer"))
        XCTAssertTrue(model.attachmentsInFlightTaskIDs.contains("task_viewer"))
        XCTAssertNil(model.executionsLoadFailureByTaskID["task_viewer"])
        XCTAssertNil(model.attachmentsLoadFailureByTaskID["task_viewer"])
        XCTAssertTrue(model.mergeErrorNoticesByTaskID.isEmpty)
        XCTAssertEqual(model.workErrorMessage, "Answer request failed")
    }

    func testRefusalForEarlierQuestionIsNotShownOnALaterQuestion() {
        let model = makeModel()
        var task = awaiting(id: "task_q")
        model.choresByProductID = ["prod_test": [task]]
        model.operatorAnswerInFlightByTaskID["task_q"] = "req-1"
        model.handleOperatorQuestionError(message: "Answer refused", requestId: "req-1")
        XCTAssertEqual(model.operatorAnswerError(for: task), "Answer refused")

        // The task re-parks later with a different question (seen via a refetch).
        let first = task.operatorQuestion
        task.operatorQuestion = first.map {
            OperatorQuestion(
                id: $0.id + "_next", text: $0.text, answerType: $0.answerType,
                explanation: $0.explanation, askedAt: $0.askedAt, executionID: $0.executionID
            )
        }
        XCTAssertNil(model.operatorAnswerError(for: task))
    }

    func testSnapshotCarriesTheQuestionForAReviewCardOnly() throws {
        let task = awaiting(id: "task_q")

        let review = WorkCardSnapshot.build(task: task, context: WorkCardSnapshotContext(column: .review))
        let backlog = WorkCardSnapshot.build(task: task, context: WorkCardSnapshotContext(column: .backlog))

        let presentation = try XCTUnwrap(review.operatorQuestion)
        XCTAssertEqual(presentation.text, "Approve bypass of the 30 max file limit (48 needed)?")
        XCTAssertEqual(presentation.explanation, "Sweeps 48 files.")
        XCTAssertFalse(presentation.answerInFlight)
        XCTAssertNil(presentation.errorMessage)
        XCTAssertNil(backlog.operatorQuestion)
    }

    func testSnapshotReflectsInFlightAnswerAndRefusal() throws {
        let task = awaiting(id: "task_q")
        let idle = WorkCardSnapshot.build(task: task, context: WorkCardSnapshotContext(column: .review))
        let inFlight = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(column: .review, operatorAnswerInFlight: true)
        )
        let refused = WorkCardSnapshot.build(
            task: task,
            context: WorkCardSnapshotContext(column: .review, operatorAnswerError: "nope")
        )

        XCTAssertEqual(try XCTUnwrap(inFlight.operatorQuestion).answerInFlight, true)
        XCTAssertEqual(try XCTUnwrap(refused.operatorQuestion).errorMessage, "nope")
        // Equatable surface: each state must re-render the card.
        XCTAssertNotEqual(idle, inFlight)
        XCTAssertNotEqual(idle, refused)
    }

    func testOrdinaryDoingCardHasNoQuestionBlock() {
        let active = makeTask(id: "task_active", status: "active", reason: nil, question: nil)
        let snapshot = WorkCardSnapshot.build(task: active, context: WorkCardSnapshotContext(column: .doing))
        XCTAssertNil(snapshot.operatorQuestion)
        XCTAssertNil(WorkBoardCardOperatorQuestionSlice(snapshot: snapshot))
    }

    func testCandidateRaiseShowsInReviewWithoutParkingOrigin() {
        var question = makeQuestion()
        question.provenance = OperatorQuestionProvenance(
            gatekeeperEventID: "gk_raise",
            origin: .raisedByCoordinator,
            decisionSummary: "RAISE: owner must choose",
            originalQuestion: nil
        )
        let active = makeTask(id: "task_origin", status: "active", reason: nil, question: question)
        XCTAssertEqual(active.boardColumn, .review)
        XCTAssertEqual(active.status, "active")
        let doing = WorkCardSnapshot.build(task: active, context: WorkCardSnapshotContext(column: .review))
        XCTAssertEqual(doing.operatorQuestion?.questionID, "oq_1")

        var inReview = active
        inReview.status = "in_review"
        XCTAssertEqual(inReview.boardColumn, .review)
        let review = WorkCardSnapshot.build(task: inReview, context: WorkCardSnapshotContext(column: .review))
        XCTAssertEqual(review.operatorQuestion?.questionID, "oq_1")
    }

    func testOriginGapDecisionShowsOnOriginCardWithoutHoldInAnyColumn() {
        let parsed = OperatorQuestion.parse([
            "id": "oq_gap_1",
            "text": "Use the shared environment for the blocked work?",
            "answer_type": ["kind": "yes_no"],
            "explanation": "Context:\nChoose environment.\nYes:\nUse shared.\nNo:\nLeave blocked.\nRecommendation:\nI recommend Yes.",
            "asked_at": "1790000000",
            "execution_id": "",
            "question_kind": "origin_gap",
        ])
        XCTAssertEqual(parsed?.questionKind, "origin_gap")
        XCTAssertNil(parsed?.provenance)

        let active = makeTask(id: "task_gap_origin", status: "active", reason: nil, question: parsed)
        XCTAssertEqual(active.boardColumn, .review)
        let doing = WorkCardSnapshot.build(task: active, context: WorkCardSnapshotContext(column: .review))
        XCTAssertEqual(doing.operatorQuestion?.questionID, "oq_gap_1")
        XCTAssertNotNil(WorkBoardCardOperatorQuestionSlice(snapshot: doing))

        var inReview = active
        inReview.status = "in_review"
        XCTAssertEqual(inReview.boardColumn, .review)
        let review = WorkCardSnapshot.build(task: inReview, context: WorkCardSnapshotContext(column: .review))
        XCTAssertEqual(review.operatorQuestion?.questionID, "oq_gap_1")

        var done = active
        done.status = "done"
        XCTAssertEqual(done.boardColumn, .review)
        let doneSnapshot = WorkCardSnapshot.build(task: done, context: WorkCardSnapshotContext(column: .review))
        XCTAssertEqual(doneSnapshot.operatorQuestion?.questionID, "oq_gap_1")
        XCTAssertNotNil(WorkBoardCardOperatorQuestionSlice(snapshot: doneSnapshot))
    }

    func testNonQuestionAttentionKeepsDoingMembershipAndItsIndicator() throws {
        var task = makeTask(id: "attention", status: "active", reason: nil, question: nil)
        for section in DoingSection.allCases {
            let sections = ChatViewModel.doingSections(items: [task], membership: [task.id: section])
            XCTAssertEqual(sections.map(\.title), [section.title])
            XCTAssertEqual(sections.flatMap(\.items).map(\.id), [task.id])
        }
        let hung = WorkerLiveState(
            name: "Nog", slotId: 1, runId: "worker", model: "gpt-6",
            shellPid: 0, lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil, activity: .working,
            liveStatus: nil, liveStatusAt: nil, recoveryStatus: nil,
            tmuxHosted: true, hungSince: "2026-12-03T12:00:00Z"
        )
        let snapshot = WorkCardSnapshot.build(task: task, context: .init(column: .doing, liveState: hung))
        XCTAssertTrue(try XCTUnwrap(snapshot.statuses.first { $0.id == .worker }).needsHumanAttention)
        XCTAssertNil(snapshot.operatorQuestion)
        task.dispatchFailedReason = "pane_spawn_failed"
        XCTAssertEqual(ChatViewModel.doingSections(items: [task], membership: [:]).map(\.title), ["Queued"])
        let failed = WorkCardSnapshot.build(task: task, context: .init(
            column: .doing,
            dispatchFailures: [DispatchFailureAttempt(errorText: "Worker pane could not start", happenedAt: "1")],
            liveStatus: "Retrying after error (attempt 1)"
        ))
        let failureRow = try XCTUnwrap(WorkBoardCardLiveStatusRowSlice(snapshot: failed))
        XCTAssertEqual(failureRow.latestFailure?.errorText, "Worker pane could not start")
        XCTAssertNil(failed.operatorQuestion)
    }
    // MARK: - Helpers

    private func basePayload() -> [String: Any] {
        [
            "id": "task_parse",
            "product_id": "prod_test",
            "kind": "task",
            "name": "Parse me",
            "description": "",
            "status": "todo",
            "created_at": "2026-10-05T00:00:00Z",
            "updated_at": "2026-10-05T00:00:00Z",
        ]
    }

    private func makeQuestion(askedAt: String = "1790000000") -> OperatorQuestion {
        OperatorQuestion(
            id: "oq_1",
            text: "Approve bypass of the 30 max file limit (48 needed)?",
            answerType: .yesNo,
            explanation: "Sweeps 48 files.",
            askedAt: askedAt,
            executionID: "exec_1"
        )
    }

    private func awaiting(id: String, askedAt: String = "1790000000") -> WorkTask {
        makeTask(
            id: id,
            status: "blocked",
            reason: "awaiting_operator_answer",
            question: makeQuestion(askedAt: askedAt)
        )
    }

    private func makeTask(
        id: String = "task_\(UUID().uuidString)",
        status: String,
        reason: String?,
        question: OperatorQuestion?
    ) -> WorkTask {
        var task = WorkTask(
            id: id,
            productID: "prod_test",
            projectID: nil,
            kind: "chore",
            name: "Test item",
            description: "",
            status: status,
            priority: "medium",
            ordinal: nil,
            prURL: nil,
            deletedAt: nil,
            createdAt: "2026-10-05T00:00:00Z",
            updatedAt: "2026-10-05T00:00:00Z",
            autostart: false
        )
        task.blockedReason = reason
        task.blockedDetail = question?.text
        task.operatorQuestion = question
        task.reviewSection = question == nil ? nil : .needsAttention
        task.reviewSectionReported = true
        return task
    }

    private func makeModel() -> ChatViewModel {
        let model = ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        model.products = [
            WorkProduct(
                id: "prod_test",
                name: "Test Product",
                slug: "test",
                description: "",
                repoRemoteURL: nil,
                status: "active",
                createdAt: "2026-10-05T00:00:00Z",
                updatedAt: "2026-10-05T00:00:00Z"
            )
        ]
        model.selectedWorkProductID = "prod_test"
        return model
    }
}
