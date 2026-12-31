import SwiftUI

/// One screenshot per headline verdict the Experiments view can show, plus a
/// finished experiment. The engine replies are invented JSON for display only.
@MainActor
enum ExperimentVerdictComponentScene {
    static let scene = ComponentCaptureScene(
        name: "experiment-verdict",
        summary: "Experiment headline verdict states",
        defaultSize: CGSize(width: 1000, height: 620),
        states: ["promising", "not-promising", "no-clear-difference", "cannot-tell", "too-early", "finished"],
        makeView: { context in
            let state = context.state ?? "promising"
            let fixture = try ExperimentVerdictFixtures.fixture(state: state)
            let key = fixture.key
            var snapshot = ExperimentComparisonBuilder.previewSnapshotForVerdict(
                state == "too-early" ? "early" : "clear", isAllTime: true)
            let registered = fixture.registered
            let finished = fixture.finished
            let (stateLabel, stateTone) = TokenUsageFormatter.experimentStateDescription(
                (registered + finished).first { $0.key == key }, masterSwitchOn: true)
            snapshot.target = .experiment(key)
            snapshot.title = key
            snapshot.stateLabel = stateLabel
            snapshot.stateTone = stateTone
            snapshot.health?.overall.verdict = fixture.verdict
            snapshot.treatmentFamilies = fixture.treatmentFamilies
            snapshot.controlFamilies = fixture.controlFamilies
            snapshot.treatmentEnrolledFamilies = nil
            snapshot.controlEnrolledFamilies = nil
            snapshot.treatmentQualifyingFamilies = nil
            snapshot.controlQualifyingFamilies = nil
            snapshot.health?.overall.arms = []
            snapshot.health?.byDriver = []
            snapshot.driverBreakdowns = []
            snapshot.usageRows = []
            snapshot.outcomeRows = []
            snapshot.affectedStageRunRows = []
            return AnyView(VStack(alignment: .leading) {
                HStack(alignment: .top, spacing: 8) {
                    ExperimentComparisonPicker(
                        options: ExperimentComparisonBuilder.pickerOptions(
                            registered: registered, finished: finished, observed: []),
                        selection: .constant(.experiment(key))
                    )
                    ExperimentPeriodPicker(selection: .constant(.wholeLife))
                }
                TokenUsageExperimentsView(
                    snapshot: snapshot, loading: false, connected: true,
                    onDrillDown: { _, _ in }, onJumpToOverTime: { _ in }
                )
            }.padding().background(Color(nsColor: .windowBackgroundColor)))
        }
    )
}

/// Invented engine replies for display tests; these are not statistical calculations.
enum ExperimentVerdictFixtures {
    struct Fixture {
        var key: String
        var registered: [ExperimentListEntry]
        var finished: [ExperimentListEntry]
        var verdict: ExperimentVerdict
        var treatmentFamilies: UInt64
        var controlFamilies: UInt64
    }

    static func fixture(state: String) throws -> Fixture {
        let metric = "filed work · mean tokens / finished family"
        let finished = state == "finished"
        let key = finished ? "post_merge_review_sonnet" : "investigation_routing"
        let treatmentFamilies: UInt64
        let controlFamilies: UInt64
        let wire: String
        switch state {
        case "promising":
            (treatmentFamilies, controlFamilies) = (122, 108)
            wire = """
            {"state":"promising","treatment":1140000,"control":2000000,"delta":-860000,
             "interval_low":-1580000,"interval_high":-140000,
             "treatment_measured_families":121,"control_measured_families":108,
             "caveats":["Left out for missing or partial token data: 1 of 122 treatment and 0 of 108 control families."],
             "detail":"Approximate 95% interval, clustered by family. Token signal only; review quality guardrails. Repeated looks are not an adoption test.",
             "explanation":"Treatment used 860k fewer tokens per filed work finished family (95% interval 140k–1.58M fewer)."}
            """
        case "not-promising":
            (treatmentFamilies, controlFamilies) = (40, 36)
            wire = """
            {"state":"not_promising","treatment":124000,"control":100000,"delta":24000,
             "interval_low":12000,"interval_high":36000,
             "treatment_measured_families":40,"control_measured_families":36,
             "detail":"Approximate 95% interval, clustered by family. Token signal only; review quality guardrails. Repeated looks are not an adoption test.",
             "explanation":"Treatment used 24k more tokens per filed work finished family (95% interval 12k–36k more)."}
            """
        case "no-clear-difference":
            (treatmentFamilies, controlFamilies) = (40, 36)
            wire = """
            {"state":"no_clear_difference","treatment":96000,"control":100000,"delta":-4000,
             "interval_low":-14000,"interval_high":6000,
             "treatment_measured_families":40,"control_measured_families":36,
             "detail":"Approximate 95% interval, clustered by family. Token signal only; review quality guardrails. Repeated looks are not an adoption test.",
             "explanation":"Treatment used 4k fewer tokens per filed work finished family (95% interval 14k fewer to 6k more, includes zero)."}
            """
        case "cannot-tell":
            (treatmentFamilies, controlFamilies) = (134, 108)
            wire = """
            {"state":"cannot_tell","cannot_tell_reason":"too much token data is missing",
             "treatment":1400000,"control":2000000,"delta":-600000,
             "interval_low":-1100000,"interval_high":-100000,
             "treatment_measured_families":122,"control_measured_families":108,
             "caveats":["Left out for missing or partial token data: 12 of 134 treatment and 0 of 108 control families."],
             "detail":"Approximate 95% interval, clustered by family. Token signal only; review quality guardrails. Repeated looks are not an adoption test.",
             "explanation":"Token data is missing or partial for 12 of 134 treatment and 0 of 108 control families; more than 5% of an arm stops a verdict. Measured, but not a verdict: Treatment used 600k fewer tokens per filed work finished family (95% interval 100k–1.1M fewer)."}
            """
        case "too-early":
            (treatmentFamilies, controlFamilies) = (8, 6)
            wire = """
            {"state":"too_early","treatment":80000,"control":100000,
             "treatment_measured_families":8,"control_measured_families":6,
             "detail":"Need at least 15 comparison families and 15 measured families per arm.",
             "explanation":"Need at least 15 comparison and 15 measured families per arm for tokens per filed work finished family (currently 8/15 treatment, 6/15 control)."}
            """
        case "finished":
            // Read over the experiment's whole life, so its families are still there.
            (treatmentFamilies, controlFamilies) = (40, 36)
            wire = """
            {"state":"promising","treatment":80000,"control":100000,"delta":-20000,
             "interval_low":-28000,"interval_high":-12000,
             "treatment_measured_families":40,"control_measured_families":36,
             "detail":"Approximate 95% interval, clustered by family. Token signal only; review quality guardrails. Repeated looks are not an adoption test.",
             "explanation":"Treatment used 20k fewer tokens per filed work finished family (95% interval 12k–28k fewer)."}
            """
        default:
            throw CocoaError(.featureUnsupported)
        }
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        var object = try JSONSerialization.jsonObject(with: Data(wire.utf8)) as? [String: Any] ?? [:]
        object["metric"] = metric
        let verdict = try decoder.decode(ExperimentVerdict.self, from: JSONSerialization.data(withJSONObject: object))
        // The engine lists finished experiments apart from the live registry.
        let registered = [ExperimentListEntry(key: "investigation_routing", state: "split")]
        let ended = finished ? [ExperimentListEntry(key: key, state: "finished")] : []
        return Fixture(key: key, registered: registered, finished: ended, verdict: verdict,
            treatmentFamilies: treatmentFamilies, controlFamilies: controlFamilies)
    }
}
