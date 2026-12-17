import SwiftUI

@MainActor
enum ExperimentReadoutComponentScene {
    static let scene = ComponentCaptureScene(
        name: "experiment-readout",
        summary: "Experiment treatment and outcome comparison",
        defaultSize: CGSize(width: 1100, height: 1700),
        states: ["populated", "qualifying", "empty", "withheld", "error"],
        makeView: { context in
            let report = try ExperimentReadoutFixtures.report(state: context.state ?? "populated")
            let snapshot = context.state == "error" ? nil : ExperimentComparisonBuilder.buildExperiment(
                key: "investigation_routing", usageReport: nil, outcomesReport: report, estimateUsd: true
            )
            return AnyView(TokenUsageExperimentsView(
                snapshot: snapshot, loading: false, connected: context.state != "error",
                onDrillDown: { _, _ in }, onJumpToOverTime: { _ in }
            ).padding().background(Color(nsColor: .windowBackgroundColor)))
        }
    )
}

/// Invented engine replies for display tests; these are not statistical calculations.
enum ExperimentReadoutFixtures {
    static func report(state: String) throws -> ExperimentOutcomesReport {
        let data = Data(wire.utf8)
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        var report = try decoder.decode(ExperimentOutcomesReport.self, from: data)
        let originalMetrics = report.outcomes.readout?.metrics ?? []
        if state == "qualifying" || state == "empty" {
            report.outcomes.wholeFamilyReadout = report.outcomes.readout
            report.outcomes.readout?.population = "qualifying_families"
            let n: UInt64 = state == "empty" ? 0 : 3
            report.outcomes.readout?.treatmentFamilies = n
            report.outcomes.readout?.controlFamilies = n
            report.outcomes.readout?.metrics = originalMetrics.map { metric in
                var metric = metric
                metric.treatmentN = n
                metric.controlN = n
                metric.difference = nil
                metric.intervalLow = nil
                metric.intervalHigh = nil
                metric.verdict = "not_enough_data"
                metric.reason = "Too few qualifying observations in each arm."
                if n == 0 { metric.treatment = nil; metric.control = nil }
                return metric
            }
            if state == "empty" {
                report.outcomes.wholeFamilyReadout = nil
                report.outcomes.timing = ExperimentTiming(running: false, stateChangedInWindow: false)
            }
        }
        if state == "withheld" {
            report.outcomes.timing?.switchedOnEpochS = nil
            report.outcomes.timing?.switchedOnByEpochS = 1_797_465_600
            report.outcomes.timing?.stateChangedInWindow = false
            report.outcomes.readout?.metrics = originalMetrics.map { metric in
                guard metric.unit == "usd" else { return metric }
                var metric = metric
                metric.difference = nil
                metric.intervalLow = nil
                metric.intervalHigh = nil
                metric.verdict = "not_enough_data"
                metric.reason = "Cost comparison withheld: too many unpriced runs."
                return metric
            }
        }
        return report
    }

    static let wire = #"""
    {"master_switch_on":true,"experiments":[{"key":"investigation_routing","description":"Treatment routes qualifying investigations to the investigation driver. Control keeps the standard worker routing.","state":"split","splits":true}],"outcomes":{"experiment":"investigation_routing","experiment_description":"Treatment routes qualifying investigations to the investigation driver. Control keeps the standard worker routing.","timing":{"first_launch_epoch_s":1797379200,"running":true,"switched_on_epoch_s":1797465600,"state_changed_in_window":true},"readout":{"population":"all_families","treatment_families":40,"control_families":40,"min_per_arm":15,"unknown_qualification_families":0,"metrics":[
      {"metric":"merge_rate","estimand":"Merge rate","unit":"proportion","treatment_n":40,"control_n":40,"treatment":0.8,"control":0.7,"difference":0.1,"interval_low":-0.08,"interval_high":0.28,"verdict":"no_clear_difference"},
      {"metric":"first_ci_pass","estimand":"First-CI pass rate","unit":"proportion","treatment_n":30,"control_n":30,"treatment":0.9,"control":0.6,"difference":0.3,"interval_low":0.1,"interval_high":0.5,"verdict":"treatment_better"},
      {"metric":"tokens","estimand":"Median tokens per merged family","unit":"tokens","treatment_n":30,"control_n":30,"treatment":400000,"control":500000,"difference":-100000,"interval_low":-170000,"interval_high":-30000,"verdict":"treatment_better"},
      {"metric":"cost","estimand":"Median cost per merged family","unit":"usd","treatment_n":30,"control_n":30,"treatment":4,"control":5,"difference":-1,"interval_low":-1.7,"interval_high":-0.3,"verdict":"treatment_better"},
      {"metric":"revisions","estimand":"Revisions per family","unit":"count","treatment_n":40,"control_n":40,"treatment":0.6,"control":0.4,"difference":0.2,"interval_low":0.1,"interval_high":0.4,"verdict":"treatment_worse"},
      {"metric":"findings","estimand":"Findings per PR","unit":"count","treatment_n":40,"control_n":40,"treatment":0.5,"control":0.5,"difference":0,"interval_low":-0.2,"interval_high":0.2,"verdict":"no_clear_difference"},
      {"metric":"followups","estimand":"Post-merge follow-ups per merged PR","unit":"count","treatment_n":30,"control_n":30,"treatment":0.2,"control":0.2,"difference":0,"interval_low":-0.1,"interval_high":0.1,"verdict":"no_clear_difference"},
      {"metric":"time","estimand":"Median time to merge","unit":"seconds","treatment_n":30,"control_n":30,"treatment":3600,"control":3900,"difference":-300,"interval_low":-600,"interval_high":300,"verdict":"no_clear_difference"}
    ]}}}
    """#
}
