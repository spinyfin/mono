import PaneLayout
import XCTest
@testable import Boss

/// Unit tests for `WorkerSlotSnapshot` and `WorkerSlotView` / `WorkersDetailView`
/// Equatable surfaces. Same gate shape as `WorkCardSnapshotTests`:
/// unused `WorkerLiveState` fields preserve snapshot equality; every
/// rendered field flips it; view `==` tracks the snapshot and ignores
/// closures so `.equatable()` can skip unchanged slot bodies.
@MainActor
final class WorkerSlotSnapshotTests: XCTestCase {
    func testMergeRetryClockRefreshPreservesHigherPriorityGuidance() {
        let now = Date(timeIntervalSince1970: 1_797_260_400)
        let deadline = Int64(now.timeIntervalSince1970) + 1500
        let retry = "GitHub rate limit; Boss will retry automatically"
        var card = WorkTask(
            id: "retry", productID: "product", projectID: nil, kind: "chore",
            name: "Merge retry", description: "", status: "in_review", priority: "medium",
            ordinal: nil, prURL: "https://github.com/example/repo/pull/42",
            deletedAt: nil, createdAt: "", updatedAt: ""
        )
        func mergeStatus(_ task: WorkTask) -> WorkCardStatus {
            WorkCardSnapshot.build(task: task, context: .init(column: .review))
                .statuses.first { $0.id == .merge }!
        }
        card.mergeIntent = WorkMergeIntent(status: "active", detail: retry, retryAt: deadline)
        card.mergePopoverStatus = WorkMergePopoverStatus.parse([
            "summary": "Merge: GitHub rate limit", "detail": retry, "tone": "progress",
        ])
        let merge = mergeStatus(card)
        XCTAssertEqual(merge.detailCaption(now: now), "GitHub rate limit; retries in 25 min")
        XCTAssertEqual(merge.detailCaption(now: now.addingTimeInterval(1501)),
                       "GitHub rate limit; retrying now")

        for detail in ["Approve the changes on GitHub.", "Resolve the review findings.", "Waiting in the merge queue."] {
            card.mergePopoverStatus = WorkMergePopoverStatus.parse([
                "summary": "Merge: action required", "detail": detail, "tone": "attention",
            ])
            let higherPriority = mergeStatus(card)
            XCTAssertEqual(higherPriority.detailCaption(now: now), detail)
            XCTAssertEqual(higherPriority.detailCaption(now: now.addingTimeInterval(1501)), detail)
            XCTAssertNil(higherPriority.retryAt)
        }
    }

    func testRecoveryDeadlineChangesTheFormattedHeaderCaption() {
        let now: Int64 = 1_797_260_400
        let near = Self.makeLiveState(recoveryStatus: "provider wait", recoveryResumeAt: now + 1530)
        let far = Self.makeLiveState(recoveryStatus: "provider wait", recoveryResumeAt: now + 7200)
        let elapsed = Self.makeLiveState(recoveryStatus: "provider wait", recoveryResumeAt: now - 300)
        XCTAssertEqual(WorkerSlotLiveSlice(near).recoveryCaption(now: Date(timeIntervalSince1970: Double(now))), "provider wait; resumes in 25 min")
        XCTAssertNotEqual(WorkerSlotLiveSlice(near), WorkerSlotLiveSlice(far))
        let slice = WorkerSlotLiveSlice(near)
        XCTAssertEqual(slice.recoveryCaption(now: Date(timeIntervalSince1970: Double(now + 1600))),
                       "provider wait; resuming now")
        XCTAssertEqual(Self.makeLiveState(recoveryStatus: "provider wait").recoveryStatus, "provider wait")
        XCTAssertEqual(WorkerSlotLiveSlice(elapsed).recoveryCaption(now: Date(timeIntervalSince1970: Double(now))), "provider wait; resuming now")
    }

    func testReviewOwnerQuotaDeadlineRefreshesLocallyAndRetainsItsInstant() throws {
        let client = EngineClient(socketPath: "/tmp/review-wait-format.sock")
        let now = Date()
        let deadline = Int64(now.timeIntervalSince1970) + 7200
        let payload: [String: Any] = [
            "work_item_id": "review-owner", "execution_status": "completed",
            "dispatch_wait_reason": "driver_quota", "dispatch_wait_label": "reviewer quota wait",
            "dispatch_not_before": String(deadline),
        ]
        let runtime = try XCTUnwrap(client.parseTaskRuntime(payload))
        XCTAssertEqual(runtime.dispatchNotBefore, String(deadline))
        let task = WorkTask(
            id: "review-owner", productID: "product", projectID: nil, kind: "chore",
            name: "Review waiting for provider", description: "", status: "in_review",
            priority: "medium", ordinal: nil, prURL: nil, deletedAt: nil, createdAt: "", updatedAt: ""
        )
        let snapshot = WorkCardSnapshot.build(task: task, context: WorkCardSnapshotContext(
            column: .review, runtime: runtime, liveStatus: runtime.dispatchWaitLabel
        ))
        let row = try XCTUnwrap(WorkBoardCardLiveStatusRowSlice(snapshot: snapshot))
        XCTAssertEqual(row.caption(now: now),
                       FriendlyDate.scheduledAction(reason: "reviewer quota wait", epochSeconds: deadline, action: "retries", now: now))
        XCTAssertEqual(row.caption(now: now.addingTimeInterval(8100)), "reviewer quota wait; retrying now")
    }

    func testPendingQuotaDeadlineRetainsQueueAndRestartWordingAsClockAdvances() throws {
        let client = EngineClient(socketPath: "/tmp/pending-quota-format.sock")
        let now = Date(timeIntervalSince1970: 1_797_260_400)
        let deadline = Int64(now.timeIntervalSince1970) + 172800
        let lead = "Restarting after the previous run failed. Queued — reviewer quota wait"
        let caption = lead + " — next attempt in 2880 min"
        let runtime = try XCTUnwrap(client.parseTaskRuntime([
            "work_item_id": "quota-owner", "execution_status": "ready",
            "dispatch_wait_reason": "driver_quota", "dispatch_wait_label": "reviewer quota wait",
            "dispatch_not_before": String(deadline),
            "queued_display": ["text": caption, "tooltip_times": [
                ["label": "Next dispatch attempt:", "epoch": deadline],
            ]],
        ]))
        let task = WorkTask(
            id: "quota-owner", productID: "product", projectID: nil, kind: "chore",
            name: "Waiting for quota", description: "", status: "active",
            priority: "medium", ordinal: nil, prURL: nil, deletedAt: nil, createdAt: "", updatedAt: ""
        )
        let row = try XCTUnwrap(WorkBoardCardLiveStatusRowSlice(snapshot: WorkCardSnapshot.build(
            task: task, context: WorkCardSnapshotContext(column: .doing, runtime: runtime, liveStatus: caption)
        )))
        XCTAssertEqual(row.caption(now: now), FriendlyDate.scheduledAction(
            reason: lead, epochSeconds: deadline, action: "retries", now: now))
        XCTAssertFalse(row.caption(now: now).contains("2880"))
        XCTAssertEqual(row.caption(now: Date(timeIntervalSince1970: Double(deadline - 1500))),
                       lead + "; retries in 25 min")
        XCTAssertEqual(row.caption(now: Date(timeIntervalSince1970: Double(deadline))),
                       lead + "; retrying now")
    }

    func testTerminatedHeaderOverridesStaleGerundAndWorkingFallback() {
        for summary in [nil, "working", "running tests"] as [String?] {
            let live = Self.makeLiveState(name: "Dax", activity: .terminated)
            let snapshot = WorkerSlotSnapshot(
                slotId: 1, runId: "exec-1", summary: summary, taskTitle: nil,
                session: nil, live: WorkerSlotLiveSlice(live),
                isPlaceholder: false, cachedPersona: nil, viewerAttachFailure: nil
            )
            XCTAssertEqual(snapshot.headerTitle, "Dax: Exited")
            XCTAssertEqual(snapshot.viewerMissingMessage, "Worker exited")
        }
    }

    func testErroredHeaderKeepsSummaryAndTaskTitle() {
        let live = Self.makeLiveState(name: "Dax", activity: .errored)
        let summarized = WorkerSlotSnapshot(
            slotId: 1, runId: "exec-1", summary: "running tests", taskTitle: nil,
            session: nil, live: WorkerSlotLiveSlice(live),
            isPlaceholder: false, cachedPersona: nil, viewerAttachFailure: nil
        )
        XCTAssertEqual(summarized.headerTitle, "Dax is running tests")
        let titled = WorkerSlotSnapshot(
            slotId: 1, runId: "exec-1", summary: nil, taskTitle: "fix the scraper",
            session: nil, live: WorkerSlotLiveSlice(live),
            isPlaceholder: false, cachedPersona: nil, viewerAttachFailure: nil
        )
        XCTAssertEqual(titled.headerTitle, "Dax: fix the scraper")
    }

    func testHungWarningSurvivesSnapshotAndClearsOnRecovery() throws {
        let client = EngineClient(socketPath: "/tmp/hung-worker-test.sock")
        var payload: [String: Any] = [
            "slot_id": 1, "run_id": "run-hung", "model": "codex", "activity": "working",
            "hung_since": "2026-10-27T12:00:00Z",
        ]
        let hung = try XCTUnwrap(client.parseWorkerLiveState(payload))
        XCTAssertNotNil(WorkerSlotLiveSlice(hung).hungSince)
        let hungSnapshot = WorkerSlotSnapshot.build(
            slot: WorkerSlot(slotId: 1, runId: "run-hung"), liveState: hung
        )
        XCTAssertEqual(hungSnapshot.statusPillLabel, "Hung")
        XCTAssertTrue(hungSnapshot.showsStatusPill)
        XCTAssertEqual(
            AgentActivityState.forDoingCard(
                runtime: nil, liveState: hung, isDispatchPending: false,
                isResolvingConflicts: false, isRemediatingCI: false
            ),
            .waiting(reason: "Hung — driver has stopped responding")
        )
        payload.removeValue(forKey: "hung_since")
        let recovered = try XCTUnwrap(client.parseWorkerLiveState(payload))
        XCTAssertNil(recovered.hungSince)
        let recoveredSnapshot = WorkerSlotSnapshot.build(
            slot: WorkerSlot(slotId: 1, runId: "run-hung"), liveState: recovered
        )
        XCTAssertFalse(recoveredSnapshot.showsStatusPill)
        XCTAssertNotEqual(hungSnapshot, recoveredSnapshot)
        XCTAssertNotEqual(hung, recovered)
        XCTAssertNotEqual(WorkerSlotLiveSlice(hung), WorkerSlotLiveSlice(recovered))
        XCTAssertEqual(AgentActivityState(runtime: nil, liveState: recovered), .active)
    }

    func testEnginePersonaNamesAndPortraits() throws {
        let client = EngineClient(socketPath: "/tmp/persona-test-\(UUID().uuidString).sock")
        let cases: [(String?, String, Bool)] = [
            ("Worf", "Worf", true),
            ("Kirk", "Kirk", true),
            ("Ensign 41", "Ensign 41", false),
            ("Data (Remote)", "Data (Remote)", true),
            (nil, "Worker run-persona", false),
            ("", "Worker run-persona", false),
        ]
        let store = LiveWorkerStateStore()
        var previous: WorkerSlotSnapshot?
        for (name, expected, hasPortrait) in cases {
            var payload: [String: Any] = [
                "slot_id": 1, "run_id": "run-persona",
                "model": "opus", "activity": "working",
            ]
            payload["name"] = name
            let live = try XCTUnwrap(client.parseWorkerLiveState(payload))
            store.update(states: [live])
            XCTAssertEqual(store.byRunID["run-persona"]?.displayName, expected)
            let snapshot = WorkerSlotSnapshot.build(
                slot: WorkerSlot(slotId: 1, runId: "run-persona"),
                liveState: live
            )
            XCTAssertEqual(snapshot.displayName, expected)
            XCTAssertEqual(TrekPortraitGrid.cell(forPersona: snapshot.live?.name) != nil, hasPortrait)
            if let previous { XCTAssertNotEqual(previous, snapshot) }
            previous = snapshot
        }
        let fallback = WorkerSlotSnapshot.build(
            slot: WorkerSlot(slotId: 9, runId: "run-persona"),
            liveState: nil
        )
        XCTAssertEqual(fallback.displayName, "Worker run-persona")
    }

    func testPersonaFollowsTheRunNotTheSlot() throws {
        let client = EngineClient(socketPath: "/tmp/persona-reuse-\(UUID().uuidString).sock")
        func live(run: String, name: String?) throws -> WorkerLiveState {
            var payload: [String: Any] = [
                "slot_id": 1, "run_id": run, "model": "opus", "activity": "working",
            ]
            payload["name"] = name
            return try XCTUnwrap(client.parseWorkerLiveState(payload))
        }
        let store = LiveWorkerStateStore()
        let task = WorkTask(
            id: "task-persona", productID: "product-persona", projectID: nil,
            kind: "task", name: "Reuse a worker slot", description: "",
            status: "active", priority: "medium", ordinal: nil, prURL: nil,
            deletedAt: nil, createdAt: "", updatedAt: ""
        )
        let cases: [(String, String?, String)] = [
            ("run-a", "Worf", "Worf"),
            ("run-b", "Kirk", "Kirk"),
            ("run-c", nil, "Worker run-c"),
        ]
        for (run, name, expected) in cases {
            // Each update replaces the previous occupant of the same slot.
            store.update(states: [try live(run: run, name: name)])
            XCTAssertEqual(Set(store.byRunID.keys), [run])
            let current = try XCTUnwrap(store.byRunID[run])
            let pane = WorkerSlotSnapshot.build(
                slot: WorkerSlot(slotId: 1, runId: run),
                liveState: current
            )
            let card = WorkCardSnapshot.build(
                task: task,
                context: WorkCardSnapshotContext(column: .doing, liveState: current)
            )
            let title = card
            XCTAssertEqual(pane.displayName, expected)
            XCTAssertEqual(title.assignedWorkerName, expected)
            XCTAssertEqual(title.assignedSlotId, 1)
            if name == nil {
                XCTAssertNil(TrekPortraitGrid.cell(forPersona: pane.live?.name))
                XCTAssertNil(TrekIconAssets.portrait(forPersona: pane.displayName))
                XCTAssertNil(TrekIconAssets.portrait(forPersona: title.assignedWorkerName))
            }
        }
    }

    func testTerminalTitleUsesPersonaAndIgnoresShellTitle() {
        let session = TerminalPaneSession(
            id: "run-example", role: .worker(slot: 1),
            launchSpec: TerminalLaunchSpec(
                fontSize: 10, workingDirectory: "/tmp", initialInput: ""
            )
        )
        XCTAssertEqual(session.displayTitle, "Worker example")
        session.setWorkerName("Data (Remote)")
        session.setTitle("Riker")
        XCTAssertEqual(session.displayTitle, "Data (Remote)")
        session.setTitle("")
        XCTAssertEqual(session.displayTitle, "Data (Remote)")
    }

    // MARK: - Exhaustive WorkerLiveState stored-property classification

    /// Fields `WorkerSlotLiveSlice` reads. Each must have a case in
    /// `testRenderedLiveStateFieldsFlipEquality` or the dedicated hung-warning test.
    private static let renderedLiveStateFieldNames: Set<String> = [
        "name",
        "driver",
        "observedModel",
        "activity",
        "liveStatus",
        "recoveryReason",
        "recoveryResumeAt",
        "hungSince",
        "lastEventAt",
        "waitReason",
        "waitExpiresAt",
        "agentType",
        "reviewStage",
        "executionKind",
        "projectName",
        "pool",
        "tmuxHosted",
        "viewerAttachError",
        "workItemId",
        "workItemName",
        "owningWorkItemId",
        "owningWorkItemTitle",
        "workItemShortId",
        "productId",
        "productName",
        "prURL",
        "experiments",
        "conversationFeed",
    ]

    /// `WorkerLiveState` fields the slot snapshot intentionally ignores.
    /// Changing any of these alone must not flip snapshot equality.
    private static let nonRenderedLiveStateFieldNames: Set<String> = [
        "slotId",
        "runId",
        "model",
        "shellPid",
        "currentTool",
        "lastToolEndedAt",
        "liveStatusAt",
        "projectId",
        "hostId",
        "startedAt",
    ]

    func testWorkerLiveStateStoredPropertyClassificationIsExhaustive() {
        let mirrored = Set(
            Mirror(reflecting: Self.makeLiveState()).children.compactMap(\.label)
        )
        let classified = Self.renderedLiveStateFieldNames
            .union(Self.nonRenderedLiveStateFieldNames)
        let overlap = Self.renderedLiveStateFieldNames
            .intersection(Self.nonRenderedLiveStateFieldNames)

        XCTAssertTrue(
            overlap.isEmpty,
            "field(s) listed as both rendered and non-rendered: \(overlap.sorted())"
        )
        XCTAssertEqual(
            mirrored.subtracting(classified).sorted(),
            [],
            """
            WorkerLiveState gained stored properties not classified for \
            WorkerSlotSnapshot. Add each to renderedLiveStateFieldNames \
            (and a flip-equality case) or nonRenderedLiveStateFieldNames \
            (and the non-rendered equality case). Unclassified: \
            \(mirrored.subtracting(classified).sorted())
            """
        )
        XCTAssertEqual(
            classified.subtracting(mirrored).sorted(),
            [],
            """
            Classification lists reference properties Mirror no longer sees \
            on WorkerLiveState (renamed/removed?): \
            \(classified.subtracting(mirrored).sorted())
            """
        )
    }

    // MARK: - Snapshot equality

    func testIdenticalInputsProduceEqualSnapshots() {
        let slot = WorkerSlot(slotId: 1)
        let live = Self.makeLiveState()
        let a = WorkerSlotSnapshot.build(slot: slot, liveState: live)
        let b = WorkerSlotSnapshot.build(slot: slot, liveState: live)
        XCTAssertEqual(a, b)
    }

    func testNonRenderedLiveStateFieldsPreserveEquality() {
        let slot = WorkerSlot(slotId: 1, runId: "exec-1")
        let base = Self.makeLiveState()
        let baseSnap = WorkerSlotSnapshot.build(
            slot: slot,
            liveState: base
        )

        let variants: [WorkerLiveState] = [
            Self.makeLiveState(slotId: 9),
            Self.makeLiveState(runId: "exec-other"),
            Self.makeLiveState(model: "launch-only"),
            Self.makeLiveState(shellPid: 99),
            Self.makeLiveState(currentTool: "Bash"),
            Self.makeLiveState(lastToolEndedAt: "2026-09-01T00:00:00Z"),
            Self.makeLiveState(liveStatusAt: "2026-09-01T00:00:00Z"),
            Self.makeLiveState(projectId: "proj-other"),
            Self.makeLiveState(hostId: "remote-1"),
            Self.makeLiveState(startedAt: "2026-01-01T00:00:00Z"),
        ]
        for other in variants {
            let otherSnap = WorkerSlotSnapshot.build(
                slot: slot,
                liveState: other
            )
            XCTAssertEqual(
                baseSnap,
                otherSnap,
                "unused live-state field flipped snapshot equality: \(other)"
            )
        }
    }

    func testDeclaredWaitIsParsedAndCaptionedOnlyWhileIdle() throws {
        let client = EngineClient(socketPath: "/tmp/wait-test-\(UUID().uuidString).sock")
        let payload: [String: Any] = [
            "slot_id": 1, "run_id": "run-wait", "model": "opus", "activity": "idle",
            "wait_reason": "bazel test", "wait_expires_at": "2026-10-09T12:00:00Z",
        ]
        let live = try XCTUnwrap(client.parseWorkerLiveState(payload))
        XCTAssertEqual(live.waitReason, "bazel test")
        XCTAssertEqual(live.waitExpiresAt, "2026-10-09T12:00:00Z")

        // The clock time is rendered in the viewer's locale and zone, so
        // assert the contract rather than a fixed string.
        let states = [
            AgentActivityState(runtime: nil, liveState: live),
            AgentActivityState.forDoingCard(
                runtime: nil, liveState: live, isDispatchPending: false,
                isResolvingConflicts: false, isRemediatingCI: false
            ),
        ]
        for state in states {
            guard case let .waiting(reason) = state else {
                return XCTFail("expected .waiting; got \(state)")
            }
            XCTAssertTrue(reason.hasPrefix("Waiting: bazel test · until "), reason)
            XCTAssertFalse(reason.contains("2026-10-09T12:00:00Z"), reason)
        }

        // A worker that resumed before the wait expired is active again.
        let resumed = Self.makeLiveState(
            activity: .working, waitReason: "bazel test", waitExpiresAt: "2026-10-09T12:00:00Z"
        )
        XCTAssertEqual(
            AgentActivityState.forDoingCard(
                runtime: nil, liveState: resumed, isDispatchPending: false,
                isResolvingConflicts: false, isRemediatingCI: false
            ),
            .active
        )
    }

    func testPaneSnapshotShowsJobWaitForNormalizedIdle() {
        let slot = WorkerSlot(slotId: 1, runId: "exec-1")
        let idleWait = Self.makeLiveState(
            activity: .idle, liveStatus: nil,
            waitReason: "bazel test", waitExpiresAt: "2026-10-09T12:00:00Z"
        )
        let snap = WorkerSlotSnapshot.build(slot: slot, liveState: idleWait)
        XCTAssertEqual(snap.statusPillLabel, "Waiting")
        let caption = snap.live?.waitCaption
        XCTAssertTrue(caption?.hasPrefix("Waiting: bazel test · until ") == true, caption ?? "nil")

        let overdue = Self.makeLiveState(
            activity: .waitOverdue, liveStatus: nil,
            waitReason: "bazel test", waitExpiresAt: "2026-10-09T12:00:00Z"
        )
        let overdueSnap = WorkerSlotSnapshot.build(slot: slot, liveState: overdue)
        XCTAssertEqual(overdueSnap.statusPillLabel, "Wait overdue")
        XCTAssertEqual(
            overdueSnap.live?.waitCaption,
            AgentActivityState.overdueCaption(reason: "bazel test")
        )

        // A prompt raised mid-turn keeps `.waitingForInput`: still the
        // owner's, so no wait caption even though the reason is carried.
        let midTurn = Self.makeLiveState(activity: .waitingForInput, waitReason: "bazel test")
        let midSnap = WorkerSlotSnapshot.build(slot: slot, liveState: midTurn)
        XCTAssertEqual(midSnap.statusPillLabel, "Waiting")
        XCTAssertNil(midSnap.live?.waitCaption)
        XCTAssertFalse(midSnap.live?.isWaitingOnJob ?? true)

        // A resumed worker with a leftover wait is not waiting.
        let resumed = Self.makeLiveState(activity: .working, waitReason: "bazel test")
        let resumedSnap = WorkerSlotSnapshot.build(slot: slot, liveState: resumed)
        XCTAssertNil(resumedSnap.live?.waitCaption)
        XCTAssertEqual(resumedSnap.statusPillLabel, "Working")
    }

    func testRenderedLiveStateFieldsFlipEquality() {
        let slot = WorkerSlot(slotId: 1, runId: "exec-1")
        let base = Self.makeLiveState()
        let baseSnap = WorkerSlotSnapshot.build(
            slot: slot,
            liveState: base
        )

        let flips: [(String, WorkerLiveState)] = [
            ("name", Self.makeLiveState(name: "Worf")),
            ("driver", Self.makeLiveState(driver: "openrouter")),
            ("observedModel", Self.makeLiveState(observedModel: "amazon/ergo-1.0")),
            ("activity", Self.makeLiveState(activity: .idle)),
            ("liveStatus", Self.makeLiveState(liveStatus: "something else")),
            ("recoveryReason", Self.makeLiveState(recoveryStatus: "recovering from API error")),
            ("recoveryResumeAt", Self.makeLiveState(recoveryStatus: "provider wait", recoveryResumeAt: 1_800_000_000)),
            ("lastEventAt", Self.makeLiveState(lastEventAt: "2026-09-01T00:00:00Z")),
            ("waitReason", Self.makeLiveState(waitReason: "CI build")),
            ("waitExpiresAt", Self.makeLiveState(waitExpiresAt: "2026-09-01T00:00:00Z")),
            ("agentType", Self.makeLiveState(agentType: "review")),
            ("reviewStage", Self.makeLiveState(reviewStage: "consolidation")),
            ("executionKind", Self.makeLiveState(executionKind: "pr_review_guide")),
            ("projectName", Self.makeLiveState(projectName: "Nine")),
            ("pool", Self.makeLiveState(pool: "automation")),
            ("tmuxHosted", Self.makeLiveState(tmuxHosted: false)),
            ("conversationFeed", Self.makeLiveState(conversationFeed: true)),
            ("viewerAttachError", Self.makeLiveState(viewerAttachError: "the app refused the viewer")),
            ("workItemId", Self.makeLiveState(workItemId: "task_header")),
            ("workItemName", Self.makeLiveState(workItemName: "Worker pane header")),
            ("owningWorkItemId", Self.makeLiveState(owningWorkItemId: "task_owner")),
            ("owningWorkItemTitle", Self.makeLiveState(owningWorkItemTitle: "Owning task")),
            ("workItemShortId", Self.makeLiveState(workItemShortId: 42)),
            ("productId", Self.makeLiveState(productId: "prod_boss")),
            ("productName", Self.makeLiveState(productName: "Boss")),
            ("prURL", Self.makeLiveState(prURL: "https://github.com/spinyfin/mono/pull/12")),
            (
                "experiments",
                Self.makeLiveState(
                    experiments: WorkerExperiments(
                        arms: ["terse_worker_output": "treatment"], outcomes: [:],
                        hasLaunchRecord: false, family: [:], familyUnlistedStatus: nil
                    )
                )
            ),
        ]
        for (field, other) in flips {
            let otherSnap = WorkerSlotSnapshot.build(
                slot: slot,
                liveState: other
            )
            XCTAssertNotEqual(
                baseSnap,
                otherSnap,
                "rendered live-state field \(field) did not flip snapshot equality"
            )
        }
    }

    /// The agent pane and the Doing card word the consolidating agent
    /// differently from a parallel reviewer, from the engine's stage alone.
    func testConsolidationStageReadsDifferentlyFromReviewersOnPaneAndCard() throws {
        let client = EngineClient(socketPath: "/tmp/stage-test-\(UUID().uuidString).sock")
        func slice(stage: String?) throws -> WorkerSlotLiveSlice {
            var payload: [String: Any] = [
                "slot_id": 1, "run_id": "exec-1", "model": "m", "shell_pid": 1,
                "activity": "working", "agent_type": "review",
            ]
            payload["review_stage"] = stage
            return WorkerSlotLiveSlice(try XCTUnwrap(client.parseWorkerLiveState(payload)))
        }
        XCTAssertEqual(try slice(stage: "reviewers").badgeLabel, "Reviewing")
        XCTAssertEqual(try slice(stage: nil).badgeLabel, "Reviewing")
        XCTAssertEqual(try slice(stage: "consolidation").badgeLabel, "Consolidating")
        // A stage never relabels a non-review run.
        XCTAssertEqual(AgentType.resolve(wire: "coding", reviewStage: "consolidation"), .coding)

        XCTAssertEqual(AgentActivityState.aiReviewCaption(stage: "reviewers"), "AI review in progress")
        XCTAssertEqual(AgentActivityState.aiReviewCaption(stage: "consolidation"), "Consolidating review findings")
        func cardState(stage: String?) -> AgentActivityState {
            .forDoingCard(
                runtime: nil, liveState: nil, isDispatchPending: false,
                isResolvingConflicts: false, isRemediatingCI: false,
                isAIReviewing: true, aiReviewStage: stage)
        }
        XCTAssertEqual(cardState(stage: "reviewers"), .waiting(reason: "AI review in progress"))
        XCTAssertEqual(cardState(stage: "consolidation"), .waiting(reason: "Consolidating review findings"))
        XCTAssertNotEqual(cardState(stage: "reviewers"), cardState(stage: "consolidation"))
    }

    func testReviewGuideBadgeUsesEngineKind() throws {
        let client = EngineClient(socketPath: "/tmp/guide-test-\(UUID().uuidString).sock")
        func live(kind: String?) throws -> WorkerLiveState {
            var payload: [String: Any] = [
                "slot_id": 1, "run_id": "exec-1", "model": "m", "shell_pid": 1,
                "activity": "working", "agent_type": "review",
            ]
            payload["kind"] = kind
            return try XCTUnwrap(client.parseWorkerLiveState(payload))
        }
        let guide = try live(kind: "pr_review_guide")
        let review = try live(kind: "pr_review")
        XCTAssertEqual(guide.badgeLabel, "Guiding")
        XCTAssertEqual(WorkerSlotLiveSlice(guide).badgeLabel, "Guiding")
        XCTAssertEqual(review.badgeLabel, "Reviewing")
        XCTAssertEqual(WorkerSlotLiveSlice(review).badgeLabel, "Reviewing")
        XCTAssertEqual(try live(kind: nil).badgeLabel, "Reviewing")
        XCTAssertEqual(try live(kind: "future_kind").badgeLabel, "Reviewing")
        XCTAssertNotEqual(guide, review)
        let slot = WorkerSlot(slotId: 1, runId: "exec-1", summary: "generating a review guide")
        let guideSnapshot = WorkerSlotSnapshot.build(slot: slot, liveState: guide)
        let reviewSnapshot = WorkerSlotSnapshot.build(slot: slot, liveState: review)
        XCTAssertEqual(guideSnapshot.headerTitle, reviewSnapshot.headerTitle)
        XCTAssertNotEqual(guideSnapshot, reviewSnapshot)
    }

    func testSlotIdentityFieldsFlipEquality() {
        let base = WorkerSlot(
            slotId: 1,
            runId: "exec-1",
            summary: "fixing the scraper",
            taskTitle: "kanban cards"
        )
        let live = Self.makeLiveState()
        let baseSnap = WorkerSlotSnapshot.build(
            slot: base,
            liveState: live
        )

        XCTAssertNotEqual(
            baseSnap,
            WorkerSlotSnapshot.build(
                slot: WorkerSlot(
                    slotId: 2,
                    runId: base.runId,
                    summary: base.summary,
                    taskTitle: base.taskTitle
                ),
                liveState: live
            )
        )
        XCTAssertNotEqual(
            baseSnap,
            WorkerSlotSnapshot.build(
                slot: WorkerSlot(
                    slotId: base.slotId,
                    runId: "exec-2",
                    summary: base.summary,
                    taskTitle: base.taskTitle
                ),
                liveState: live
            )
        )
        XCTAssertNotEqual(
            baseSnap,
            WorkerSlotSnapshot.build(
                slot: WorkerSlot(
                    slotId: base.slotId,
                    runId: base.runId,
                    summary: "rewriting the fencer",
                    taskTitle: base.taskTitle
                ),
                liveState: live
            )
        )
        XCTAssertNotEqual(
            baseSnap,
            WorkerSlotSnapshot.build(
                slot: WorkerSlot(
                    slotId: base.slotId,
                    runId: base.runId,
                    summary: base.summary,
                    taskTitle: "other title"
                ),
                liveState: live
            )
        )
        var attached = base
        attached.session = Self.makeSession(id: "run-exec-1")
        XCTAssertNotEqual(baseSnap, WorkerSlotSnapshot.build(slot: attached, liveState: live))

    }

    func testNilVsPresentLiveStateFlipsEquality() {
        let slot = WorkerSlot(slotId: 1, runId: "exec-1")
        let with = WorkerSlotSnapshot.build(
            slot: slot,
            liveState: Self.makeLiveState()
        )
        let without = WorkerSlotSnapshot.build(
            slot: slot,
            liveState: nil
        )
        XCTAssertNotEqual(with, without)
    }

    func testSessionIdentityParticipatesInEquality() {
        let sessionA = Self.makeSession(id: "run-a")
        let sessionB = Self.makeSession(id: "run-b")
        var slotA = WorkerSlot(slotId: 1, runId: "a")
        slotA.session = sessionA
        var slotB = WorkerSlot(slotId: 1, runId: "a")
        slotB.session = sessionB
        var slotAAgain = WorkerSlot(slotId: 1, runId: "a")
        slotAAgain.session = sessionA

        let snapA = WorkerSlotSnapshot.build(slot: slotA, liveState: nil)
        let snapB = WorkerSlotSnapshot.build(slot: slotB, liveState: nil)
        let snapA2 = WorkerSlotSnapshot.build(slot: slotAAgain, liveState: nil)
        XCTAssertEqual(snapA, snapA2)
        XCTAssertNotEqual(snapA, snapB)
    }

    // MARK: - WorkerSlotView Equatable

    /// Distinct reveal-work-item handlers must not affect slot equality.
    func testSlotViewEquatableIgnoresClosures() {
        let snap = WorkerSlotSnapshot.build(
            slot: WorkerSlot(slotId: 1),
            liveState: nil
        )
        let runtime = GhosttyRuntime.shared
        let a = WorkerSlotView(
            runtime: runtime, snapshot: snap,
            onRevealWorkItem: { _, _ in XCTFail("First reveal handler must not run during equality") }
        )
        let b = WorkerSlotView(
            runtime: runtime, snapshot: snap,
            onRevealWorkItem: { _, _ in XCTFail("Second reveal handler must not run during equality") }
        )
        XCTAssertEqual(a, b)
    }

    func testSlotViewEquatableTracksSnapshot() {
        let runtime = GhosttyRuntime.shared
        let a = WorkerSlotView(
            runtime: runtime,
            snapshot: WorkerSlotSnapshot.build(
                slot: WorkerSlot(slotId: 1),
                liveState: nil
            )
        )
        let b = WorkerSlotView(
            runtime: runtime,
            snapshot: WorkerSlotSnapshot.build(
                slot: WorkerSlot(slotId: 2),
                liveState: nil
            )
        )
        XCTAssertNotEqual(a, b)
    }

    func testExitedMemberDoesNotConnect() {
        let snapshot = WorkerSlotSnapshot.build(
            slot: WorkerSlot(slotId: 1, runId: "exec-1"),
            liveState: Self.makeLiveState(activity: .terminated, tmuxHosted: true)
        )
        XCTAssertTrue(snapshot.isViewerMissing)
        XCTAssertFalse(snapshot.isViewerConnecting)
        XCTAssertEqual(snapshot.viewerMissingMessage, "Worker exited")
    }

    // MARK: - Viewer-missing card

    func testErroredMemberDoesNotConnect() {
        let snapshot = WorkerSlotSnapshot.build(
            slot: WorkerSlot(slotId: 1, runId: "exec-1"),
            liveState: Self.makeLiveState(activity: .errored, tmuxHosted: true)
        )
        XCTAssertFalse(snapshot.isViewerConnecting)
        XCTAssertEqual(snapshot.viewerMissingMessage, "Worker exited")
    }

    func testAttachedErroredMemberIsNotDimmedAsExited() {
        let snapshot = WorkerSlotSnapshot.build(
            slot: WorkerSlot(slotId: 1, session: Self.makeSession(id: "errored"), runId: "exec-1"),
            liveState: Self.makeLiveState(activity: .errored, tmuxHosted: true)
        )
        XCTAssertEqual(snapshot.bodyKind, .terminal)
        XCTAssertFalse(snapshot.isExited, "The header and attached terminal must retain full opacity")
        XCTAssertTrue(snapshot.live?.isEngineTerminal == true)
    }

    func testDeclinedMemberShowsReason() {
        for reason in ["the execution has ended or is unavailable; waiting for engine cleanup", "no app session is registered"] {
            let snapshot = WorkerSlotSnapshot.build(
                slot: WorkerSlot(slotId: 1, runId: "exec-1"),
                liveState: Self.makeLiveState(tmuxHosted: true, viewerAttachError: reason)
            )
            XCTAssertFalse(snapshot.isViewerConnecting)
            XCTAssertEqual(snapshot.viewerMissingMessage, "Couldn't attach the terminal: \(reason)")
        }
    }

    /// A live member with no viewer and no known failure is still
    /// connecting; the card must say so rather than "not attached".
    func testViewerMissingCardReadsConnectingWhileNothingHasFailed() {
        let slot = WorkerSlot(slotId: 1, runId: "exec-1")
        let connecting = WorkerSlotSnapshot.build(
            slot: slot, liveState: Self.makeLiveState(tmuxHosted: true)
        )
        XCTAssertTrue(connecting.isViewerMissing)
        XCTAssertTrue(connecting.isViewerConnecting)
        XCTAssertEqual(connecting.viewerMissingMessage, "Connecting…")

        // Before any live state has arrived the card is equally honest.
        let preLive = WorkerSlotSnapshot.build(slot: slot, liveState: nil)
        XCTAssertTrue(preLive.isViewerConnecting)
        XCTAssertEqual(preLive.viewerMissingMessage, "Connecting…")

        // A placeholder (released run) is not connecting to anything.
        let placeholder = WorkerSlotSnapshot.build(
            slot: slot, liveState: Self.makeLiveState(tmuxHosted: true), isPlaceholder: true
        )
        XCTAssertFalse(placeholder.isViewerConnecting)

        // Once a viewer exists there is nothing to connect.
        let attached = WorkerSlotSnapshot.build(
            slot: WorkerSlot(
                slotId: 1,
                session: TerminalPaneSession(
                    id: "run-exec-1", role: .worker(slot: 1),
                    launchSpec: TerminalLaunchSpec(fontSize: 10, workingDirectory: "/", initialInput: "")
                ),
                runId: "exec-1"
            ),
            liveState: Self.makeLiveState(tmuxHosted: true)
        )
        XCTAssertFalse(attached.isViewerMissing)
        XCTAssertFalse(attached.isViewerConnecting)
    }

    /// Failure reasons win over "Connecting…", most specific first: the
    /// app's own refusal, then the engine-reported attach error, then a
    /// worker the engine can never attach (no durable tmux identity).
    func testViewerMissingCardShowsTheFailureReasonInsteadOfConnecting() {
        let slot = WorkerSlot(slotId: 1, runId: "exec-1")

        let engineFailed = WorkerSlotSnapshot.build(
            slot: slot,
            liveState: Self.makeLiveState(tmuxHosted: true, viewerAttachError: "request to the app failed: timed out")
        )
        XCTAssertFalse(engineFailed.isViewerConnecting)
        XCTAssertEqual(
            engineFailed.viewerMissingMessage,
            "Couldn't attach the terminal: request to the app failed: timed out"
        )

        let appRefused = WorkerSlotSnapshot.build(
            slot: slot,
            liveState: Self.makeLiveState(tmuxHosted: true, viewerAttachError: "request to the app failed: timed out"),
            viewerAttachFailure: "its slot is still hosting run exec-0"
        )
        XCTAssertFalse(appRefused.isViewerConnecting)
        XCTAssertEqual(
            appRefused.viewerMissingMessage,
            "Couldn't attach the terminal: its slot is still hosting run exec-0",
            "the app's own refusal is the more specific half of the same failed exchange"
        )

        let noIdentity = WorkerSlotSnapshot.build(
            slot: slot, liveState: Self.makeLiveState(tmuxHosted: false)
        )
        XCTAssertFalse(noIdentity.isViewerConnecting)
        XCTAssertEqual(noIdentity.viewerMissingMessage, AgentActivityState.identityUnavailableReason)
    }

    func testViewerAttachFailureFlipsEquality() {
        let slot = WorkerSlot(slotId: 1, runId: "exec-1")
        let live = Self.makeLiveState(tmuxHosted: true)
        let plain = WorkerSlotSnapshot.build(slot: slot, liveState: live)
        let failed = WorkerSlotSnapshot.build(
            slot: slot, liveState: live, viewerAttachFailure: "its slot is busy"
        )
        XCTAssertNotEqual(plain, failed)
        XCTAssertEqual(
            failed,
            WorkerSlotSnapshot.build(slot: slot, liveState: live, viewerAttachFailure: "its slot is busy")
        )
    }

    func testParseWorkerLiveStateReadsViewerAttachError() throws {
        let client = EngineClient(socketPath: "/tmp/viewer-error-test-\(UUID().uuidString).sock")
        let failed = try XCTUnwrap(client.parseWorkerLiveState([
            "slot_id": 3, "run_id": "run-v", "model": "opus", "activity": "working",
            "tmux_hosted": true, "viewer_attach_error": "the app refused the viewer: unknown slot",
        ]))
        XCTAssertEqual(failed.viewerAttachError, "the app refused the viewer: unknown slot")
        let clean = try XCTUnwrap(client.parseWorkerLiveState([
            "slot_id": 3, "run_id": "run-v", "model": "opus", "activity": "working",
        ]))
        XCTAssertNil(clean.viewerAttachError)
        XCTAssertNotEqual(failed, clean, "the attach error participates in live-state equality so a change republishes")
    }

    func testPlaceholderAndViewerMissingFlipEquality() {
        let slot = WorkerSlot(slotId: 1, runId: "exec-1")
        let live = Self.makeLiveState()
        let occupied = WorkerSlotSnapshot.build(slot: slot, liveState: live)
        let placeholder = WorkerSlotSnapshot.build(
            slot: slot, liveState: live, isPlaceholder: true
        )
        let named = WorkerSlotSnapshot.build(
            slot: slot, liveState: live, cachedPersona: "Riker"
        )
        XCTAssertTrue(occupied.isViewerMissing)
        XCTAssertFalse(placeholder.isViewerMissing)
        XCTAssertNotEqual(occupied, placeholder)
        XCTAssertNotEqual(occupied, named)
        XCTAssertEqual(named.displayName, "Riker")
    }

    /// The grid's render rule: a run the engine no longer lists is finished,
    /// with or without its viewer, and never the viewer-missing card with an
    /// "Unknown" type or an "is working" header. "Unknown" is reserved for a
    /// listed run whose wire type is missing or unrecognised.
    func testReleasedRunNeverRendersUnknown() {
        let session = TerminalPaneSession(
            id: "run-exec-1", role: .worker(slot: 1),
            launchSpec: TerminalLaunchSpec(fontSize: 10, workingDirectory: "/tmp", initialInput: "")
        )
        let attached = WorkerSlot(slotId: 1, session: session, runId: "exec-1", summary: "fixing the scraper", taskTitle: "scraper")

        let detachPending = WorkerSlotSnapshot.render(
            runId: "exec-1", viewer: attached, liveState: nil, cachedPersona: "Riker"
        )
        XCTAssertTrue(detachPending.isPlaceholder)
        XCTAssertEqual(detachPending.bodyKind, .placeholder)
        XCTAssertNotNil(detachPending.session)
        XCTAssertTrue(detachPending.session === session)
        XCTAssertEqual(detachPending.headerTitle, "Riker finished")
        XCTAssertNil(detachPending.headerBadge)
        XCTAssertEqual(detachPending.statusPillLabel, "Finished")

        let detached = WorkerSlotSnapshot.render(
            runId: "exec-1", viewer: nil, liveState: nil, cachedPersona: "Riker"
        )
        XCTAssertEqual(detached.bodyKind, .placeholder)
        XCTAssertFalse(detached.isViewerMissing)
        XCTAssertEqual(detached.headerTitle, "Riker finished")
        XCTAssertNil(detached.headerBadge)
        XCTAssertEqual(detached.statusPillLabel, "Finished")
        XCTAssertEqual(detached.slotId, 0)

        // Persona cache already gone: still finished, never "is working", and
        // never named after the raw run id.
        let anonymous = WorkerSlotSnapshot.render(
            runId: "exec-1", viewer: nil, liveState: nil, cachedPersona: nil
        )
        XCTAssertEqual(anonymous.headerTitle, "Worker finished")
        XCTAssertNil(anonymous.headerBadge)

        // A listed run without a viewer is the viewer-missing card with its
        // real type and activity; a missing wire type is the one Unknown.
        let listed = WorkerSlotSnapshot.render(
            runId: "exec-1", viewer: nil, liveState: Self.makeLiveState(slotId: 7, agentType: "coding", pool: "main"),
            cachedPersona: "Riker"
        )
        XCTAssertFalse(listed.isPlaceholder)
        XCTAssertEqual(listed.bodyKind, .viewerMissing)
        XCTAssertTrue(listed.isViewerMissing)
        XCTAssertEqual(listed.slotId, 7)
        XCTAssertEqual(listed.headerBadge, .coding)
        XCTAssertEqual(listed.statusPillLabel, "Working")
        XCTAssertEqual(listed.headerTitle, "Riker is working")
        let untyped = WorkerSlotSnapshot.render(
            runId: "exec-1", viewer: attached, liveState: Self.makeLiveState(agentType: nil),
            cachedPersona: nil
        )
        XCTAssertEqual(untyped.headerBadge, .unknown)
        XCTAssertEqual(untyped.headerTitle, "Worker exec-1 is fixing the scraper")
    }

    func testIdleReplacesKindBadgeUntilWorkResumes() {
        for kind in ["coding", "design", "review", "automation", "answer"] {
            for activity in [WorkerActivity.working, .idle, .working] {
                let snapshot = WorkerSlotSnapshot.render(
                    runId: "exec-1", viewer: nil,
                    liveState: Self.makeLiveState(activity: activity, agentType: kind),
                    cachedPersona: nil
                )
                if activity == .idle {
                    XCTAssertNil(snapshot.headerBadge, kind)
                    XCTAssertEqual(snapshot.statusPillLabel, "Idle")
                } else {
                    XCTAssertNotNil(snapshot.headerBadge, kind)
                }
            }
        }
    }

    func testHeaderTitleFallsBackFromSummaryToTaskTitle() {
        let live = Self.makeLiveState(name: "Crusher")
        let titled = WorkerSlotSnapshot.build(
            slot: WorkerSlot(slotId: 1, runId: "exec-1", summary: nil, taskTitle: "kanban: revision cards"),
            liveState: live
        )
        XCTAssertEqual(titled.headerTitle, "Crusher: kanban: revision cards")
        let bare = WorkerSlotSnapshot.build(slot: WorkerSlot(slotId: 1, runId: "exec-1"), liveState: live)
        XCTAssertEqual(bare.headerTitle, "Crusher is working")
        XCTAssertNil(WorkerSlotSnapshot.build(slot: WorkerSlot(slotId: 1), liveState: nil).statusPillLabel)
    }

    func testParseMembershipMetadata() throws {
        let client = EngineClient(socketPath: "/tmp/meta-test-\(UUID().uuidString).sock")
        let payload: [String: Any] = [
            "slot_id": 3, "run_id": "run-meta", "model": "opus", "activity": "spawning",
            "name": "Riker", "agent_type": "coding", "project_id": "proj-1",
            "project_name": "Nine", "host_id": "local", "started_at": "2026-10-09T00:00:00Z",
            "pool": "main",
        ]
        let live = try XCTUnwrap(client.parseWorkerLiveState(payload))
        XCTAssertEqual(live.agentType, "coding")
        XCTAssertEqual(live.projectId, "proj-1")
        XCTAssertEqual(live.projectName, "Nine")
        XCTAssertEqual(live.hostId, WorkerLiveState.localHostId)
        XCTAssertEqual(live.startedAt, "2026-10-09T00:00:00Z")
        XCTAssertEqual(live.pool, "main")
        XCTAssertEqual(live.badgeType, .coding)
        XCTAssertEqual(live.agentProject, .project(id: "proj-1"))
        XCTAssertTrue(live.isLocalMember)
        XCTAssertFalse(live.isSpokeHosted)
        XCTAssertEqual(live.activity.agentsPaneLabel, "Starting")
    }

    // MARK: - Header driver and model identity

    func testWorkerModelDisplayUsesPlainNamesAndKeepsUnknownIDs() {
        XCTAssertEqual(WorkerModelDisplay.driverName("openrouter"), "OpenRouter")
        XCTAssertEqual(WorkerModelDisplay.driverName("bedrock"), "Bedrock")
        XCTAssertEqual(WorkerModelDisplay.driverName(nil), nil)
        XCTAssertEqual(WorkerModelDisplay.modelName("amazon/ergo-1.0"), "Ergo 1.0")
        XCTAssertEqual(WorkerModelDisplay.modelName("global.amazon.ergo-1.0"), "Ergo 1.0")
        XCTAssertEqual(WorkerModelDisplay.modelName("amazon-bedrock/global.amazon.ergo-1.0"), "Ergo 1.0")
        XCTAssertEqual(WorkerModelDisplay.modelName("deepseek/deepseek-v4.1-flash-1214"), "DeepSeek V4.1 Flash")
        XCTAssertEqual(WorkerModelDisplay.modelName("openrouter/deepseek/deepseek-v4.1-flash-1214"), "DeepSeek V4.1 Flash")
        XCTAssertEqual(
            WorkerModelDisplay.modelName("deepseek/deepseek-v4.1-flash-1214-20250101"),
            "DeepSeek V4.1 Flash"
        )
        XCTAssertEqual(
            WorkerModelDisplay.modelName("deepseek-v4.1-flash-lite"),
            "deepseek-v4.1-flash-lite"
        )
        XCTAssertEqual(WorkerModelDisplay.modelName("claude-opus-4-7"), "Opus 4.7")
        XCTAssertEqual(WorkerModelDisplay.modelName("claude-sonnet-5.5"), "Sonnet 5.5")
        XCTAssertEqual(WorkerModelDisplay.modelName("claude-opus-5.5"), "Opus 5.5")
        XCTAssertEqual(WorkerModelDisplay.modelName("claude-sonnet-4-6[1m]"), "Sonnet 4.6")
        XCTAssertEqual(WorkerModelDisplay.modelName("claude-sonnet-4-20250514"), "Sonnet 4")
        XCTAssertEqual(WorkerModelDisplay.modelName("claude-sonnet-5-5-high"), "Sonnet 5.5")
        XCTAssertEqual(WorkerModelDisplay.modelName("claude-sonnet-4-6-experimental"), "claude-sonnet-4-6-experimental")
        XCTAssertEqual(WorkerModelDisplay.modelName("gpt-6.1-sol"), "GPT-6.1 Sol")
        XCTAssertEqual(WorkerModelDisplay.modelName("some-vendor/new-model-9"), "some-vendor/new-model-9")
        XCTAssertNil(WorkerModelDisplay.modelName(""))
        XCTAssertNil(WorkerModelDisplay.modelName("   "))
        XCTAssertNil(WorkerModelDisplay.modelName("unknown"))
    }

    func testModelIDOmitsUnknownMarkers() {
        XCTAssertNil(WorkerModelDisplay.modelID("unknown"))
        XCTAssertNil(WorkerModelDisplay.modelID("Unknown driver"))
        XCTAssertEqual(WorkerModelDisplay.modelID("amazon/ergo-1.0"), "amazon/ergo-1.0")
        let identity = WorkerModelIdentity(driver: "bedrock", model: "unknown")
        XCTAssertNil(identity.exactModelID)
        XCTAssertEqual(identity.displayText, "Bedrock")
        XCTAssertEqual(identity.tooltip, "Bedrock")
    }

    func testHeaderIdentityShowsDriverAndModelAndDriverOnlyBeforeKnown() {
        let openRouter = Self.makeLiveState(
            model: "opus", observedModel: "amazon/ergo-1.0", driver: "openrouter"
        )
        let openRouterSnap = WorkerSlotSnapshot.build(
            slot: WorkerSlot(slotId: 1, runId: "exec-1"), liveState: openRouter
        )
        XCTAssertEqual(openRouterSnap.workerIdentity?.displayText, "OpenRouter · Ergo 1.0")
        XCTAssertEqual(openRouterSnap.workerIdentity?.tooltip, "OpenRouter · amazon/ergo-1.0")
        XCTAssertEqual(openRouterSnap.workerIdentity?.accessibilityLabel, "Driver OpenRouter, model Ergo 1.0")
        XCTAssertTrue(openRouterSnap.hasHeaderMetadataLine)

        let bedrock = Self.makeLiveState(
            model: "opus", observedModel: "global.amazon.ergo-1.0", driver: "bedrock"
        )
        let bedrockSnap = WorkerSlotSnapshot.build(
            slot: WorkerSlot(slotId: 1, runId: "exec-1"), liveState: bedrock
        )
        XCTAssertEqual(bedrockSnap.workerIdentity?.displayText, "Bedrock · Ergo 1.0")

        let pending = Self.makeLiveState(model: "amazon/ergo-1.0", observedModel: nil, driver: "openrouter")
        let pendingSnap = WorkerSlotSnapshot.build(
            slot: WorkerSlot(slotId: 1, runId: "exec-1"), liveState: pending
        )
        XCTAssertEqual(pendingSnap.workerIdentity?.displayText, "OpenRouter")
        XCTAssertEqual(pendingSnap.workerIdentity?.accessibilityLabel, "Driver OpenRouter")
        XCTAssertTrue(pendingSnap.hasHeaderMetadataLine)
    }

    func testParseWorkerLiveStateReadsDriverAndAllowsMissingModel() throws {
        let client = EngineClient(socketPath: "/tmp/driver-parse-\(UUID().uuidString).sock")
        let live = try XCTUnwrap(client.parseWorkerLiveState([
            "slot_id": 1, "run_id": "run-driver", "model": "amazon/ergo-1.0",
            "observed_model": "amazon/ergo-1.0",
            "driver": "openrouter", "activity": "working",
        ]))
        XCTAssertEqual(live.driver, "openrouter")
        XCTAssertEqual(live.observedModel, "amazon/ergo-1.0")
        XCTAssertEqual(WorkerSlotLiveSlice(live).workerIdentity.displayText, "OpenRouter · Ergo 1.0")
        let launchOnly = try XCTUnwrap(client.parseWorkerLiveState([
            "slot_id": 3, "run_id": "run-launch", "model": "amazon/ergo-1.0",
            "driver": "openrouter", "activity": "spawning",
        ]))
        XCTAssertNil(launchOnly.observedModel)
        XCTAssertEqual(WorkerSlotLiveSlice(launchOnly).workerIdentity.displayText, "OpenRouter")
        let pending = try XCTUnwrap(client.parseWorkerLiveState([
            "slot_id": 2, "run_id": "run-pending", "driver": "bedrock", "activity": "spawning",
        ]))
        XCTAssertEqual(pending.driver, "bedrock")
        XCTAssertEqual(WorkerSlotLiveSlice(pending).workerIdentity.displayText, "Bedrock")
    }

    // MARK: - Header work-item / PR links

    func testHeaderWorkLinksShowsTaskAndPR() {
        let live = Self.makeLiveState(
            workItemId: "task_header",
            workItemName: "Worker pane header",
            workItemShortId: 42,
            productId: "prod_boss",
            prURL: "https://github.com/spinyfin/mono/pull/3356"
        )
        let snap = WorkerSlotSnapshot.build(
            slot: WorkerSlot(slotId: 1, runId: "exec-1"),
            liveState: live
        )
        let links = snap.headerWorkLinks
        XCTAssertEqual(links?.workItemId, "task_header")
        XCTAssertEqual(links?.productId, "prod_boss")
        XCTAssertEqual(links?.shortIdLabel, "T42")
        XCTAssertEqual(links?.title, "Worker pane header")
        XCTAssertEqual(links?.prURL, "https://github.com/spinyfin/mono/pull/3356")
        XCTAssertEqual(links?.prLabel, "mono#3356")
    }

    func testHeaderWorkLinksLeadWithProductAndProject() {
        let live = Self.makeLiveState(
            projectName: "ISEE practice: platform",
            workItemId: "task_header",
            workItemName: "Worker pane header",
            workItemShortId: 11,
            productId: "prod_isse",
            productName: "isse",
            prURL: "https://github.com/spinyfin/isse/pull/6"
        )
        let links = WorkerSlotSnapshot.build(slot: WorkerSlot(slotId: 1, runId: "exec-1"), liveState: live)
            .headerWorkLinks
        XCTAssertEqual(links?.productName, "isse")
        XCTAssertEqual(links?.projectName, "ISEE practice: platform")
        XCTAssertEqual(links?.shortIdLabel, "T11")
        XCTAssertEqual(links?.prLabel, "isse#6")

        // No project (a chore) and no PR yet: both parts are left out.
        let chore = Self.makeLiveState(
            workItemId: "task_chore", workItemShortId: 12, productId: "prod_isse", productName: "isse"
        )
        let choreLinks = WorkerSlotSnapshot.build(slot: WorkerSlot(slotId: 1, runId: "exec-1"), liveState: chore)
            .headerWorkLinks
        XCTAssertEqual(choreLinks?.productName, "isse")
        XCTAssertNil(choreLinks?.projectName)
        XCTAssertNil(choreLinks?.prLabel)
    }

    func testHeaderWorkLinksOmitsPRWhenNone() {
        let live = Self.makeLiveState(
            workItemId: "task_header",
            workItemName: "Worker pane header",
            workItemShortId: 42,
            productId: "prod_boss"
        )
        let snap = WorkerSlotSnapshot.build(
            slot: WorkerSlot(slotId: 1, runId: "exec-1"),
            liveState: live
        )
        let links = snap.headerWorkLinks
        XCTAssertEqual(links?.shortIdLabel, "T42")
        XCTAssertEqual(links?.title, "Worker pane header")
        XCTAssertNil(links?.prURL)
        XCTAssertNil(links?.prLabel)
    }

    func testHeaderWorkLinksNilWithoutWorkItem() {
        let unbound = WorkerSlotSnapshot.build(
            slot: WorkerSlot(slotId: 1, runId: "exec-1"),
            liveState: Self.makeLiveState()
        )
        XCTAssertNil(unbound.headerWorkLinks)

        let emptyId = WorkerSlotSnapshot.build(
            slot: WorkerSlot(slotId: 1, runId: "exec-1"),
            liveState: Self.makeLiveState(workItemId: "", workItemShortId: 42, productId: "prod_boss")
        )
        XCTAssertNil(emptyId.headerWorkLinks)

        let noShortId = WorkerSlotSnapshot.build(
            slot: WorkerSlot(slotId: 1, runId: "exec-1"),
            liveState: Self.makeLiveState(workItemId: "task_header", productId: "prod_boss")
        )
        XCTAssertNil(noShortId.headerWorkLinks)

        let noLive = WorkerSlotSnapshot.build(
            slot: WorkerSlot(slotId: 1),
            liveState: nil
        )
        XCTAssertNil(noLive.headerWorkLinks)
    }

    func testPullRequestCompactLabelDropsOwner() {
        XCTAssertEqual(
            WorkerSlotSnapshot.pullRequestCompactLabel(from: "https://github.com/spinyfin/mono/pull/3356"),
            "mono#3356"
        )
        XCTAssertEqual(
            WorkerSlotSnapshot.pullRequestCompactLabel(from: "https://www.github.com/spinyfin/checkleft/pull/12"),
            "checkleft#12"
        )
        XCTAssertNil(WorkerSlotSnapshot.pullRequestCompactLabel(from: "https://gitlab.com/spinyfin/mono/-/merge_requests/1"))
        XCTAssertNil(WorkerSlotSnapshot.pullRequestCompactLabel(from: "not-a-url"))
        XCTAssertEqual(WorkerSlotSnapshot.shortIdLabel(workItemId: "task_header", shortId: 42), "T42")
        XCTAssertEqual(WorkerSlotSnapshot.shortIdLabel(workItemId: "chore_header", shortId: 7), "T7")
        XCTAssertEqual(WorkerSlotSnapshot.shortIdLabel(workItemId: "proj_header", shortId: 9), "P9")
    }

    func testReviewGuideHeaderRevealsOwningTask() throws {
        let client = EngineClient(socketPath: "/tmp/guide-header.sock")
        let live = try XCTUnwrap(client.parseWorkerLiveState([
            "slot_id": 1, "run_id": "run-guide", "model": "opus", "activity": "working",
            "work_item_id": "prgc_comparison", "work_item_name": "Review guide: PR title",
            "owning_work_item_id": "task_owner", "owning_work_item_title": "Owning task",
            "work_item_short_id": 42, "product_id": "prod_boss",
        ]))
        let links = WorkerSlotSnapshot.build(
            slot: WorkerSlot(slotId: 1, runId: "run-guide"), liveState: live
        ).headerWorkLinks
        XCTAssertEqual(live.workItemId, "prgc_comparison")
        XCTAssertEqual(links?.workItemId, "task_owner")
        XCTAssertEqual(links?.title, "Owning task")
        XCTAssertEqual(links?.shortIdLabel, "T42")
    }

    func testParseHeaderWorkItemFields() throws {
        let client = EngineClient(socketPath: "/tmp/header-links-\(UUID().uuidString).sock")
        let payload: [String: Any] = [
            "slot_id": 1, "run_id": "run-header", "model": "opus", "activity": "working",
            "work_item_id": "task_header",
            "work_item_name": "Worker pane header",
            "work_item_short_id": 42,
            "product_id": "prod_boss",
            "pr_url": "https://github.com/spinyfin/mono/pull/3356",
        ]
        let live = try XCTUnwrap(client.parseWorkerLiveState(payload))
        XCTAssertEqual(live.workItemId, "task_header")
        XCTAssertEqual(live.workItemName, "Worker pane header")
        XCTAssertEqual(live.workItemShortId, 42)
        XCTAssertEqual(live.productId, "prod_boss")
        XCTAssertEqual(live.prURL, "https://github.com/spinyfin/mono/pull/3356")
        let links = WorkerSlotLiveSlice(live)
        XCTAssertEqual(links.workItemShortId, 42)
        XCTAssertEqual(links.prURL, "https://github.com/spinyfin/mono/pull/3356")
    }

    // MARK: - WorkersDetailView Equatable

    /// Reveal-work-item handlers must not participate in `==` — otherwise
    /// every ContentView re-render would defeat `.equatable()`
    /// and re-lay-out all 40 slots.
    func testDetailViewEquatableIgnoresClosures() {
        let workspace = WorkersWorkspaceModel()
        let liveStates = LiveWorkerStateStore()
        let remotePanes = RemotePaneViewerModel()
        let a = WorkersDetailView(
            workspace: workspace,
            liveStates: liveStates,
            remotePanes: remotePanes,
            isVisible: true,
            onRevealWorkItem: { _, _ in XCTFail("First reveal handler must not run during equality") }
        )
        let b = WorkersDetailView(
            workspace: workspace,
            liveStates: liveStates,
            remotePanes: remotePanes,
            isVisible: true,
            onRevealWorkItem: { _, _ in XCTFail("Second reveal handler must not run during equality") }
        )
        XCTAssertEqual(a, b)
    }

    func testDetailViewEquatableTracksVisibility() {
        let workspace = WorkersWorkspaceModel()
        let liveStates = LiveWorkerStateStore()
        let remotePanes = RemotePaneViewerModel()
        let visible = WorkersDetailView(
            workspace: workspace,
            liveStates: liveStates,
            remotePanes: remotePanes,
            isVisible: true
        )
        let hidden = WorkersDetailView(
            workspace: workspace,
            liveStates: liveStates,
            remotePanes: remotePanes,
            isVisible: false
        )
        XCTAssertNotEqual(visible, hidden)
    }

    func testDetailViewEquatableIgnoresUnrelatedStoreIdentityStability() {
        // Same workspace + live-state objects → equal, which is what lets
        // ContentView skip Agents body on an unrelated ChatViewModel publish.
        let workspace = WorkersWorkspaceModel()
        let liveStates = LiveWorkerStateStore()
        let remotePanes = RemotePaneViewerModel()
        let a = WorkersDetailView(
            workspace: workspace,
            liveStates: liveStates,
            remotePanes: remotePanes,
            isVisible: true
        )
        let otherWorkspace = WorkersWorkspaceModel()
        let c = WorkersDetailView(
            workspace: otherWorkspace,
            liveStates: liveStates,
            remotePanes: remotePanes,
            isVisible: true
        )
        XCTAssertNotEqual(a, c)
    }

    // MARK: - Helpers

    private static func makeSession(id: String) -> TerminalPaneSession {
        TerminalPaneSession(
            id: id,
            role: .worker(slot: 1),
            launchSpec: TerminalLaunchSpec(
                fontSize: 12,
                workingDirectory: "/tmp",
                initialInput: ""
            )
        )
    }

    private static func makeLiveState(
        name: String? = nil,
        slotId: Int = 1,
        runId: String = "exec-1",
        model: String = "m",
        observedModel: String? = nil,
        shellPid: Int32 = 1,
        lastEventAt: String? = "t",
        currentTool: String? = nil,
        lastToolEndedAt: String? = nil,
        activity: WorkerActivity = .working,
        liveStatus: String? = "Building",
        liveStatusAt: String? = "t",
        recoveryStatus: String? = nil,
        recoveryResumeAt: Int64? = nil,
        tmuxHosted: Bool? = nil,
        waitReason: String? = nil,
        waitExpiresAt: String? = nil,
        agentType: String? = nil,
        reviewStage: String? = nil,
        executionKind: String? = nil,
        projectId: String? = nil,
        projectName: String? = nil,
        hostId: String? = nil,
        startedAt: String? = nil,
        pool: String? = nil,
        viewerAttachError: String? = nil,
        workItemId: String? = nil,
        workItemName: String? = nil,
        owningWorkItemId: String? = nil,
        owningWorkItemTitle: String? = nil,
        workItemShortId: Int? = nil,
        productId: String? = nil,
        productName: String? = nil,
        prURL: String? = nil,
        driver: String? = nil,
        experiments: WorkerExperiments = .notRecorded,
        conversationFeed: Bool = false
    ) -> WorkerLiveState {
        WorkerLiveState(
            name: name,
            slotId: slotId,
            runId: runId,
            model: model,
            observedModel: observedModel,
            shellPid: shellPid,
            lastEventAt: lastEventAt,
            currentTool: currentTool,
            lastToolEndedAt: lastToolEndedAt,
            activity: activity,
            liveStatus: liveStatus,
            liveStatusAt: liveStatusAt,
            recoveryStatus: recoveryStatus,
            tmuxHosted: tmuxHosted,
            recoveryResumeAt: recoveryResumeAt,
            waitReason: waitReason,
            waitExpiresAt: waitExpiresAt,
            agentType: agentType,
            reviewStage: reviewStage,
            executionKind: executionKind,
            projectId: projectId,
            projectName: projectName,
            hostId: hostId,
            startedAt: startedAt,
            pool: pool,
            viewerAttachError: viewerAttachError,
            workItemId: workItemId,
            workItemName: workItemName,
            owningWorkItemId: owningWorkItemId,
            owningWorkItemTitle: owningWorkItemTitle,
            workItemShortId: workItemShortId,
            productId: productId,
            productName: productName,
            prURL: prURL,
            driver: driver,
            experiments: experiments,
            conversationFeed: conversationFeed
        )
    }
}
