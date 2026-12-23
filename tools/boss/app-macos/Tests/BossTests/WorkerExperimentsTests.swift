import XCTest
@testable import Boss

/// The worker card's token-experiment caption: it states the recorded arms,
/// says so when none were recorded, and distinguishes a treatment that was
/// applied from one that was drawn but not applied.
@MainActor
final class WorkerExperimentsTests: XCTestCase {
    private func parse(_ experiments: [String: Any]?) throws -> WorkerLiveState {
        let client = EngineClient(socketPath: "/tmp/worker-experiments-test.sock")
        var payload: [String: Any] = ["slot_id": 1, "run_id": "run-exp", "model": "claude", "activity": "working"]
        if let experiments { payload["experiments"] = experiments }
        return try XCTUnwrap(client.parseWorkerLiveState(payload))
    }

    func testMissingExperimentsAreStatedAsNotRecorded() throws {
        let live = try parse(nil)
        XCTAssertNil(live.experiments.arms)
        XCTAssertEqual(live.experiments.caption, "Experiments: not recorded")
    }

    func testAppliedTreatmentReadsInPlainLanguage() throws {
        let live = try parse([
            "arms": ["terse_worker_output": "treatment"],
            "launch": ["launch_id": 3, "applications": ["terse_worker_output": ["applied": true]]],
        ])
        XCTAssertEqual(live.experiments.caption, "Experiment: terse output (treatment, applied)")
    }

    func testDrawnButNotAppliedTreatmentNamesTheReason() throws {
        let live = try parse([
            "arms": ["delta_rereview": "treatment", "terse_worker_output": "control"],
            "launch": [
                "launch_id": 1,
                "applications": ["delta_rereview": ["applied": false, "reason": "review_role"]],
            ],
        ])
        let lines = live.experiments.lines
        XCTAssertEqual(lines.count, 2)
        XCTAssertTrue(
            lines.contains(
                "Experiment: delta re-review (treatment drawn, not applied: only applies to a specific review role; this run is not one)"
            )
        )
        XCTAssertTrue(lines.contains("Experiment: terse output (control)"))
        XCTAssertEqual(live.experiments.caption, "\(lines[0]) +1 more")
    }

    func testTreatmentWithoutLaunchRecordIsNotClaimedAsApplied() throws {
        let live = try parse(["arms": ["terse_worker_output": "treatment"]])
        XCTAssertEqual(live.experiments.caption, "Experiment: terse output (treatment, no launch record)")
    }

    func testAppliedUnsplitTreatmentIsShownAsApplied() throws {
        let live = try parse([
            "arms": ["terse_worker_output": "unsplit"],
            "launch": ["launch_id": 3, "applications": ["terse_worker_output": ["applied": true]]],
        ])
        XCTAssertEqual(live.experiments.caption, "Experiment: terse output (unsplit, applied)")
    }

    func testUnsplitTreatmentNotAppliedNamesTheReason() throws {
        let live = try parse([
            "arms": ["delta_rereview": "unsplit"],
            "launch": [
                "launch_id": 1,
                "applications": ["delta_rereview": ["applied": false, "reason": "review_role"]],
            ],
        ])
        XCTAssertEqual(
            live.experiments.caption,
            "Experiment: delta re-review (unsplit, not applied: only applies to a specific review role; this run is not one)"
        )
    }

    func testFamilyAttributionAppearsInTooltip() throws {
        let live = try parse([
            "arms": ["terse_worker_output": "treatment"],
            "family": [
                "experiments": [
                    "terse_worker_output": ["status": "enrolled", "counted_arm": "treatment"],
                    "delta_rereview": ["status": "mixed"],
                ],
                "unlisted_status": "not_enrolled",
            ],
        ])
        let tooltip = live.experiments.tooltip
        XCTAssertTrue(tooltip.contains("terse output: the PR family counts as treatment in the cost report"))
        XCTAssertTrue(tooltip.contains("delta re-review: mixed arms across the family, excluded from the cost report"))
        XCTAssertFalse(tooltip.contains("other experiments:"))
    }

    func testFamilyUnlistedNotRecordedAppearsInTooltip() throws {
        let live = try parse([
            "arms": [:],
            "family": [
                "experiments": [:],
                "unlisted_status": "not_recorded",
            ],
        ])
        let tooltip = live.experiments.tooltip
        XCTAssertTrue(tooltip.contains("other experiments: family arms not recorded"))
    }

    func testExperimentsParticipateInLiveStateEquality() throws {
        let control = try parse(["arms": ["terse_worker_output": "control"]])
        let treatment = try parse(["arms": ["terse_worker_output": "treatment"]])
        XCTAssertNotEqual(control, treatment)
        XCTAssertEqual(WorkerSlotLiveSlice(control).experiments, control.experiments)
    }
}
