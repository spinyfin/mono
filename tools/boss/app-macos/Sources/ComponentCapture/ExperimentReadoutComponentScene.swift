import SwiftUI

@MainActor
enum ExperimentReadoutComponentScene {
    static let scene = ComponentCaptureScene(
        name: "experiment-readout",
        summary: "Experiment treatment and outcome comparison",
        defaultSize: CGSize(width: 1100, height: 1700),
        states: ["populated", "left-out-note", "qualifying", "empty", "withheld", "error"],
        prepareCapture: { view, context in
            if context.arguments.contains("--scroll-bottom"), let scroll = scrollView(in: view),
               let document = scroll.documentView {
                let bottom = max(0, document.bounds.height - scroll.contentView.bounds.height)
                scroll.contentView.scroll(to: CGPoint(x: 0, y: document.isFlipped ? bottom : 0))
                scroll.reflectScrolledClipView(scroll.contentView)
            }
        },
        makeView: { context in
            let compact = context.arguments.contains("--compact-build")
            let ciRelease = context.arguments.contains("--ci-release")
            let key = ciRelease ? "free_workers_during_ci_v1" : compact ? "compact_build_output_v1" : "investigation_routing"
            var report = try ExperimentReadoutFixtures.report(state: context.state ?? "populated")
            if compact { ExperimentReadoutFixtures.compactBuild(&report, empty: context.state == "empty") }
            if ciRelease { ExperimentReadoutFixtures.ciRelease(&report, state: context.state ?? "populated") }
            let snapshot = context.state == "error" ? nil : ExperimentComparisonBuilder.buildExperiment(
                key: key, usageReport: nil, outcomesReport: report, estimateUsd: true
            )
            return AnyView(VStack(alignment: .leading) {
                ExperimentComparisonPicker(
                    options: ExperimentComparisonBuilder.pickerOptions(registered: report.experiments, observed: []),
                    selection: .constant(.experiment(key))
                )
                TokenUsageExperimentsView(
                    snapshot: snapshot, loading: false, connected: context.state != "error",
                    onDrillDown: { _, _ in }, onJumpToOverTime: { _ in }
                )
            }.padding().background(Color(nsColor: .windowBackgroundColor)))
        }
    )

    private static func scrollView(in view: NSView) -> NSScrollView? {
        if let scroll = view as? NSScrollView { return scroll }
        return view.subviews.lazy.compactMap { scrollView(in: $0) }.first
    }
}

/// Invented engine replies for display tests; these are not statistical calculations.
enum ExperimentReadoutFixtures {
    static func compactBuild(_ report: inout ExperimentOutcomesReport, empty: Bool) {
        let key = "compact_build_output_v1"
        let description = "Explicit compact Bazel output with private full logs on demand."
        var entry = ExperimentListEntry(key: key, state: "off", lane: "worker_prompt", splits: true,
            applicableDrivers: ["claude", "codex"], primaryStage: "filed_work")
        entry.description = description
        report.experiments = [entry]
        report.outcomes.experiment = key
        report.outcomes.experimentDescription = description
        report.outcomes.primaryStage = "filed_work"
        report.outcomes.applicableDrivers = ["claude", "codex"]
        report.outcomes.timing = ExperimentTiming(running: false, stateChangedInWindow: false)
        if empty { report.outcomes.arms = [] }
        report.outcomes.notes = [
            "The experiment's primary stage is `filed_work`; its tokens delta is listed first.",
            "Compact build actual use (treatment, eligible implementation kinds; primary stage filed_work): \(empty ? 0 : 12) runs used the command; \(empty ? 0 : 18) invocations, \(empty ? 0 : 16) summaries, \(empty ? 0 : 2) original-output fallbacks, \(empty ? 0 : 3) full-log reads. Counts come from deduplicated tool-result receipts, not assignment; direct file reads have no receipt.",
            "Primary stage tokens include all retries, tool outputs, diagnostic reads and prompt overhead, whether or not a command was used.",
        ]
    }

    static func ciRelease(_ report: inout ExperimentOutcomesReport, state: String) {
        let key = "free_workers_during_ci_v1"
        let description = "Treatment finishes workers while CI runs; control keeps waiting."
        var entry = ExperimentListEntry(key: key, state: "off", lane: "worker_prompt", splits: true,
            applicableDrivers: [], primaryStage: "filed_work")
        entry.description = description
        report.experiments = [entry]
        report.outcomes.experiment = key
        report.outcomes.experimentDescription = description
        report.outcomes.primaryStage = "filed_work"
        report.outcomes.timing = ExperimentTiming(running: false, stateChangedInWindow: false)
        guard let original = report.outcomes.readout?.metrics,
              var cost = original.first(where: { $0.metric == "cost_per_merged_family" }),
              var slots = original.first(where: { $0.metric == "time_to_merge" }),
              var repairs = original.first(where: { $0.metric == "revisions_per_family" }),
              var closed = original.first(where: { $0.metric == "merge_rate" }) else { return }
        cost.metric = "mean_cost_per_merged_family"
        cost.estimand = "mean estimated USD per merged family (all revisions and CI fixes)"
        slots.metric = "worker_slot_seconds_per_merged_family"
        slots.estimand = "mean recorded worker-slot seconds per merged family"
        repairs.metric = "ci_fix_runs_per_family"
        repairs.estimand = "mean CI-fix runs per PR family"
        closed.metric = "closed_unmerged_rate"
        closed.estimand = "share of PR families closed unmerged"
        if state != "empty" {
            slots.treatment = 6000; slots.control = 7200; slots.difference = -1200
            slots.intervalLow = -1800; slots.intervalHigh = -600; slots.verdict = "treatment_better"
            repairs.treatment = 0.2; repairs.control = 0.2; repairs.difference = 0
            repairs.intervalLow = -0.1; repairs.intervalHigh = 0.1; repairs.verdict = "no_clear_difference"
            closed.treatment = 0.05; closed.control = 0.05; closed.difference = 0
            closed.intervalLow = -0.05; closed.intervalHigh = 0.05; closed.verdict = "no_clear_difference"
        }
        if state == "withheld" {
            slots.verdict = "not_enough_data"
            slots.difference = nil; slots.intervalLow = nil; slots.intervalHigh = nil
            slots.reason = "Incomplete recorded worker-slot time coverage"
        }
        report.outcomes.readout?.metrics = [cost, slots, repairs, closed] + original
    }

    static func report(state: String) throws -> ExperimentOutcomesReport {
        let data = Data(wire.utf8)
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        var report = try decoder.decode(ExperimentOutcomesReport.self, from: data)
        report.outcomes.arms = [
            ArmOutcomes(arm: "treatment", outcomes: FamilyOutcomeMetrics(
                families: 40, mergedFamilies: 32, mergeRate: 0.8,
                ciObservedFamilies: 30, firstAttemptCiPasses: 27,
                firstAttemptCiPassRate: 0.9, tokensPerMergedFamily: 400_000
            ), byDriver: []),
            ArmOutcomes(arm: "control", outcomes: FamilyOutcomeMetrics(
                families: 40, mergedFamilies: 28, mergeRate: 0.7,
                ciObservedFamilies: 30, firstAttemptCiPasses: 18,
                firstAttemptCiPassRate: 0.6, tokensPerMergedFamily: 500_000
            ), byDriver: []),
        ]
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
        if state == "left-out-note" {
            report.outcomes.notes = [
                "treatment: 12 credit-billed runs (4 merged families) have no dollar price and 3 runs never launched; neither counts as unpriced.",
                "control: 8 credit-billed runs (3 merged families) have no dollar price and 2 runs never launched; neither counts as unpriced.",
            ]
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
    {"master_switch_on":true,"experiments":[{"key":"investigation_routing","description":"Treatment routes qualifying investigations to the investigation driver. Control keeps the standard worker routing.","state":"split","splits":true}],"outcomes":{"experiment":"investigation_routing","comparable":true,"min_comparable_families":15,"deltas":{"merge_rate":0.1,"first_attempt_ci_pass_rate":0.3,"tokens_per_merged_family":-100000},"experiment_description":"Treatment routes qualifying investigations to the investigation driver. Control keeps the standard worker routing.","timing":{"first_launch_epoch_s":1797379200,"running":true,"switched_on_epoch_s":1797465600,"state_changed_in_window":true},"readout":{"population":"all_families","treatment_families":40,"control_families":40,"min_per_arm":15,"unknown_qualification_families":0,"metrics":[
      {"metric":"merge_rate","estimand":"share of PR families merged","unit":"proportion","treatment_n":40,"control_n":40,"treatment":0.8,"control":0.7,"difference":0.1,"interval_low":-0.08,"interval_high":0.28,"verdict":"no_clear_difference"},
      {"metric":"first_ci_pass_rate","estimand":"share of PR families passing CI on the first attempt","unit":"proportion","treatment_n":30,"control_n":30,"treatment":0.9,"control":0.6,"difference":0.3,"interval_low":0.1,"interval_high":0.5,"verdict":"treatment_better"},
      {"metric":"tokens_per_merged_family","estimand":"median tokens per merged family","unit":"tokens","treatment_n":30,"control_n":30,"treatment":400000,"control":500000,"difference":-100000,"interval_low":-170000,"interval_high":-30000,"verdict":"treatment_better"},
      {"metric":"cost_per_merged_family","estimand":"median estimated USD per merged family","unit":"usd","treatment_n":30,"control_n":30,"treatment":4,"control":5,"difference":-1,"interval_low":-1.7,"interval_high":-0.3,"verdict":"treatment_better"},
      {"metric":"revisions_per_family","estimand":"mean revisions per PR family","unit":"count","treatment_n":40,"control_n":40,"treatment":0.6,"control":0.4,"difference":0.2,"interval_low":0.1,"interval_high":0.4,"verdict":"treatment_worse"},
      {"metric":"findings_per_pr","estimand":"mean review findings per PR family","unit":"count","treatment_n":40,"control_n":40,"treatment":0.5,"control":0.5,"difference":0,"interval_low":-0.2,"interval_high":0.2,"verdict":"no_clear_difference"},
      {"metric":"followups_per_merged_pr","estimand":"mean post-merge follow-ups per merged family","unit":"count","treatment_n":30,"control_n":30,"treatment":0.2,"control":0.2,"difference":0,"interval_low":-0.1,"interval_high":0.1,"verdict":"no_clear_difference"},
      {"metric":"time_to_merge","estimand":"median time to merge per merged family","unit":"seconds","treatment_n":30,"control_n":30,"treatment":3600,"control":3900,"difference":-300,"interval_low":-600,"interval_high":300,"verdict":"no_clear_difference"}
    ]}}}
    """#
}
