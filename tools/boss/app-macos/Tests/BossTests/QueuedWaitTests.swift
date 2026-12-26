import XCTest
@testable import Boss

@MainActor
final class QueuedWaitTests: XCTestCase {
    func testDeclaredIncompleteCaptionUsesFirstLineAndExplainsBriefEdit() {
        var stopped = task(status: "blocked")
        stopped.blockedReason = "awaiting_gatekeeper"
        stopped.blockedDetail = "Worker could not finish:\nThe intended audience is unclear.\nFull evidence remains in the decision."
        XCTAssertEqual(WorkCardLiveStatus.resolve(task: stopped, column: .doing, runtime: nil, liveState: nil),
                       "Worker could not finish — The intended audience is unclear.")
        stopped.blockedReason = "awaiting_brief_edit"
        XCTAssertEqual(WorkCardLiveStatus.declaredIncompleteCaption(task: stopped),
                       "Add instructions to continue — The intended audience is unclear.")
        stopped.blockedReason = "dependency"
        XCTAssertNil(WorkCardLiveStatus.declaredIncompleteCaption(task: stopped))
    }

    func testForwardedStopCaptionUsesTheEnginesOriginalSummary() {
        var stopped = task(status: "blocked")
        stopped.operatorQuestion = OperatorQuestion(
            id: "oq_incomplete_forward", text: "Which approach should we use?",
            answerType: .multipleChoice, explanation: "Context:\nThe brief needs a decision.",
            askedAt: "", executionID: "failed-worker", choices: ["Continue on PR", "Park"],
            provenance: OperatorQuestionProvenance(
                gatekeeperEventID: "forward-event", origin: .rewritten,
                originalQuestion: .init(text: "Original", explanation: "Original explanation",
                                        runSummary: "The CI service is unavailable.\nFull service details."),
                forwardedRewrite: true))
        XCTAssertNil(stopped.operatorQuestion?.runSummary)
        XCTAssertEqual(WorkCardLiveStatus.declaredIncompleteCaption(task: stopped),
                       "Worker could not finish — The CI service is unavailable.")
    }

    /// Engine-selected copy is painted as given, including restart prefixes
    /// and the absolute hover times the engine sends with the first shape.
    func testEngineDisplayVariantsReachCardAndAbsoluteHover() throws {
        let labels = [
            "Unexpected state — the engine has no reason recorded for this wait",
            "Unexpected state — the engine sent no reason for this wait",
            "Queued — waiting for a dependency",
            "Waiting on prerequisites — waiting for T\(42)",
            "Queued — waiting for P\(7)",
            "Queued — dispatch paused",
            "Queued — automation paused",
            "Queued — worker pool full",
            "Queued — Waiting for an available worker (11 working)",
            "Queued — blocked by an earlier review",
            "Queued — next attempt in 2 min",
            "Retrying after error (attempt 4) — next attempt in 2 min",
            "Queued — waiting for the host to confirm the workspace lease — next attempt in 2 min",
            "Queued — worker pool full (1 minute ago)",
            "Restarting after the previous run was orphaned 1 minute ago. Queued — worker pool full",
            "Restarting after the previous run failed 1 minute ago. Queued — worker pool full",
            "Restarting after the previous run was cancelled 1 minute ago. Queued — worker pool full"
        ]
        let client = EngineClient(socketPath: "/tmp/queued-display-\(UUID().uuidString).sock")
        let model = ChatViewModel(socketPath: "/tmp/queued-display-model-\(UUID().uuidString).sock")
        let waiting = task(status: "active")
        let epoch: Int64 = 1_766_058_669
        let local = try XCTUnwrap(FriendlyDate.absolute(epochSeconds: epoch))
        for label in labels {
            let tooltip = label + "\nPrevious run finished at \(local)"
            let pending = try XCTUnwrap(client.parseTaskRuntime([
                "work_item_id": waiting.id, "execution_status": "ready",
                "dispatch_not_before": "1",
                "dispatch_wait_reason": label.hasPrefix("Unexpected state") ? "unclassified" : "stale raw reason",
                "queued_display": [
                    "text": label,
                    "tooltip_times": [["label": "Previous run finished at", "epoch": epoch]]
                ]
            ]))
            model.taskRuntimesByID = [waiting.id: pending]
            let row = try XCTUnwrap(WorkBoardCardLiveStatusRowSlice(snapshot: snapshot(model, waiting)))
            XCTAssertFalse(row.liveStatus.lowercased().contains("unknown"))
            XCTAssertEqual(row.liveStatus, label)
            XCTAssertEqual(row.tooltip, tooltip)
        }
    }

    func testNextUpEngineDisplayPreservesRestartAndLocalizedHover() throws {
        let client = EngineClient(socketPath: "/tmp/next-up-\(UUID().uuidString).sock")
        let model = ChatViewModel(socketPath: "/tmp/next-up-model-\(UUID().uuidString).sock")
        let waiting = task(status: "todo")
        let epoch: Int64 = 1_766_058_669
        let local = try XCTUnwrap(FriendlyDate.absolute(epochSeconds: epoch))
        for (reason, hold, next) in [
            ("awaiting_dispatch", "ready for the dispatcher's next pass", "Next up"),
            ("pool_exhausted", "worker pool full", "Next up — worker pool full")
        ] {
            let prefix = "Restarting after the previous run was orphaned 1 minute ago."
            let text = "\(prefix) Queued — \(hold)"
            let nextText = "\(prefix) \(next)"
            let pending = try XCTUnwrap(client.parseTaskRuntime([
                "work_item_id": waiting.id, "execution_status": "ready",
                "dispatch_wait_reason": reason, "dispatch_wait_label": hold,
                "queued_display": [
                    "text": text, "next_up_text": nextText,
                    "tooltip_times": [["label": "Previous run was orphaned at", "epoch": epoch]]
                ]
            ]))
            model.taskRuntimesByID = [waiting.id: pending]
            model.choresByProductID = ["product_test": [waiting]]
            model.queuedDispatchByID = [waiting.id: QueuedDispatch(pool: .main, position: 1, nextUp: true)]
            XCTAssertEqual(WorkCardLiveStatus.resolve(
                task: waiting, column: .doing, runtime: pending, liveState: nil, isNextUp: true
            ), nextText)
            let card = snapshot(model, waiting)
            let row = try XCTUnwrap(WorkBoardCardLiveStatusRowSlice(snapshot: card))
            XCTAssertEqual(row.liveStatus, nextText)
            XCTAssertEqual(row.lineLimit, 4)
            XCTAssertEqual(row.tooltip, text + "\nPrevious run was orphaned at \(local)")
        }
    }

    /// An elapsed or unparseable deadline is never formatted as "not before".
    /// The card falls through to the engine's current hold phrase.
    func testElapsedLegacyDeadlineNeverRendersNotBefore() {
        let now = Date(timeIntervalSince1970: 1_800_000_000)
        let label = "Waiting for an available worker (11 working)"
        for deadline in ["1799999999", "1800000000", "bad"] {
            var pending = runtime(reason: "pool_exhausted", label: label)
            pending.dispatchNotBefore = deadline
            XCTAssertEqual(WorkCardLiveStatus.queuedLabel(runtime: pending, now: now),
                           "Queued — \(label)")
            XCTAssertFalse(WorkCardLiveStatus.queuedLabel(runtime: pending, now: now)
                .contains("not before"))
        }
    }

    func testClaimedStartupUsesEnginePhraseAndKeepsUnknownStateAlarm() {
        for (reason, label) in [
            ("dispatching", "dispatching: preparing the worker launch"),
            ("leasing_workspace", "dispatching: leasing a workspace"),
            ("preparing_workspace", "dispatching: preparing the worker workspace")
        ] {
            let starting = runtime(reason: reason, label: label, status: "claimed")
            XCTAssertTrue(WorkCardLiveStatus.isQueued(task: task(status: "active"), runtime: starting))
            XCTAssertEqual(WorkCardLiveStatus.resolve(
                task: task(status: "active"), column: .doing, runtime: starting, liveState: nil
            ), "Queued — \(label)")
        }
        for reason in [nil, "unclassified"] as [String?] {
            let unknown = runtime(reason: reason, label: nil, status: "claimed")
            XCTAssertEqual(WorkCardLiveStatus.resolve(
                task: task(status: "active"), column: .doing, runtime: unknown, liveState: nil
            ), "Unexpected state — the engine sent no reason for this wait")
        }
    }

    /// The card renders the engine's phrase as given, for a wait code and
    /// for a scheduler sentence alike. It holds no code-to-text table.
    func testEnginePhraseIsRenderedAsGiven() {
        let waits = [
            ("waiting_dependency", "waiting for a dependency"),
            ("project_order", "waiting for an earlier task in its project"),
            ("dispatch_paused", "dispatch paused"),
            ("automation_paused", "automation paused"),
            ("focus_mode", "outside the dispatch focus set"),
            ("pool_exhausted", "worker pool full"),
            ("awaiting_dispatch", "ready for the dispatcher's next pass"),
            ("Waiting for an available worker (3 working)", "Waiting for an available worker (3 working)"),
            ("Waiting for a workspace", "Waiting for a workspace"),
            ("blocked by an earlier review", "blocked by an earlier review")
        ]
        for (reason, label) in waits {
            XCTAssertEqual(
                WorkCardLiveStatus.queuedLabel(runtime: runtime(reason: reason, label: label), now: Date()),
                "\(reason == "waiting_dependency" ? "Waiting on prerequisites" : "Queued") — \(label)"
            )
        }
    }

    /// A wait code with no phrase from the engine is never turned into text
    /// by the app: the card says the state is unexpected.
    func testAReasonWithoutAnEnginePhraseIsNotLabelledByTheApp() {
        for reason in ["pool_exhausted", "dispatch_paused", "waiting_dependency", "some_future_code"] {
            XCTAssertEqual(
                WorkCardLiveStatus.queuedLabel(runtime: runtime(reason: reason, label: nil), now: Date()),
                "Unexpected state — the engine sent no reason for this wait"
            )
        }
    }

    func testUnclassifiedWaitSaysTheStateIsUnexpected() {
        let label = "the engine has no reason recorded for this wait"
        let unclassified = runtime(reason: "unclassified", label: label, status: "waiting_dependency")
        XCTAssertEqual(
            WorkCardLiveStatus.queuedLabel(runtime: unclassified, now: Date()),
            "Unexpected state — \(label)"
        )
        XCTAssertEqual(
            WorkCardLiveStatus.nextUpResult(runtime: unclassified, now: Date()).text,
            "Next up — Unexpected state — \(label)"
        )
        XCTAssertEqual(WorkCardLiveStatus.resolve(
            task: task(status: "active"), column: .doing, runtime: unclassified, liveState: nil
        ), "Unexpected state — \(label)")
    }

    /// Every queued shape, with and without an engine reason: none of them
    /// renders "unknown", and none renders an empty reason.
    func testNoQueuedCardRendersUnknown() {
        var notBefore = runtime(reason: "not_before", label: "held until its scheduled dispatch time")
        notBefore.dispatchNotBefore = "1900000000"
        var retrying = runtime(reason: "not_before", label: "held until its scheduled dispatch time")
        retrying.dispatchRetryAt = String(Int(Date().timeIntervalSince1970) + 120)
        let runtimes: [WorkTaskRuntime?] = [
            nil,
            runtime(reason: nil, label: nil),
            runtime(reason: nil, label: nil, status: "waiting_dependency"),
            runtime(reason: nil, label: nil, status: "queued"),
            runtime(reason: nil, label: nil, status: "completed"),
            runtime(reason: "unclassified", label: "the engine has no reason recorded for this wait"),
            runtime(reason: "pool_exhausted", label: "worker pool full"),
            runtime(reason: "run_ended", label: "its last run ended; start it again to queue a new run",
                    status: "cancelled"),
            notBefore,
            retrying,
            {
                var backoff = runtime(reason: "failure_backoff", label: "Retrying after error (attempt 4)")
                backoff.dispatchNotBefore = "1900000000"
                backoff.dispatchFailures = [
                    DispatchFailureAttempt(errorText: "tmux session is absent", happenedAt: "1899998200")
                ]
                return backoff
            }()
        ]
        for pending in runtimes {
            for nextUp in [false, true] {
                let line = WorkCardLiveStatus.resolve(
                    task: task(status: "todo"), column: .doing, runtime: pending, liveState: nil, isNextUp: nextUp
                )
                let text = line ?? ""
                XCTAssertFalse(text.isEmpty, "a queued card always has a status line")
                XCTAssertFalse(text.lowercased().contains("unknown"), text)
                XCTAssertFalse(text.hasSuffix("— "), text)
            }
        }
    }

    func testNotBeforeIncludesTheRecordedTime() {
        let label = "held until its scheduled dispatch time"
        var pending = runtime(reason: "not_before", label: label)
        pending.dispatchNotBefore = "1900000000"
        let date = Date(timeIntervalSince1970: 1_900_000_000)
        XCTAssertEqual(
            WorkCardLiveStatus.queuedLabel(runtime: pending, now: Date()),
            "Queued — not before \(FriendlyDate.format(date))"
        )
        // A deadline the app cannot parse still names the hold, in the
        // engine's words.
        pending.dispatchNotBefore = "bad"
        XCTAssertEqual(WorkCardLiveStatus.queuedLabel(runtime: pending, now: Date()), "Queued — \(label)")
    }

    /// A park after an earlier start failure may still carry a retry deadline
    /// on the wire; the card names the wait the engine classified.
    func testHostLeaseParkWithRetryDeadlineKeepsHostLeaseWording() throws {
        let client = EngineClient(socketPath: "/tmp/queued-park-\(UUID().uuidString).sock")
        let pending = try XCTUnwrap(client.parseTaskRuntime([
            "work_item_id": "task_waiting", "execution_status": "ready",
            "dispatch_wait_reason": "host_lease_park",
            "dispatch_wait_label": "waiting for the host to confirm the workspace lease",
            "dispatch_not_before": "1900000000",
            "dispatch_retry_at": "1900000000",
        ]))
        let date = Date(timeIntervalSince1970: 1_900_000_000)
        let now = Date(timeIntervalSince1970: 1_899_999_000)
        XCTAssertEqual(
            WorkCardLiveStatus.queuedLabel(runtime: pending, now: now),
            "Queued — waiting for the host to confirm the workspace lease — not before \(FriendlyDate.format(date, now: now))"
        )
    }

    func testFailureBackoffUsesEngineLabelAndFormattedTime() throws {
        let date = Date(timeIntervalSince1970: 1_900_000_000)
        var pending = runtime(reason: "failure_backoff", label: "Retrying after error (attempt 4)")
        pending.dispatchNotBefore = "1900000000"
        pending.dispatchRetryAt = "1900000000"
        pending.dispatchFailures = [
            DispatchFailureAttempt(errorText: "cube lease failed", happenedAt: "1899990000"),
            DispatchFailureAttempt(
                errorText: "tmux session is absent from list-sessions", happenedAt: "1899998200"
            ),
        ]
        XCTAssertEqual(
            WorkCardLiveStatus.queuedLabel(runtime: pending, now: Date()),
            "Retrying after error (attempt 4) — not before \(FriendlyDate.format(date))"
        )
        let model = ChatViewModel(socketPath: "/tmp/queued-backoff-\(UUID().uuidString).sock")
        let waiting = task(status: "todo")
        model.choresByProductID = ["product_test": [waiting]]
        model.taskRuntimesByID = [waiting.id: pending]
        let snapshot = snapshot(model, waiting)
        XCTAssertEqual(
            snapshot.liveStatus,
            "Retrying after error (attempt 4) — not before \(FriendlyDate.format(date))"
        )
        XCTAssertEqual(snapshot.dispatchFailures.count, 2)
        let row = try XCTUnwrap(WorkBoardCardLiveStatusRowSlice(snapshot: snapshot))
        XCTAssertEqual(row.latestFailure?.errorText, "tmux session is absent from list-sessions")
        XCTAssertEqual(row.failures.count, 2)
        XCTAssertTrue(row.tooltip.contains(FriendlyDate.absolute(date)))
    }

    func testHostLeaseParkNamesTheHostWait() {
        let date = Date(timeIntervalSince1970: 1_900_000_000)
        var pending = runtime(
            reason: "host_lease_park",
            label: "waiting for the host to confirm the workspace lease"
        )
        pending.dispatchNotBefore = "1900000000"
        XCTAssertEqual(
            WorkCardLiveStatus.queuedLabel(runtime: pending, now: Date()),
            "Queued — waiting for the host to confirm the workspace lease — not before \(FriendlyDate.format(date))"
        )
        XCTAssertTrue(pending.dispatchFailures.isEmpty)
    }

    func testPayloadParsesDispatchFailures() throws {
        let client = EngineClient(socketPath: "/tmp/queued-failures-\(UUID().uuidString).sock")
        let pending = try XCTUnwrap(client.parseTaskRuntime([
            "work_item_id": "task_waiting", "execution_status": "ready",
            "dispatch_wait_reason": "failure_backoff",
            "dispatch_wait_label": "Retrying after error (attempt 4)",
            "dispatch_not_before": "1900000000",
            "dispatch_failures": [
                ["error_text": "first failure", "happened_at": "1000"],
                ["error_text": "tmux session is absent from list-sessions", "happened_at": "2000"],
                ["error_text": "   ", "happened_at": "3000"],
            ],
        ]))
        XCTAssertEqual(pending.dispatchFailures.map(\.errorText), [
            "first failure", "tmux session is absent from list-sessions",
        ])
        XCTAssertEqual(pending.dispatchFailures.last?.happenedAt, "2000")
        let bare = try XCTUnwrap(client.parseTaskRuntime(["work_item_id": "task_waiting"]))
        XCTAssertTrue(bare.dispatchFailures.isEmpty)
    }

    func testProjectBlockerRendersWithProjectPrefix() throws {
        let client = EngineClient(socketPath: "/tmp/queued-project-test-\(UUID().uuidString).sock")
        let pending = try XCTUnwrap(client.parseTaskRuntime([
            "work_item_id": "task_waiting", "execution_status": "waiting_dependency",
            "dispatch_wait_reason": "waiting_dependency", "dispatch_wait_label": "waiting for P7",
            "dispatch_wait_blocker": [
                "work_item_id": "proj_blocker", "product_id": "product_test", "short_id": 7, "kind": "project"
            ]
        ]))
        XCTAssertEqual(pending.dispatchWaitLabel, "waiting for P7")
        XCTAssertEqual(pending.dispatchWaitBlocker?.label, "P7")
        XCTAssertEqual(WorkCardLiveStatus.queuedLabel(runtime: pending, now: Date()), "Waiting on prerequisites — waiting for P7")
    }

    func testPayloadReachesExistingStatusRowAndRevealTarget() throws {
        let client = EngineClient(socketPath: "/tmp/queued-wait-test-\(UUID().uuidString).sock")
        let pending = try XCTUnwrap(client.parseTaskRuntime([
            "work_item_id": "task_waiting", "execution_status": "waiting_dependency",
            "dispatch_wait_reason": "waiting_dependency", "dispatch_wait_label": "waiting for T\(42)",
            "dispatch_wait_blocker": [
                "work_item_id": "task_blocker", "product_id": "product_test", "short_id": 42
            ]
        ]))
        let blocker = try XCTUnwrap(pending.dispatchWaitBlocker)
        let model = ChatViewModel(socketPath: "/tmp/queued-wait-model-\(UUID().uuidString).sock")
        let waiting = task(id: pending.workItemID, status: "todo")
        let blocking = task(id: blocker.workItemID, status: "active")
        model.choresByProductID = ["product_test": [waiting, blocking]]
        model.taskRuntimesByID = [waiting.id: pending]
        let snapshot = snapshot(model, waiting)
        let row = try XCTUnwrap(WorkBoardCardLiveStatusRowSlice(snapshot: snapshot))
        XCTAssertEqual(row.liveStatus, "Waiting on prerequisites — waiting for T\(42)")
        XCTAssertEqual(row.blocker, blocker)
        XCTAssertEqual(model.revealCardTarget(for: blocker.workItemID), .revealed(cardID: blocking.id))

        // The engine replaces the dependency hold with its startup phase,
        // clearing the old blocker in the same snapshot.
        model.taskRuntimesByID[waiting.id] = runtime(
            reason: "dispatching", label: "dispatching: preparing the worker launch", status: "claimed"
        )
        let claimed = self.snapshot(model, waiting)
        XCTAssertNotEqual(snapshot, claimed)
        XCTAssertEqual(claimed.liveStatus, "Queued — dispatching: preparing the worker launch")
        XCTAssertNil(WorkBoardCardLiveStatusRowSlice(snapshot: claimed)?.blocker)
        model.taskRuntimesByID[waiting.id] = runtime(reason: nil, label: nil, status: "running")
        let running = self.snapshot(model, task(id: waiting.id, status: "active"))
        XCTAssertNil(running.liveStatus)
        XCTAssertNil(running.dispatchWaitBlocker)
    }

    func testQueuedActiveCardAndAPayloadWithNoReasonRemainReadable() throws {
        let pending = runtime(reason: "dispatch_paused", label: "dispatch paused")
        XCTAssertEqual(WorkCardLiveStatus.resolve(
            task: task(status: "active"), column: .doing, runtime: pending, liveState: nil
        ), "Queued — dispatch paused")
        // A runtime that carries no reason at all (an engine that predates
        // the wait classifier) is not given one by the app.
        let client = EngineClient(socketPath: "/tmp/queued-old-test-\(UUID().uuidString).sock")
        let bare = try XCTUnwrap(client.parseTaskRuntime(["work_item_id": "task_waiting"]))
        XCTAssertNil(bare.dispatchWaitBlocker)
        XCTAssertNil(bare.dispatchWaitLabel)
        XCTAssertEqual(WorkCardLiveStatus.resolve(
            task: task(status: "todo"), column: .doing, runtime: bare, liveState: nil
        ), "Unexpected state — the engine sent no reason for this wait")
        let blocker = DispatchWaitBlocker(workItemID: "task_internal", productID: "product_test", shortID: nil)
        XCTAssertEqual(WorkCardLiveStatus.queuedLabel(
            runtime: runtime(reason: "waiting_dependency", label: "waiting for a dependency", blocker: blocker),
            now: Date()
        ), "Waiting on prerequisites — waiting for a dependency")
    }

    func testCardSubtitleShowsDeclaredWaitIncludingCIRemediation() {
        func live(_ activity: WorkerActivity, liveStatus: String?) -> WorkerLiveState {
            WorkerLiveState(
                slotId: 1, runId: "exec-1", model: "m", shellPid: 1, lastEventAt: nil,
                currentTool: nil, lastToolEndedAt: nil, activity: activity,
                liveStatus: liveStatus, liveStatusAt: nil, recoveryStatus: nil,
                tmuxHosted: true, waitReason: "bazel test", waitExpiresAt: nil
            )
        }
        var ciTask = task(status: "blocked")
        ciTask.blockedReason = "ci_failure"
        for status in [nil, "Waiting for user input"] {
            XCTAssertEqual(WorkCardLiveStatus.resolve(
                task: ciTask, column: .doing, runtime: nil, liveState: live(.idle, liveStatus: status)
            ), "Waiting: bazel test")
            XCTAssertEqual(WorkCardLiveStatus.resolve(
                task: task(status: "active"), column: .doing, runtime: nil,
                liveState: live(.idle, liveStatus: status)
            ), "Waiting: bazel test")
        }
        // A mid-turn prompt (waitingForInput) is not a job wait.
        XCTAssertNil(WorkCardLiveStatus.resolve(
            task: ciTask, column: .doing, runtime: nil, liveState: live(.waitingForInput, liveStatus: nil)
        ))
        XCTAssertEqual(WorkCardLiveStatus.resolve(
            task: task(status: "active"), column: .doing, runtime: nil,
            liveState: live(.waitingForInput, liveStatus: "Waiting for user input")
        ), "Waiting for user input")
    }

    func testExistingHoldWordingIsPreserved() {
        let reason = "blocked by T\(42) 'Earlier review' on example/repo#42"
        let held = runtime(reason: reason, label: reason)
        XCTAssertEqual(WorkCardLiveStatus.queuedLabel(runtime: held, now: Date()), "Queued — \(reason)")
    }

    /// A card the board queues with no execution pending shows the engine's
    /// reason for that state. A finished run's hold is never reused: the
    /// engine does not send one, and the app does not keep one.
    func testQueuedCardWithNothingPendingShowsTheEnginesReason() {
        let label = "its last run ended; start it again to queue a new run"
        XCTAssertEqual(WorkCardLiveStatus.resolve(
            task: task(status: "todo"), column: .doing,
            runtime: runtime(reason: "run_ended", label: label, status: "completed"), liveState: nil
        ), "Needs manual start — \(label)")
        XCTAssertEqual(WorkCardLiveStatus.resolve(
            task: task(status: "todo"), column: .doing,
            runtime: runtime(reason: nil, label: nil, status: "completed"), liveState: nil
        ), "Unexpected state — the engine sent no reason for this wait")
    }

    func testDependencyWaitDoesNotClaimToBeQueued() {
        XCTAssertEqual(WorkCardLiveStatus.resolve(
            task: task(status: "todo"), column: .doing,
            runtime: runtime(reason: "waiting_dependency", label: "waiting for a dependency", status: "waiting_dependency"),
            liveState: nil
        ), "Waiting on prerequisites — waiting for a dependency")
    }

    func testIdleActiveReasonsReachResolveWithTerminalOrAbsentExecution() {
        for status: String? in ["completed", "cancelled", nil] {
            for (reason, lead) in [("awaiting_redispatch", "Waiting"), ("unclassified", "Unexpected state")] {
                let pending = runtime(reason: reason, label: "engine phrase", status: status)
                XCTAssertEqual(WorkCardLiveStatus.resolve(
                    task: task(status: "active"), column: .doing, runtime: pending, liveState: nil
                ), "\(lead) — engine phrase")
            }
        }
    }

    func testReviewAndMergeReasonsReachReviewColumn() {
        for (status, reason) in [("waiting_review", "review_reservation"),
                                 ("waiting_merge", "awaiting_merge"),
                                 ("completed", "review_batch")] {
            XCTAssertEqual(WorkCardLiveStatus.resolve(
                task: task(status: "in_review"), column: .review,
                runtime: runtime(reason: reason, label: "engine phrase", status: status), liveState: nil
            ), "Waiting — engine phrase")
        }
    }

    func testReviewHeadBlockerCaptionsPaintAsGiven() {
        let captions = [
            "Waiting on CI (bazel-build-test)",
            "Waiting on CI and an AI review of the latest push",
            "Waiting on focus — AI review held while focus is on Other Project",
            "Waiting on CI (bazel-build-test) — AI review held while focus is on Other Project"
        ]
        for caption in captions {
            for status in ["ready", "running"] {
                var pending = runtime(reason: "focus_mode", label: caption, status: status)
                pending.queuedDisplay = QueuedDisplay(["text": caption])
                XCTAssertEqual(
                    WorkCardLiveStatus.queuedLabel(runtime: pending, now: Date(), lead: "Waiting"),
                    caption
                )
                XCTAssertEqual(
                    WorkCardLiveStatus.resolve(
                        task: task(status: "in_review"), column: .review, runtime: pending, liveState: nil
                    ),
                    caption
                )
            }
            var withDisplay = runtime(reason: "focus_mode", label: caption, status: "ready")
            withDisplay.queuedDisplay = QueuedDisplay(["text": caption])
            XCTAssertEqual(
                WorkCardLiveStatus.queuedLabel(runtime: withDisplay, now: Date(), lead: "Queued"),
                caption
            )
        }
    }

    func testReviewRuntimeReachesBoardSnapshot() {
        let model = ChatViewModel(socketPath: "/tmp/review-snapshot-\(UUID().uuidString).sock")
        let item = task(status: "in_review")
        model.choresByProductID = ["product_test": [item]]
        for reason in ["review_reservation", "review_batch", "awaiting_merge",
                       "review_complete", "revision_pending", "human_review", "unclassified"] {
            model.taskRuntimesByID[item.id] = runtime(reason: reason, label: "engine phrase", status: "completed")
            let card = model.workCardSnapshot(
                for: item, column: .review, isSelected: false,
                isFrontierHighlighted: false, boardStyle: .elevated, liveState: nil
            )
            if ["awaiting_merge", "review_complete"].contains(reason) {
                XCTAssertNil(card.liveStatus)
            } else {
            XCTAssertEqual(card.liveStatus, "\(reason == "unclassified" ? "Unexpected state" : "Waiting") — engine phrase")
            }
        }
    }

    func testApplyingAIReviewCaptionWinsOverIdleWait() {
        var item = task(status: "active")
        item.aiReviewing = true
        item.aiReviewStage = "applying"
        XCTAssertEqual(WorkCardLiveStatus.resolve(
            task: item, column: .doing,
            runtime: runtime(reason: "awaiting_review", label: "generic review wait", status: "completed"),
            liveState: nil
        ), "Applying AI review verdict")
    }

    func testEngineWaitDoesNotOverrideLiveOrHumanWork() {
        for status in ["running", "waiting_human"] {
            XCTAssertFalse(WorkCardLiveStatus.isQueued(
                task: task(status: "active"),
                runtime: runtime(reason: "awaiting_redispatch", label: "stale", status: status)))
        }
        var human = task(status: "active")
        human.humanDriven = true
        XCTAssertEqual(WorkCardLiveStatus.resolve(
            task: human, column: .doing,
            runtime: runtime(reason: "awaiting_redispatch", label: "stale", status: "completed"), liveState: nil
        ), "Human-driven — waiting on you")
    }

    /// When `dispatchNotBefore` has already passed, the visible subtitle renders
    /// `dispatchWaitSince` and the hover tooltip must show the labeled absolute
    /// `dispatchWaitSince` instant — never the expired `dispatchNotBefore`.
    func testLiveStatusTooltipUsesRenderedWaitSinceWhenNotBeforeIsPast() throws {
        let now = Date(timeIntervalSince1970: 1_800_000_600)
        let expiredNotBefore = "1800000000"
        let waitSince = "1800000300"
        var pending = runtime(
            reason: "pool_exhausted", label: "worker pool full", status: "ready", waitSince: waitSince
        )
        pending.dispatchNotBefore = expiredNotBefore

        let resolved = try XCTUnwrap(WorkCardLiveStatus.resolveDetail(
            task: task(status: "todo"), column: .doing, runtime: pending, liveState: nil, now: now
        ))
        let waitSinceAbs = try XCTUnwrap(FriendlyDate.absolute(waitSince))
        let expiredAbs = try XCTUnwrap(FriendlyDate.absolute(expiredNotBefore))

        XCTAssertEqual(resolved.timestamp, .init(label: "Waiting since", raw: waitSince))
        XCTAssertEqual(resolved.timestamp?.tooltipLine, "Waiting since: \(waitSinceAbs)")

        let model = ChatViewModel(socketPath: "/tmp/past-not-before-\(UUID().uuidString).sock")
        let item = task(status: "todo")
        model.taskRuntimesByID = [item.id: pending]
        let card = model.workCardSnapshot(
            for: item, column: .doing, isSelected: false,
            isFrontierHighlighted: false, boardStyle: .elevated, liveState: nil, now: now
        )
        let row = try XCTUnwrap(WorkBoardCardLiveStatusRowSlice(snapshot: card))
        XCTAssertEqual(row.tooltip, "\(resolved.text)\nWaiting since: \(waitSinceAbs)")
        XCTAssertFalse(row.tooltip.contains(expiredAbs))
        XCTAssertEqual(row.helpText(now: now), row.tooltip)
        // While the deadline is still ahead, the hover adds it under its own label.
        XCTAssertEqual(row.helpText(now: Date(timeIntervalSince1970: 1_799_999_000)),
                       "\(row.tooltip)\nRetries: \(expiredAbs)")
    }

    func testLiveStatusTooltipLabelsNotBeforeAndOmitsUnrenderedTimestamps() throws {
        let now = Date(timeIntervalSince1970: 1_800_000_000)
        let futureNotBefore = "1800000600"
        let waitSince = "1799999700"
        var backedOff = runtime(
            reason: "pool_exhausted", label: "worker pool full", status: "ready", waitSince: waitSince
        )
        backedOff.dispatchNotBefore = futureNotBefore

        let futureResolved = try XCTUnwrap(WorkCardLiveStatus.resolveDetail(
            task: task(status: "todo"), column: .doing, runtime: backedOff, liveState: nil, now: now
        ))
        let futureAbs = try XCTUnwrap(FriendlyDate.absolute(futureNotBefore))
        XCTAssertEqual(futureResolved.timestamp, .init(label: "Not before", raw: futureNotBefore))
        XCTAssertEqual(futureResolved.timestamp?.tooltipLine, "Not before: \(futureAbs)")

        // Non-time statuses must not append an unrelated timestamp even when wait fields are set.
        for reason in ["run_ended", "waiting_dependency", "unclassified"] {
            let noTime = runtime(reason: reason, label: "engine phrase", status: "ready", waitSince: waitSince)
            let resolved = try XCTUnwrap(WorkCardLiveStatus.resolveDetail(
                task: task(status: "todo"), column: .doing, runtime: noTime, liveState: nil, now: now
            ))
            XCTAssertNil(resolved.timestamp, "reason \(reason) renders no time and must not attach a timestamp")
        }

        // Recovery banner wins over wait fields and renders no time of its own.
        let waitExpiry = "1800001200"
        let recoveringLive = WorkerLiveState(
            name: "Data", slotId: 1, runId: "run-1", model: "claude",
            shellPid: 0, lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil,
            activity: .waitingOnWork, liveStatus: nil, liveStatusAt: nil,
            recoveryStatus: "Recovering from API error", tmuxHosted: true,
            waitExpiresAt: waitExpiry
        )
        let recoveringResolved = try XCTUnwrap(WorkCardLiveStatus.resolveDetail(
            task: task(status: "active"), column: .doing, runtime: nil, liveState: recoveringLive, now: now
        ))
        XCTAssertNil(recoveringResolved.timestamp)

        // Declared job wait renders "until <time>" and pairs with a labeled "Until:" tooltip.
        let waitingLive = WorkerLiveState(
            name: "Data", slotId: 1, runId: "run-1", model: "claude",
            shellPid: 0, lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil,
            activity: .waitingOnWork, liveStatus: nil, liveStatusAt: nil,
            recoveryStatus: nil, tmuxHosted: true,
            waitReason: "CI checks", waitExpiresAt: waitExpiry
        )
        let waitingResolved = try XCTUnwrap(WorkCardLiveStatus.resolveDetail(
            task: task(status: "active"), column: .doing, runtime: nil, liveState: waitingLive, now: now
        ))
        let expiryAbs = try XCTUnwrap(FriendlyDate.absolute(waitExpiry))
        XCTAssertEqual(waitingResolved.timestamp, .init(label: "Until", raw: waitExpiry))
        XCTAssertEqual(waitingResolved.timestamp?.tooltipLine, "Until: \(expiryAbs)")
    }

    private func snapshot(_ model: ChatViewModel, _ task: WorkTask) -> WorkCardSnapshot {
        model.workCardSnapshot(for: task, column: .doing, isSelected: false,
                               isFrontierHighlighted: false, boardStyle: .elevated, liveState: nil)
    }

    /// `label` is the phrase the engine sends with `reason`.
    private func runtime(
        reason: String?, label: String?, status: String? = "ready",
        blocker: DispatchWaitBlocker? = nil, waitSince: String? = nil
    ) -> WorkTaskRuntime {
        WorkTaskRuntime(workItemID: "task_waiting", executionStatus: status, runStatus: nil,
                        executionID: "exec_waiting", dispatchRetryAt: nil, dispatchWaitReason: reason,
                        dispatchWaitSince: waitSince, dispatchWaitBlocker: blocker, dispatchWaitLabel: label)
    }

    private func task(id: String = "task_waiting", status: String) -> WorkTask {
        WorkTask(id: id, productID: "product_test", projectID: nil, kind: "chore", name: "Review revision",
                 description: "", status: status, priority: "medium", ordinal: nil, prURL: nil,
                 deletedAt: nil, createdAt: "0", updatedAt: "0", autostart: true)
    }
}
