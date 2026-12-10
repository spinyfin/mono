import XCTest
@testable import Boss

@MainActor
final class NavigatorAgentTabTests: XCTestCase {
    private func ref(_ execution: String = "execution") -> TranscriptViewerRef {
        TranscriptViewerRef(taskId: "root", preselectExecutionId: execution)
    }

    private func activity(_ execution: String = "execution") -> NavigatorActivity {
        NavigatorActivity(executionId: execution, taskId: "root", runId: "run")
    }

    private func root(
        section: String, detail: String = "activity", waitKind: String? = nil,
        activities: [[String: Any]] = [["execution_id": "execution", "task_id": "root", "run_id": "run"]],
        failed: Bool = false
    ) -> WorkTask {
        var task = NavigatorTestFixture.task("root", section: section)
        var reason: [String: Any] = ["type": waitKind == nil ? "active" : "wait", "activity": "revising"]
        if let waitKind { reason["wait"] = ["kind": waitKind] }
        task.navigator = NavigatorProjection.parse([
            "version": 1, "root_task_id": "root", "root": [
                "section": section, "sort_key": "0", "default_detail": detail,
                "reason": reason, "reason_label": "Reason",
                "revisions": ["open": 0, "total": 0], "activities": activities,
            ],
        ])
        if failed {
            task.dispatchFailedReason = "cube_workspace_lease_failed"
            task.dispatchFailedError = "could not lease a workspace"
        }
        return task
    }

    private func model(_ root: WorkTask, worker: WorkerActivity? = nil,
                       executions: [ExecutionVM] = []) -> ChatViewModel {
        let model = NavigatorTestFixture.model([root])
        model.selectWorkCard("root")
        model.setWorkViewMode(.navigator)
        if let worker {
            model.applyEventForTest(.workerLiveStatesList(states: [WorkerLiveState(
                name: "Riker", slotId: 3, runId: "run", model: "claude-opus", shellPid: 0,
                lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil, activity: worker,
                liveStatus: nil, liveStatusAt: nil, recoveryStatus: nil, tmuxHosted: true
            )]))
        }
        if !executions.isEmpty { model.executionsByTaskID["root"] = executions }
        return model
    }

    private func execution(status: String, id: String = "last") -> ExecutionVM {
        ExecutionVM(id: id, workItemId: "root", kind: "task", status: status, driver: nil, model: nil,
                    effortLevel: nil, runId: "run-\(id)", startedAt: "1", endedAt: "2",
                    startedDate: Date(timeIntervalSince1970: 1), endedDate: Date(timeIntervalSince1970: 2))
    }

    private func agent(_ model: ChatViewModel) -> WorkNavigatorAgent {
        WorkNavigatorAgent(context: NavigatorDetailContext(
            model: model, root: model.navigatorSelectedTask!, ask: nil, isReadOnly: false
        ), workspace: nil)
    }

    // MARK: Default tab

    func testWorkingRootsOpenOnAgentAndOthersKeepTheirDefault() {
        let cases: [(String, WorkTask, NavigatorDetailSlot)] = [
            ("working with a live run", root(section: "working"), .agent),
            ("starting run", root(section: "backlog", waitKind: "starting", activities: []), .agent),
            ("in review keeps Review", root(section: "working", detail: "review"), .review),
            ("done", root(section: "landed", activities: []), .activity),
            ("backlog", root(section: "backlog", activities: []), .activity),
            ("working with no run", root(section: "working", activities: []), .activity),
        ]
        for (label, task, expected) in cases {
            XCTAssertEqual(NavigatorDefaultTab.slot(for: task.navigator!.root!), expected, label)
            let model = model(task)
            XCTAssertEqual(model.navigator.tab, expected, "\(label): selecting the root applies the rule")
            XCTAssertTrue(model.navigator.tabs.contains(.agent), "\(label): Agent is always offered")
        }
    }

    func testManualTabChoiceSticksWhileTheRootStaysSelected() {
        let task = root(section: "working")
        let model = model(task)
        XCTAssertEqual(model.navigator.tab, .agent)
        model.navigator.tab = .history
        model.selectNavigatorRoot("root")
        NavigatorTestFixture.snapshot(model, [task])
        XCTAssertEqual(model.navigator.tab, .history, "Reselecting or refreshing does not reset a manual choice")
        model.navigator.tab = .activity
        NavigatorTestFixture.snapshot(model, [root(section: "working", activities: [])])
        XCTAssertEqual(model.navigator.tab, .activity)
    }

    // MARK: Agent tab states

    func testLiveWorkerShowsThePane() {
        for worker in [WorkerActivity.working, .waitingForInput, .waitingOnWork, .waitOverdue, .idle] {
            let state = agent(model(root(section: "working"), worker: worker)).state
            XCTAssertEqual(state, .live, "\(worker)")
            XCTAssertTrue(state.showsPane)
        }
    }

    func testSpawningOnlyWhileARunIsGenuinelyStarting() {
        XCTAssertEqual(agent(model(root(section: "working"), worker: .spawning)).state, .spawning)
        XCTAssertEqual(agent(model(root(section: "working"))).state, .spawning,
                       "Listed by the engine but not yet reported by the worker store")
        let starting = root(section: "backlog", waitKind: "starting", activities: [])
        XCTAssertEqual(agent(model(starting)).state, .spawning)
    }

    func testEndedRunStatesItAndLinksTheTranscript() {
        XCTAssertEqual(agent(model(root(section: "working"), worker: .terminated)).state, .ended(transcript: ref()))
        let gone = root(section: "backlog", activities: [])
        let state = agent(model(gone, executions: [execution(status: "completed")])).state
        XCTAssertEqual(state, .ended(transcript: TranscriptViewerRef(taskId: "root", preselectExecutionId: "last")))
        XCTAssertFalse(state.showsPane)
    }

    func testFailedRunCarriesItsErrorAndTranscript() {
        let errored = agent(model(root(section: "working"), worker: .errored)).state
        guard case .failed(_, let transcript) = errored else { return XCTFail("\(errored)") }
        XCTAssertEqual(transcript, ref())

        let dispatchFailed = root(section: "backlog", waitKind: "failed", activities: [], failed: true)
        let state = agent(model(dispatchFailed)).state
        guard case .failed(let summary, _) = state else { return XCTFail("\(state)") }
        XCTAssertEqual(summary, "could not lease a workspace")

        let lastFailed = root(section: "backlog", activities: [])
        let afterFail = agent(model(lastFailed, executions: [execution(status: "failed")])).state
        guard case .failed = afterFail else { return XCTFail("\(afterFail)") }
    }

    func testNeverStartedHasNoRunToShowOrLink() {
        let state = agent(model(root(section: "backlog", activities: []))).state
        XCTAssertEqual(state, .neverStarted)
        XCTAssertFalse(state.showsPane)
    }

    func testAStartingRunReplacesTheOneThatEndedBeforeIt() {
        var inputs = NavigatorAgentInputs()
        inputs.selected = activity("old")
        inputs.starting = true
        XCTAssertEqual(NavigatorAgentState.resolve(inputs), .spawning)
    }

    // MARK: No stale footer

    func testActivityTabNoLongerHostsThePaneOrAStartingStrip() {
        let model = model(root(section: "working"), worker: .working)
        let view = WorkNavigatorActivity(context: NavigatorDetailContext(
            model: model, root: model.navigatorSelectedTask!, ask: nil, isReadOnly: false
        ))
        XCTAssertEqual(view.variant, .working)
        let slot = WorkNavigatorTerminalSlot(selected: activity(), ended: false, isLive: true,
                                             isActive: true, workspace: WorkersWorkspaceModel())
        XCTAssertEqual(slot.pendingText, "Connecting to the agent pane…",
                       "A live run with no pane yet says it is connecting, never a generic 'Agent starting…'")
    }
}
