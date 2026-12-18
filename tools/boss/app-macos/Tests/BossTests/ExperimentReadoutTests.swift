import XCTest
@testable import Boss

final class ExperimentReadoutTests: XCTestCase {
    func testEngineReadoutSurvivesDecodingAndSnapshotWithoutRecomputation() throws {
        let report = try ExperimentReadoutFixtures.report(state: "qualifying")
        let snapshot = ExperimentComparisonBuilder.buildExperiment(
            key: "investigation_routing", usageReport: nil, outcomesReport: report, estimateUsd: true
        )
        XCTAssertEqual(snapshot.readout, report.outcomes.readout)
        XCTAssertEqual(snapshot.wholeFamilyReadout, report.outcomes.wholeFamilyReadout)
        XCTAssertEqual(snapshot.timing?.switchedOnEpochS, 1_797_465_600)
        XCTAssertEqual(snapshot.experimentDescription, report.experiments.first?.description)
        XCTAssertEqual(snapshot.readout?.title, "Qualifying families only")
        let options = ExperimentComparisonBuilder.pickerOptions(registered: report.experiments, observed: [])
        XCTAssertEqual(options.first?.description, snapshot.experimentDescription)
    }

    func testInsufficientObservationsNeverDisplayAVerdictEvenIfOneIsSupplied() throws {
        let report = try ExperimentReadoutFixtures.report(state: "populated")
        var metric = try XCTUnwrap(report.outcomes.readout?.metrics.first)
        metric.verdict = "treatment_better"
        metric.treatmentN = 3
        XCTAssertEqual(metric.verdictText(minPerArm: 15), "not enough data")
        metric.treatmentN = 40
        metric.controlN = 2
        XCTAssertEqual(metric.verdictText(minPerArm: 15), "not enough data")
        metric.controlN = 40
        XCTAssertEqual(metric.verdictText(minPerArm: 15), "treatment better")
        metric.intervalLow = nil
        XCTAssertEqual(metric.verdictText(minPerArm: 15), "not enough data")
    }

    func testEmptyAndWithheldOutcomesStayVisibleAndUnknown() throws {
        let empty = try ExperimentReadoutFixtures.report(state: "empty")
        let metrics = try XCTUnwrap(empty.outcomes.readout?.metrics)
        XCTAssertFalse(metrics.isEmpty)
        XCTAssertTrue(metrics.allSatisfy { $0.verdictText(minPerArm: 15) == "not enough data" })
        XCTAssertTrue(metrics.allSatisfy { $0.formatted($0.treatment) == "unknown" })
        let withheld = try ExperimentReadoutFixtures.report(state: "withheld")
        let cost = try XCTUnwrap(withheld.outcomes.readout?.metrics.first { $0.unit == "usd" })
        XCTAssertEqual(cost.verdictText(minPerArm: 15), "not enough data")
        XCTAssertNotNil(cost.reason)
        XCTAssertNil(withheld.outcomes.timing?.switchedOnEpochS)
        XCTAssertNotNil(withheld.outcomes.timing?.switchedOnByEpochS)
    }

    func testOlderReportsRemainDecodable() throws {
        let report = try XCTUnwrap(ExperimentOutcomesReport.parse(data: Data(#"{"master_switch_on":true,"experiments":[{"key":"old","state":"off","splits":true}],"outcomes":{"experiment":"old"}}"#.utf8)))
        XCTAssertEqual(report.experiments.first?.description, "")
        XCTAssertNil(report.outcomes.readout)
        XCTAssertNil(report.outcomes.timing)
    }

    func testReadoutUsesGroupedTokensAndMultiDayDurations() throws {
        let report = try ExperimentReadoutFixtures.report(state: "populated")
        var metric = try XCTUnwrap(report.outcomes.readout?.metrics.first)
        metric.unit = "tokens"
        XCTAssertEqual(metric.formatted(1_234_567), "1,234,567")
        XCTAssertEqual(metric.formatted(-1_234_567, signed: true), "-1,234,567")
        metric.unit = "seconds"
        XCTAssertEqual(metric.formatted(176_400), "2d 1h")
        XCTAssertEqual(metric.formatted(-176_400, signed: true), "-2d 1h")
        metric.unit = "usd"
        XCTAssertEqual(metric.formatted(0.001), "est. <$0.01")
    }

    func testIntervalsUsePercentagePointsAndEngineVerdicts() throws {
        let report = try ExperimentReadoutFixtures.report(state: "populated")
        var metric = try XCTUnwrap(report.outcomes.readout?.metrics.first)
        XCTAssertEqual(metric.formatted(metric.difference, signed: true), "+10.0 pp")
        XCTAssertEqual(metric.formatted(metric.treatment), "80.0%")
        XCTAssertEqual(metric.verdictText(minPerArm: 15), "no detectable difference")
        metric.verdict = "treatment_worse"
        XCTAssertEqual(metric.verdictText(minPerArm: 15), "treatment worse")
    }
}
