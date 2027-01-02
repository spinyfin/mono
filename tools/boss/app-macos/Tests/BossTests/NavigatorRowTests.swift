import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class NavigatorRowTests: XCTestCase {
    func testRegisteredBodyRetainsLocalStateAcrossMovementAndTabChanges() {
        let model = NavigatorTestFixture.model([NavigatorTestFixture.task()])
        model.selectWorkCard("root")
        model.navigator.tab = .activity
        var appearances: [UUID] = []
        var readOnlyValues: [Bool] = []
        var registry = NavigatorDetailRegistry()
        registry.register(.activity) { context in
            readOnlyValues.append(context.isReadOnly)
            return AnyView(NavigatorSlotProbe { appearances.append($0) })
        }
        let host = NSHostingView(rootView: WorkNavigatorDetail(model: model, registry: registry))
        host.frame = NSRect(x: 0, y: 0, width: 600, height: 600)
        func settle() {
            host.layoutSubtreeIfNeeded()
            RunLoop.current.run(until: Date().addingTimeInterval(0.05))
        }
        settle()
        XCTAssertEqual(appearances.count, 1)
        model.navigator.tab = .history
        NavigatorTestFixture.snapshot(model, [NavigatorTestFixture.task(section: "landed", detail: "review")])
        settle()
        model.navigator.tab = .activity
        settle()
        XCTAssertEqual(appearances.count, 1, "Moving into a collapsed section must not recreate the registered body")
        XCTAssertEqual(readOnlyValues.last, true, "Disconnected integrations must receive read-only context")
        model.isConnected = true
        settle()
        XCTAssertEqual(readOnlyValues.last, false)
    }

    func testWireDecodingIncludesFoldedUnknownAndOmittedFields() throws {
        let projection = try XCTUnwrap(NavigatorTestFixture.task().navigator)
        XCTAssertEqual(projection.root?.activities.first?.executionId, "execution")
        XCTAssertEqual(projection.root?.commands.first?.kind, "open_pr")
        XCTAssertNil(NavigatorTestFixture.task("revision", rootID: "root").navigator?.root)
        let unknown = NavigatorProjection.parse([
            "version": 1, "root_task_id": "root", "root": [
                "section": "backlog", "sort_key": "a", "default_detail": "future_detail",
                "reason": ["type": "future_reason"], "reason_label": "Waiting for something new",
                "revisions": ["open": 0, "total": 0],
            ],
        ])
        XCTAssertEqual(unknown?.root?.reason.type, "future_reason")
        XCTAssertEqual(unknown?.root?.actions, [])
        XCTAssertEqual(unknown?.root?.activities, [])
        XCTAssertEqual(unknown?.root?.commands, [])
    }

    func testCompatibilityDoesNotGuessMissingOrUnknownSections() {
        var legacy = NavigatorTestFixture.task()
        legacy.navigator = nil
        let model = NavigatorTestFixture.model([legacy])
        XCTAssertNotNil(model.navigatorCompatibilityMessage)
        model.selectWorkCard("root")
        model.setWorkViewMode(.navigator)
        XCTAssertNil(model.selectedWorkCardID, "Unsupported tasks have no Navigator selection")
        model.setWorkViewMode(.kanban)
        XCTAssertEqual(model.selectedWorkCardID, "root")
        legacy.sourceAutomationId = "automation"
        NavigatorTestFixture.snapshot(model, [legacy, NavigatorTestFixture.task("supported")])
        XCTAssertNil(model.navigatorCompatibilityMessage)
        XCTAssertEqual(model.navigatorVisibleRows.map(\.id), ["supported"])
        let unknown = NavigatorTestFixture.task(section: "future_section")
        let working = NavigatorTestFixture.task("supported", section: "working")
        NavigatorTestFixture.snapshot(model, [unknown, working])
        XCTAssertNil(model.navigatorCompatibilityMessage,
                     "An unrecognized section must not hide the rest of the navigator")
        XCTAssertEqual(unknown.navigator?.root?.knownSection, nil)
        XCTAssertEqual(model.navigatorSection(for: unknown), .backlog)
        let backlogIDs = model.navigatorSections.first { $0.section == .backlog }?.rows.map(\.id) ?? []
        XCTAssertEqual(backlogIDs, ["root"])
        XCTAssertEqual(model.navigatorSections.first { $0.section == .working }?.rows.map(\.id), ["supported"])
    }

    func testParserCarriesProjectionAndFutureVersionDisablesNavigator() throws {
        let client = EngineClient(socketPaths: ["/tmp/navigator-parser.sock"])
        let wire: [String: Any] = [
            "id": "root", "product_id": "product", "kind": "task", "name": "Root", "description": "Brief",
            "status": "todo", "created_at": "", "updated_at": "",
            "navigator": ["version": 2, "root_task_id": "root"],
        ]
        let task = try XCTUnwrap(client.parseTask(wire))
        XCTAssertEqual(task.navigator?.version, 2)
        XCTAssertNotNil(NavigatorTestFixture.model([task]).navigatorCompatibilityMessage)
    }

    func testRowsAtNarrowStandardAndWideWidthsKeepAccessibleIndicators() throws {
        var task = NavigatorTestFixture.task()
        task.name = "A long task title that must truncate without pushing questions or health out of view"
        task.prMergeableState = "conflicting"
        task.ciRequiredState = "fail"
        task.reviewRequiredState = "changes_requested"
        let row = NavigatorRow(task: task, projection: try XCTUnwrap(task.navigator?.root), matchingAskID: nil, section: .working)
        for (width, showsIndicators): (CGFloat, Bool) in [(220, false), (280, true), (360, true), (520, true)] {
            let presentation = NavigatorRowPresentation(row: row, project: "Navigation", width: width)
            XCTAssertEqual(presentation.showsSecondaryIndicators, showsIndicators)
            XCTAssertTrue(presentation.accessibilityLabel.contains("Merge conflict"))
            XCTAssertTrue(presentation.accessibilityLabel.contains("CI fail"))
            XCTAssertTrue(presentation.accessibilityLabel.contains("Review changes requested"))
            XCTAssertTrue(presentation.accessibilityLabel.contains("1 questions"))
            XCTAssertTrue(presentation.accessibilityLabel.contains(task.name))
            let view = WorkNavigatorRow(row: row, project: "Navigation", width: width, isSelected: true, isWorkerActive: false)
                .frame(width: width).background(Color(nsColor: .windowBackgroundColor))
            let host = NSHostingView(rootView: view)
            host.frame = NSRect(origin: .zero, size: host.fittingSize)
            XCTAssertEqual(host.bounds.width, width, accuracy: 1)
            // The project sidebar's row, under the insets its List applies.
            let sidebarRow = NSHostingView(rootView: WorkSidebarFilterRow(
                title: "Navigation", subtitle: nil, systemImage: "folder", isSelected: true, trailing: nil
            ).padding(SidebarRowStyle.rowInsets).frame(width: width))
            XCTAssertEqual(host.bounds.height, sidebarRow.fittingSize.height, accuracy: 1)
            try capture(host, name: "navigator-row-\(Int(width))")
        }
        let large = NSHostingView(rootView: WorkNavigatorRow(row: row, project: "Navigation", width: 260, isSelected: false, isWorkerActive: false)
            .dynamicTypeSize(.accessibility3).frame(width: 260).background(Color(nsColor: .windowBackgroundColor)))
        large.frame = NSRect(origin: .zero, size: large.fittingSize)
        XCTAssertEqual(large.bounds.width, 260, accuracy: 1)
        XCTAssertEqual(large.bounds.height, 52, accuracy: 1)
        try capture(large, name: "navigator-row-large-text")
    }

    func testWorkingRowAccessibilityDistinguishesActiveAndIdle() throws {
        let task = NavigatorTestFixture.task(section: "working")
        let row = NavigatorRow(task: task, projection: try XCTUnwrap(task.navigator?.root), matchingAskID: nil, section: .working)
        let idle = NavigatorRowPresentation(row: row, project: nil, width: 260)
        let active = NavigatorRowPresentation(row: row, project: nil, width: 260, isWorkerActive: true)
        XCTAssertTrue(idle.accessibilityLabel.contains("Worker idle"))
        XCTAssertTrue(active.accessibilityLabel.contains("Worker active"))
    }

    func testAccessibilityLabelIncludesShortIDOnlyWhenPresent() throws {
        var task = NavigatorTestFixture.task()
        task.shortID = 42
        var row = NavigatorRow(task: task, projection: try XCTUnwrap(task.navigator?.root), matchingAskID: nil, section: .working)
        XCTAssertTrue(NavigatorRowPresentation(row: row, project: nil, width: 260).accessibilityLabel.contains("ID T42"))
        task.shortID = nil
        row = NavigatorRow(task: task, projection: try XCTUnwrap(task.navigator?.root), matchingAskID: nil, section: .working)
        XCTAssertFalse(NavigatorRowPresentation(row: row, project: nil, width: 260).accessibilityLabel.contains("ID T"))
    }

    func testRevealRepublishesNavigatorChromeWhenSelectionIsAlreadyVisible() {
        let model = NavigatorTestFixture.model([NavigatorTestFixture.task()])
        model.setWorkViewMode(.navigator)
        model.selectWorkCard("root")
        model.revealNavigatorSelection()
        model.presentationUpdates.flush()
        XCTAssertEqual(model.navigator.selectedRootID, "root")
        XCTAssertFalse(model.navigatorCollapsed.contains(.working))
        XCTAssertTrue(model.workSearchText.isEmpty)

        let chrome = WorkPresentationValue(updates: model.presentationUpdates) {
            NavigatorChromeValue(model: model)
        }
        var publications = 0
        let subscription = chrome.objectWillChange.sink { publications += 1 }
        for action in 0..<3 {
            let before = chrome.value
            if action == 0 {
                model.revealNavigatorSelection()
            } else {
                model.moveNavigatorSelection(by: action == 1 ? -1 : 1, edge: true)
            }
            model.presentationUpdates.flush()
            XCTAssertEqual(publications, action + 1, "Each reveal must reach the scroll observer")
            XCTAssertNotEqual(chrome.value.revealGeneration, before.revealGeneration)
            XCTAssertEqual(chrome.value.revealGeneration, model.navigator.revealGeneration)
            XCTAssertEqual(chrome.value.selectedRootID, before.selectedRootID)
            XCTAssertEqual(chrome.value.collapsed, before.collapsed)
            XCTAssertEqual(chrome.value.searchText, before.searchText)
            XCTAssertEqual(chrome.value.sections, before.sections)
        }
        model.presentationUpdates.flush()
        XCTAssertEqual(publications, 3, "A completed reveal must not replay on a later flush")
        withExtendedLifetime(subscription) {}
    }

    func testWorkerTicksDoNotInvalidateNavigatorChromeOrUnrelatedRows() throws {
        let task = NavigatorTestFixture.task("root", section: "working")
        let model = NavigatorTestFixture.model([task])
        func worker(_ run: String, _ activity: WorkerActivity, _ status: String) -> WorkerLiveState {
            WorkerLiveState(slotId: 1, runId: run, model: "fixture", shellPid: 0, lastEventAt: nil,
                currentTool: nil, lastToolEndedAt: nil, activity: activity, liveStatus: status,
                liveStatusAt: nil, recoveryStatus: nil, tmuxHosted: true)
        }
        var chromeReads = 0
        let chrome = WorkPresentationValue(updates: model.presentationUpdates) {
            chromeReads += 1
            return NavigatorChromeValue(model: model)
        }
        let row = NavigatorRow(task: task, projection: try XCTUnwrap(task.navigator?.root), matchingAskID: nil, section: .working)
        let rowState = NavigatorRowLiveState(model: model, row: row)
        var chromeChanges = 0
        var rowChanges = 0
        let subscriptions = [
            chrome.objectWillChange.sink { chromeChanges += 1 },
            rowState.objectWillChange.sink { rowChanges += 1 },
        ]
        for tick in 0..<100 {
            model.liveWorkerStates.update(states: (0..<20).map { worker("other-\($0)", .working, "tick \(tick)") })
            model.presentationUpdates.flush()
        }
        XCTAssertEqual(chromeChanges, 0)
        XCTAssertEqual(chromeReads, 1, "Live-only ticks must not rederive navigator chrome")
        XCTAssertEqual(rowChanges, 0, "A row must ignore other workers' ticks")
        model.liveWorkerStates.update(states: [worker("execution", .working, "go")])
        model.presentationUpdates.flush()
        XCTAssertEqual(rowChanges, 1)
        XCTAssertTrue(rowState.isWorkerActive)
        withExtendedLifetime(subscriptions) {}
    }

    func testReviewerLiveTickStillRefreshesAReviewRow() throws {
        var task = NavigatorTestFixture.task("review-root", section: "ready")
        task.status = "in_review"
        let model = NavigatorTestFixture.model([task])
        let row = NavigatorRow(
            task: task, projection: try XCTUnwrap(task.navigator?.root),
            matchingAskID: nil, section: .ready
        )
        let rowState = NavigatorRowLiveState(model: model, row: row)
        var rowChanges = 0
        let subscription = rowState.objectWillChange.sink { rowChanges += 1 }
        func worker(_ run: String, slot: Int, kind: String? = nil, prURL: String? = nil, hung: Bool = false) -> WorkerLiveState {
            WorkerLiveState(
                slotId: slot, runId: run, model: "fixture", shellPid: 0, lastEventAt: nil,
                currentTool: nil, lastToolEndedAt: nil, activity: .working, liveStatus: "reviewing",
                liveStatusAt: nil, recoveryStatus: nil, tmuxHosted: true, executionKind: kind,
                hungSince: hung ? "2026-12-09T00:00:00Z" : nil, prURL: prURL
            )
        }
        model.liveWorkerStates.update(states: [worker("unrelated", slot: 1)])
        model.presentationUpdates.flush()
        XCTAssertEqual(rowChanges, 0, "A row without extra attached workers must ignore unrelated live ticks")
        XCTAssertTrue(rowState.attentionStatuses.isEmpty)
        model.liveWorkerStates.update(states: [
            worker("unrelated", slot: 1),
            worker("review-run", slot: 2, kind: "pr_review", prURL: task.prURL, hung: true),
        ])
        model.presentationUpdates.flush()
        XCTAssertEqual(rowChanges, 1, "A newly attached hung reviewer must refresh the review row")
        XCTAssertTrue(rowState.attentionStatuses.contains { $0.id == .worker && $0.needsHumanAttention })
        withExtendedLifetime(subscription) {}
    }

    func testActiveDetectionMapsLiveWorkerStateToRow() throws {
        let task = NavigatorTestFixture.task(section: "working")
        let row = NavigatorRow(task: task, projection: try XCTUnwrap(task.navigator?.root), matchingAskID: nil, section: .working)
        func live(_ id: String, _ activity: WorkerActivity) -> WorkerLiveState {
            WorkerLiveState(slotId: 1, runId: id, model: "model", shellPid: 1, lastEventAt: nil, currentTool: nil,
                            lastToolEndedAt: nil, activity: activity, liveStatus: nil, liveStatusAt: nil,
                            recoveryStatus: nil, tmuxHosted: nil)
        }
        typealias P = NavigatorRowPresentation
        XCTAssertTrue(P.isWorkerActive(row: row, liveStates: ["execution": live("execution", .working)]))
        XCTAssertFalse(P.isWorkerActive(row: row, liveStates: ["execution": live("execution", .idle)]))
        XCTAssertFalse(P.isWorkerActive(row: row, liveStates: ["other": live("other", .working)]))
        XCTAssertFalse(P.isWorkerActive(row: row, liveStates: ["run": live("run", .working)]))
        XCTAssertFalse(P.isWorkerActive(row: row, liveStates: [:]))
    }

    func testKindAndHealthIconsCaptureRepresentativeRows() throws {
        let stack = try iconLegend()
            .padding(12)
            .frame(width: 400)
            .background(Color(nsColor: .windowBackgroundColor))
        let host = NSHostingView(rootView: stack)
        host.frame = NSRect(origin: .zero, size: host.fittingSize)
        try capture(host, name: "navigator-row-icons-light")
        host.appearance = NSAppearance(named: .darkAqua)
        try capture(host, name: "navigator-row-icons-dark")
    }

    func testQueueOnlyFailureDoesNotReadAsFailedPRChecks() {
        var task = NavigatorTestFixture.task()
        task.ciRequiredState = "fail"
        task.ciRequiredDetail = #"[{"name":"merge-group","surface":"merge_queue","pr_head_ci_state":"success"}]"#
        XCTAssertEqual(WorkCardStatus.prCiState(task), "success")
        task.ciRequiredDetail = #"[{"name":"merge-group","surface":"merge_queue","pr_head_ci_state":"fail"}]"#
        XCTAssertEqual(WorkCardStatus.prCiState(task), "fail")
        task.ciRequiredDetail = nil
        XCTAssertEqual(WorkCardStatus.prCiState(task), "fail")
    }

    func testChoresAndTasksShareAKindSymbolAndRevisionsDoNotCollideWithConflicts() throws {
        XCTAssertEqual(try presentation(kind: "chore").symbol, "wrench.and.screwdriver")
        XCTAssertEqual(try presentation(kind: "task").symbol, "wrench.and.screwdriver")
        XCTAssertEqual(try presentation(kind: "project_task").symbol, "wrench.and.screwdriver")
        XCTAssertEqual(try presentation(kind: "revision").symbol, "arrow.triangle.2.circlepath")
        XCTAssertEqual(try presentation(kind: "design").symbol, "pencil.and.outline")
        XCTAssertEqual(try presentation(kind: "followup").symbol, "arrow.turn.down.right")
        XCTAssertEqual(try presentation(kind: "investigation").symbol, "magnifyingglass")

        let conflict = try presentation(kind: "task", mergeable: "conflicting")
        XCTAssertEqual(conflict.health, NavigatorRowHealth(label: "Merge conflict", symbol: "arrow.triangle.branch", tint: .warning))
        XCTAssertTrue(conflict.accessibilityLabel.contains("Merge conflict"))
        XCTAssertEqual(conflict.healthFacts, ["Merge conflict"])

        let deferred = try presentation(kind: "task", mergeable: "conflicting", deferred: true)
        XCTAssertEqual(deferred.health, conflict.health)
        XCTAssertTrue(deferred.accessibilityLabel.contains("Merge conflict"))
        XCTAssertEqual(deferred.healthFacts, ["Merge conflict", "Conflict resolves on merge"])

        let failed = try presentation(kind: "task", ci: "fail")
        XCTAssertEqual(failed.health, NavigatorRowHealth(label: "CI failed", symbol: "xmark.circle", tint: .failure))
        XCTAssertTrue(failed.accessibilityLabel.contains("CI failed"))

        let revisionConflict = try presentation(kind: "revision", mergeable: "conflicting")
        XCTAssertEqual(revisionConflict.symbol, "arrow.triangle.2.circlepath")
        XCTAssertEqual(revisionConflict.health?.symbol, "arrow.triangle.branch")
        XCTAssertNotEqual(revisionConflict.symbol, revisionConflict.health?.symbol)
    }

    func testAccessibilityAnnouncesEachCIStateOnceWithAndWithoutConflict() throws {
        for (state, label) in [("fail", "CI failed"), ("in_progress", "CI pending"), ("success", "CI passed")] {
            for mergeable in ["mergeable", "conflicting"] {
                let row = try presentation(kind: "task", mergeable: mergeable, ci: state)
                let parts = row.accessibilityLabel.components(separatedBy: ", ")
                XCTAssertEqual(parts.filter { $0.hasPrefix("CI ") }, [label])
                XCTAssertTrue(row.healthFacts.contains(label))
                if mergeable == "conflicting" {
                    XCTAssertEqual(parts.filter { $0 == "Merge conflict" }.count, 1)
                }
            }
        }
    }

    func testHealthPriorityKeepsSuppressedFactsAccessible() throws {
        var task = NavigatorTestFixture.task()
        task.prMergeableState = "conflicting"
        task.ciRequiredState = "fail"
        task.reviewRequiredState = "changes_requested"
        func presentation() throws -> NavigatorRowPresentation {
            NavigatorRowPresentation(row: NavigatorRow(task: task, projection: try XCTUnwrap(task.navigator?.root),
                                                       matchingAskID: nil, section: .working), project: nil, width: 260)
        }
        XCTAssertEqual(try presentation().health, NavigatorRowHealth(label: "Merge conflict", symbol: "arrow.triangle.branch", tint: .warning))
        task.conflictResolutionDeferred = true
        XCTAssertEqual(try presentation().health, NavigatorRowHealth(label: "Merge conflict", symbol: "arrow.triangle.branch", tint: .warning))
        XCTAssertTrue(try presentation().accessibilityLabel.contains("Merge conflict"))
        XCTAssertTrue(try presentation().healthFacts.contains("Conflict resolves on merge"))
        task.conflictResolutionDeferred = false
        task.prMergeableState = "mergeable"
        XCTAssertEqual(try presentation().health, NavigatorRowHealth(label: "CI failed", symbol: "xmark.circle", tint: .failure))
        XCTAssertTrue(try presentation().accessibilityLabel.contains("CI failed"))
        task.ciRequiredState = "in_progress"
        XCTAssertEqual(try presentation().health?.label, "Review changes requested")
        task.reviewRequiredState = "approved"
        XCTAssertEqual(try presentation().health?.label, "CI pending")
        XCTAssertTrue(try presentation().accessibilityLabel.contains("Review approved"))
        task.ciRequiredState = "success"
        XCTAssertEqual(try presentation().health?.label, "Review approved")
        task.reviewRequiredState = nil
        XCTAssertEqual(try presentation().health?.label, "CI passed")
        task.ciRequiredState = "unknown"
        XCTAssertNil(try presentation().health)
        XCTAssertTrue(try presentation().accessibilityLabel.contains("CI unknown"))
    }

    func testReadyRowsOmitTheGreenCheckHealthIcon() throws {
        var task = NavigatorTestFixture.task(section: "ready")
        task.ciRequiredState = "success"
        task.reviewRequiredState = "approved"
        let ready = NavigatorRowPresentation(
            row: NavigatorRow(task: task, projection: try XCTUnwrap(task.navigator?.root), matchingAskID: nil, section: .ready),
            project: nil, width: 360)
        XCTAssertNil(ready.health)
        XCTAssertTrue(ready.accessibilityLabel.contains("CI passed"))
        XCTAssertTrue(ready.accessibilityLabel.contains("Review approved"))
        task = NavigatorTestFixture.task(section: "working")
        task.ciRequiredState = "success"
        task.reviewRequiredState = "approved"
        let working = NavigatorRowPresentation(
            row: NavigatorRow(task: task, projection: try XCTUnwrap(task.navigator?.root), matchingAskID: nil, section: .working),
            project: nil, width: 360)
        XCTAssertEqual(working.health?.label, "Review approved")
    }

    func testDetailSlotsAndNavigatorRenderWithoutProductionEngine() throws {
        var root = NavigatorTestFixture.task()
        root.prMergeableState = "conflicting"
        root.ciRequiredState = "fail"
        root.reviewRequiredState = "changes_requested"
        let model = NavigatorTestFixture.model([root, NavigatorTestFixture.task("revision", rootID: "root")])
        model.setWorkViewMode(.navigator)
        model.selectWorkCard("root")
        for slot in NavigatorDetailSlot.allCases {
            model.navigator.tab = slot
            let host = NSHostingView(rootView: WorkNavigatorView(model: model).frame(width: 1000, height: 650))
            host.frame = NSRect(x: 0, y: 0, width: 1000, height: 650)
            try capture(host, name: "navigator-\(slot.rawValue)")
        }
    }

    func testNavigatorRendersReadyAsTheFirstSection() throws {
        let ready = NavigatorTestFixture.task("ready", section: "ready", order: "0")
        let working = NavigatorTestFixture.task("working", section: "working", order: "1")
        let attention = NavigatorTestFixture.task("attention", section: "needs_attention", order: "2")
        let model = NavigatorTestFixture.model([ready, working, attention])
        model.setWorkViewMode(.navigator)
        model.selectWorkCard("ready")
        let host = NSHostingView(rootView: WorkNavigatorView(model: model).frame(width: 1000, height: 650))
        host.frame = NSRect(x: 0, y: 0, width: 1000, height: 650)
        try capture(host, name: "navigator-ready-section")
        XCTAssertEqual(model.navigatorSections.map(\.section.title),
                       ["Ready", "Working", "Needs attention", "Backlog", "Merging", "Landed"])
        XCTAssertEqual(model.navigatorSections[0].rows.map(\.id), ["ready"])
    }

    func testNavigatorRowAttentionStatusesShowOnlyRedStates() throws {
        // Non-red clean PR: zero attention icons.
        var clean = NavigatorTestFixture.task("clean", section: "ready")
        clean.status = "in_review"
        clean.ciRequiredState = "success"
        clean.prMergeableState = "mergeable"
        clean.aiReviewState = "reviewed_all_clear"

        // Non-red amber/blue states (CI running, AI findings, deferred conflict): zero attention icons.
        var nonRed = NavigatorTestFixture.task("non-red", section: "working")
        nonRed.status = "in_review"
        nonRed.ciRequiredState = "in_progress"
        nonRed.aiReviewState = "reviewed_with_findings"
        nonRed.prMergeableState = "conflicting"
        nonRed.conflictResolutionDeferred = true

        // Red states across all 5 status slots.
        var allRed = NavigatorTestFixture.task("all-red", section: "needs_attention")
        allRed.status = "in_review"
        allRed.shortID = 99
        allRed.ciRequiredState = "fail"
        allRed.blockedReason = "ci_failure_exhausted"
        allRed.aiReviewState = "not_reviewed"
        allRed.reviewBlockedCategory = "review_gave_up"
        allRed.prMergeableState = "conflicting"
        allRed.mergePopoverStatus = WorkMergePopoverStatus(
            summary: "Merge: conflicts", detail: "The pull request has merge conflicts.", tone: "attention"
        )
        allRed.hasInProgressRevision = true
        allRed.inProgressRevisionStatus = StatusReasonSummary(
            tone: "attention", summary: "needs attention", detail: "Blocked on decision"
        )

        let model = NavigatorTestFixture.model([clean, nonRed, allRed])
        let runtime = WorkTaskRuntime(
            workItemID: allRed.id, executionStatus: "running", runStatus: "running",
            executionID: "exec-hung", dispatchRetryAt: nil, dispatchWaitReason: nil, dispatchWaitSince: nil
        )
        let hung = WorkerLiveState(
            name: "Spock", slotId: 1, runId: "exec-hung", model: "fixture", shellPid: 0,
            lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil, activity: .working,
            liveStatus: "Hung", liveStatusAt: nil, recoveryStatus: nil, tmuxHosted: true,
            hungSince: "2026-12-09T00:00:00Z", workItemId: allRed.id
        )
        model.taskRuntimesByID[allRed.id] = runtime
        model.liveWorkerStates.update(states: [hung])
        model.presentationUpdates.flush()

        func rowState(for task: WorkTask) throws -> NavigatorRowLiveState {
            let row = NavigatorRow(
                task: task, projection: try XCTUnwrap(task.navigator?.root),
                matchingAskID: nil, section: model.navigatorSection(for: task)
            )
            return NavigatorRowLiveState(model: model, row: row)
        }

        XCTAssertTrue(try rowState(for: clean).attentionStatuses.isEmpty,
                      "Clean green states must add no extra row icons")
        XCTAssertTrue(try rowState(for: nonRed).attentionStatuses.isEmpty,
                      "Amber/blue non-red states must add no extra row icons")

        let redState = try rowState(for: allRed)
        XCTAssertEqual(redState.attentionStatuses.map(\.id), [.ci, .aiReview, .merge, .worker, .revision])
        XCTAssertTrue(redState.attentionStatuses.allSatisfy(\.needsHumanAttention))
        let cardSnapshot = model.workCardSnapshot(
            for: allRed, column: allRed.boardColumn, isSelected: false, isFrontierHighlighted: false,
            boardStyle: .classic, liveState: model.workerLiveState(forTaskID: allRed.id),
            attachedWorkers: model.attachedWorkersForStatus(for: allRed, column: allRed.boardColumn).attached
        )
        XCTAssertEqual(cardSnapshot.statuses, model.workCardStatuses(for: allRed),
                       "Navigator statuses must equal the statuses the kanban card renders")
        XCTAssertEqual(redState.attentionStatuses, cardSnapshot.statuses.filter(\.needsHumanAttention),
                       "Row attention icons must come from the exact same WorkCardStatus rule as kanban cards")

        let redRow = NavigatorRow(
            task: allRed, projection: try XCTUnwrap(allRed.navigator?.root),
            matchingAskID: nil, section: model.navigatorSection(for: allRed)
        )
        let redPresentation = NavigatorRowPresentation(
            row: redRow, project: "Mono", width: 360, isWorkerActive: false,
            attentionStatuses: redState.attentionStatuses
        )
        XCTAssertFalse(redPresentation.showsHealthIcon,
                       "Duplicate legacy health glyph is suppressed when red status icon already shows it")
        let rowView = WorkNavigatorRow(
            row: redRow, project: "Mono", width: 360, isSelected: false, isWorkerActive: false,
            attentionStatuses: redState.attentionStatuses, model: model
        ).frame(width: 360).background(Color(nsColor: .windowBackgroundColor))
        let host = NSHostingView(rootView: rowView)
        host.frame = NSRect(origin: .zero, size: host.fittingSize)
        XCTAssertEqual(host.bounds.height, 35, accuracy: 1, "Red-state icons must keep row height compact")
        try capture(host, name: "navigator-row-red-icons")
    }

    func testDetailHeaderUsesSharedStatusesRevisionsAndIsolatesLiveUpdates() throws {
        var root = NavigatorTestFixture.task("root", section: "needs_attention", project: "alpha")
        root.status = "in_review"
        root.shortID = 4480
        root.priority = "high"
        root.effortLevel = "medium"
        root.reasoning = "investigation"
        root.ciRequiredState = "success"
        root.aiReviewState = "reviewed_with_findings"
        root.prMergeableState = "conflicting"
        root.hasInProgressRevision = true

        let revisions: [WorkTask] = (1...5).map { seq in
            var rev = NavigatorTestFixture.task("rev-\(seq)", project: "alpha", rootID: root.id)
            rev.name = "Revision \(seq) title"
            rev.parentTaskId = root.id
            rev.revisionSeq = seq
            rev.revisionParentPrUrl = root.prURL
            rev.status = seq == 5 ? "blocked" : "in_review"
            rev.blockedReason = seq == 5 ? "human" : nil
            return rev
        }

        let model = NavigatorTestFixture.model([root] + revisions)
        model.setWorkViewMode(.navigator)
        model.selectWorkCard(root.id)
        model.selectNavigatorRoot(root.id)
        model.presentationUpdates.flush()

        let detailState = NavigatorDetailState(model: model)
        XCTAssertEqual(detailState.value.statuses, model.workCardStatuses(for: root))
        XCTAssertEqual(detailState.value.statuses.map(\.id), [.ci, .aiReview, .merge, .worker, .revision])
        XCTAssertEqual(detailState.value.revisions.map(\.revisionSeq), [1, 2, 3, 4, 5])
        XCTAssertEqual(detailState.value.revisions.last?.blockedReason, "human")

        // Collapse behavior: defaults to 3 visible rows, expands to all 5.
        let collapsed = WorkCardRevisionsList.visibleRevisions(
            from: detailState.value.revisions,
            collapsedLimit: WorkCardRevisionsList.defaultHeaderCollapsedLimit,
            isExpanded: false
        )
        XCTAssertEqual(collapsed.map(\.id), ["rev-1", "rev-2", "rev-3"])
        let expanded = WorkCardRevisionsList.visibleRevisions(
            from: detailState.value.revisions,
            collapsedLimit: WorkCardRevisionsList.defaultHeaderCollapsedLimit,
            isExpanded: true
        )
        XCTAssertEqual(expanded.map(\.id), ["rev-1", "rev-2", "rev-3", "rev-4", "rev-5"])

        // Selecting a revision updates Navigator document selection and tab.
        model.navigator.tab = .history
        WorkNavigatorDetail.selectRevision(detailState.value.revisions[1], root: root, model: model)
        XCTAssertEqual(model.navigator.tab, .activity)
        XCTAssertEqual(model.navigatorDocument(for: root.id), .historical)
        XCTAssertEqual(model.navigatorDocumentTask(for: root).id, "rev-2")

        // Unrelated live worker ticks publish neither the header nor its status row.
        // A hung selected worker updates the row independently of the header.
        var publications = 0
        var statusPublications = 0
        let subscription = detailState.objectWillChange.sink { publications += 1 }
        let statusSubscription = detailState.status.objectWillChange.sink { statusPublications += 1 }
        model.liveWorkerStates.update(states: [WorkerLiveState(
            slotId: 9, runId: "unrelated-run", model: "fixture", shellPid: 0, lastEventAt: nil,
            currentTool: nil, lastToolEndedAt: nil, activity: .working, liveStatus: "tick",
            liveStatusAt: nil, recoveryStatus: nil, tmuxHosted: true
        )])
        model.presentationUpdates.flush()
        XCTAssertEqual(publications, 0, "Unrelated worker ticks must not invalidate detail header")
        XCTAssertEqual(statusPublications, 0, "Unrelated worker ticks must not invalidate status icons")

        model.taskRuntimesByID[root.id] = WorkTaskRuntime(
            workItemID: root.id, executionStatus: "running", runStatus: "running",
            executionID: "selected-run", dispatchRetryAt: nil, dispatchWaitReason: nil, dispatchWaitSince: nil
        )
        model.liveWorkerStates.update(states: [WorkerLiveState(
            name: "Data", slotId: 1, runId: "selected-run", model: "fixture", shellPid: 0,
            lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil, activity: .working,
            liveStatus: "Hung", liveStatusAt: nil, recoveryStatus: nil, tmuxHosted: true,
            hungSince: "2026-12-09T00:00:00Z", workItemId: root.id
        )])
        model.presentationUpdates.flush()
        XCTAssertEqual(publications, 0, "Worker status changes must not rebuild the surrounding header")
        XCTAssertGreaterThanOrEqual(statusPublications, 1)
        XCTAssertEqual(detailState.value.statuses.first(where: { $0.id == .worker })?.tone, .attention)
        withExtendedLifetime((subscription, statusSubscription)) {}

        // The header shows the shared status row and revisions list from this value.
        XCTAssertTrue(detailState.value.showsStatusRow)
        XCTAssertTrue(detailState.value.showsRevisions)
        XCTAssertEqual(detailState.value.statuses.map(\.id), [.ci, .aiReview, .merge, .worker, .revision])

        // Render detail header cleanly at narrow and wide widths.
        for width: CGFloat in [320, 800] {
            let host = NSHostingView(
                rootView: WorkNavigatorDetail(model: model)
                    .frame(width: width, height: 500)
                    .background(Color(nsColor: .windowBackgroundColor))
            )
            host.frame = NSRect(x: 0, y: 0, width: width, height: 500)
            try capture(host, name: "navigator-detail-header-\(Int(width))")
        }
    }

    private func capture<V: View>(_ host: NSHostingView<V>, name: String) throws {
        if host.appearance == nil {
            host.appearance = NSAppearance(named: .aqua)
        }
        for _ in 0..<3 {
            host.layoutSubtreeIfNeeded()
            RunLoop.current.run(until: Date().addingTimeInterval(0.02))
        }
        host.layoutSubtreeIfNeeded()
        let rep = try XCTUnwrap(host.bitmapImageRepForCachingDisplay(in: host.bounds))
        host.cacheDisplay(in: host.bounds, to: rep)
        let data = try XCTUnwrap(rep.representation(using: .png, properties: [:]))
        XCTAssertGreaterThan(data.count, 100)
        if let output = ProcessInfo.processInfo.environment["TEST_UNDECLARED_OUTPUTS_DIR"] {
            try data.write(to: URL(fileURLWithPath: output).appendingPathComponent(name + ".png"))
        }
    }

    private func presentation(kind: String, mergeable: String? = nil, deferred: Bool = false, ci: String? = nil) throws -> NavigatorRowPresentation {
        var task = NavigatorTestFixture.task(kind: kind)
        task.prMergeableState = mergeable
        task.conflictResolutionDeferred = deferred
        task.ciRequiredState = ci
        return NavigatorRowPresentation(
            row: NavigatorRow(task: task, projection: try XCTUnwrap(task.navigator?.root), matchingAskID: nil, section: .working),
            project: nil, width: 360
        )
    }

    private func iconLegend() throws -> some View {
        let specs: [(name: String, kind: String, mergeable: String?, deferred: Bool, ci: String?)] = [
            ("Chore", "chore", nil, false, nil),
            ("Task", "task", nil, false, nil),
            ("Project task", "project_task", nil, false, nil),
            ("Revision", "revision", nil, false, nil),
            ("Design", "design", nil, false, nil),
            ("Followup", "followup", nil, false, nil),
            ("Merge conflict", "task", "conflicting", false, nil),
            ("Deferred conflict", "task", "conflicting", true, nil),
            ("CI failed", "task", nil, false, "fail"),
            ("Revision with conflict", "revision", "conflicting", false, nil),
        ]
        let rows: [NavigatorRow] = try specs.map { spec in
            var task = NavigatorTestFixture.task(kind: spec.kind)
            task.name = spec.name
            task.prMergeableState = spec.mergeable
            task.conflictResolutionDeferred = spec.deferred
            task.ciRequiredState = spec.ci
            return NavigatorRow(task: task, projection: try XCTUnwrap(task.navigator?.root), matchingAskID: nil, section: .working)
        }
        return VStack(alignment: .leading, spacing: 4) {
            ForEach(Array(rows.enumerated()), id: \.offset) { _, row in
                WorkNavigatorRow(row: row, project: "Navigation", width: 360, isSelected: false, isWorkerActive: false)
            }
        }
    }
}

private struct NavigatorSlotProbe: View {
    @State private var identity = UUID()
    let appeared: (UUID) -> Void
    var body: some View { Text("Registered body").onAppear { appeared(identity) } }
}
