import SwiftUI

struct ExperimentHealth: Codable, Equatable, Hashable, Sendable {
    var balance: ExperimentBalance? = nil
    var overall: ExperimentCohortHealth
    var byDriver: [ExperimentCohortHealth]
}

struct ExperimentCohortHealth: Codable, Equatable, Hashable, Sendable {
    var verdict: ExperimentVerdict? = nil
    var driver: String?
    var sampleRatio: ExperimentSampleRatio
    var arms: [ExperimentArmHealth]
    var excluded: [ExperimentExcludedFamilies]

    var hasEnrolledFamilies: Bool {
        sampleRatio.treatmentFamilies > 0 || sampleRatio.controlFamilies > 0
    }
}

struct ExperimentSampleRatio: Codable, Equatable, Hashable, Sendable {
    var treatmentFamilies: UInt64
    var controlFamilies: UInt64
    var expectedTreatmentShare: Double
    var twoSidedPValue: Double?
    var warning: Bool
}

struct ExperimentExcludedFamilies: Codable, Equatable, Hashable, Sendable {
    var arm: String
    var reason: String
    var families: UInt64
}

struct ExperimentArmHealth: Codable, Equatable, Hashable, Sendable {
    var arm: String
    var qualifyingEvents: UInt64?
    var unknownQualificationRuns: UInt64
    var unknownQualificationRunsBeforeRecording: UInt64? = nil
    var unknownQualificationRunsAfterRecording: UInt64? = nil
    var qualificationRecordedSince: String? = nil
    var qualifyingEventsPerDay: Double?
    var windowDays: Double?
    var comparisonProjection: ExperimentGateProjection
    var guardrailProjection: ExperimentGateProjection?

    var eventSummary: String {
        eventSummary()
    }

    func eventSummary(now: Date = Date(), calendar: Calendar = .current) -> String {
        let events = qualifyingEvents.map { "\($0) known qualifying events" } ?? "unknown qualifying events"
        let rate = qualifyingEventsPerDay.map { String(format: "%.2f/day", $0) } ?? "rate unknown"
        let window = windowDays.map { String(format: " over %.1f days", $0) } ?? ""
        let unknownNote = Self.unknownQualificationNote(
            unknown: unknownQualificationRuns,
            before: unknownQualificationRunsBeforeRecording ?? 0,
            after: unknownQualificationRunsAfterRecording ?? 0,
            hasKnownEvents: qualifyingEvents != nil,
            recordedSince: qualificationRecordedSince,
            now: now,
            calendar: calendar
        )
        return "\(arm.capitalized): \(events) · \(rate)\(window); \(unknownQualificationRuns) runs with unknown qualification\(unknownNote)"
    }

    private static func unknownQualificationNote(
        unknown: UInt64,
        before: UInt64,
        after: UInt64,
        hasKnownEvents: Bool,
        recordedSince: String?,
        now: Date = Date(),
        calendar: Calendar = .current
    ) -> String {
        guard unknown > 0 else { return "" }
        var parts: [String] = []
        if hasKnownEvents {
            parts.append("count is a lower bound")
        }
        if let rawSince = recordedSince {
            let since = FriendlyDate.display(rawSince, now: now, calendar: calendar)
            let runWord: (UInt64) -> String = { $0 == 1 ? "run" : "runs" }
            if before > 0, after > 0 {
                parts.append(
                    "\(before) \(runWord(before)) before \(since) (qualification not recorded); \(after) \(runWord(after)) after \(since) launched without a qualification record"
                )
            } else if after > 0 {
                parts.append("\(after) \(runWord(after)) after \(since) launched without a qualification record")
            } else {
                parts.append("qualification not recorded before \(since)")
            }
        }
        return parts.isEmpty ? "" : " (\(parts.joined(separator: "; ")))"
    }
}

struct ExperimentGateProjection: Codable, Equatable, Hashable, Sendable {
    var requiredPerArm: UInt64
    var unit: String
    var observed: UInt64
    var observedUnknown: Bool? = nil
    var daysRemaining: Double?
    var projectedEpochS: Int64?
    var notProjectedReason: String?

    var summary: String {
        summary()
    }

    func summary(now: Date = Date(), calendar: Calendar = .current, recordedSince: String? = nil) -> String {
        let observedText = (observedUnknown == true) ? "unknown" : "\(observed)"
        let progress = "\(observedText)/\(requiredPerArm) \(unit)"
        guard let days = daysRemaining else {
            let reason: String
            if notProjectedReason?.hasPrefix("qualification not recorded before ") == true, let recordedSince {
                reason = "qualification not recorded before \(FriendlyDate.display(recordedSince, now: now, calendar: calendar)); select a window after measurement began"
            } else {
                reason = notProjectedReason ?? "rate unknown"
            }
            return "\(progress) · not projected: \(reason)"
        }
        if days == 0 { return "\(progress) · reached" }
        let date = projectedEpochS.map {
            " (\(FriendlyDate.dateOnly(Date(timeIntervalSince1970: TimeInterval($0)), now: now, calendar: calendar)))"
        } ?? ""
        return "\(progress) · ~\(String(format: "%.1f", days)) days at current rate\(date)"
    }
}

struct TokenUsageExperimentHealthView: View {
    let health: ExperimentHealth
    let selectedDriver: String?
    let applicableDrivers: [String]
    @State private var expanded: Bool

    init(health: ExperimentHealth, selectedDriver: String?, applicableDrivers: [String] = [],
         initiallyExpanded: Bool = false) {
        self.health = health
        self.selectedDriver = selectedDriver
        self.applicableDrivers = applicableDrivers
        _expanded = State(initialValue: initiallyExpanded)
    }

    var body: some View {
        ExperimentSectionCard {
            DisclosureGroup(isExpanded: $expanded) {
                VStack(alignment: .leading, spacing: 10) {
                    if let selectedDriver {
                        if let cohort = health.byDriver.first(where: { $0.driver == selectedDriver }) {
                            if cohort.hasEnrolledFamilies {
                                cohortView(cohort)
                            } else {
                                emptyDriverDetails([cohort])
                            }
                        } else {
                            Text("No health data for this driver").foregroundStyle(.secondary)
                        }
                    } else {
                        cohortView(health.overall, showSampleRatio: true)
                        ForEach(health.byDriver.filter(\.hasEnrolledFamilies), id: \.driver) { cohort in
                            Divider()
                            Text(TokenUsageFormatter.driverLabel(cohort.driver)).font(.subheadline.weight(.semibold))
                            cohortView(cohort)
                        }
                        let empty = health.byDriver.filter { !$0.hasEnrolledFamilies }
                        if !empty.isEmpty { emptyDriverDetails(empty) }
                    }
                    Text("Forecasts assume each gate sample continues to arrive at its observed rate. Repeated runs do not advance family gates. Per-driver family counts use first-launched driver; qualifying event counts use the stage run's launch driver. Eligibility rates exclude unmeasured runs. SRM uses enrolled families and the current split; historical split changes can explain a warning.")
                        .font(.caption).foregroundStyle(.secondary)
                }
                .padding(.top, 8)
            } label: {
                Text("Sample health & projected call").font(.headline)
            }
        }
    }

    private func emptyDriverDetails(_ cohorts: [ExperimentCohortHealth]) -> some View {
        let inapplicable = cohorts.filter { cohort in
            !applicableDrivers.isEmpty && !applicableDrivers.contains(cohort.driver ?? "unknown")
        }
        let applicable = cohorts.filter { cohort in
            applicableDrivers.isEmpty || applicableDrivers.contains(cohort.driver ?? "unknown")
        }
        return VStack(alignment: .leading, spacing: 6) {
            if !inapplicable.isEmpty {
                Text("Not applicable: " + inapplicable.map { TokenUsageFormatter.driverLabel($0.driver) }.joined(separator: ", "))
                    .font(.caption).foregroundStyle(.secondary)
            }
            if !applicable.isEmpty {
                Text("No enrolled families: " + applicable.map { TokenUsageFormatter.driverLabel($0.driver) }.joined(separator: ", "))
                    .font(.caption).foregroundStyle(.secondary)
            }
            DisclosureGroup("Show zero-family driver details") {
                ForEach(cohorts, id: \.driver) { cohort in
                    Text(TokenUsageFormatter.driverLabel(cohort.driver)).font(.subheadline.weight(.semibold))
                    cohortView(cohort)
                }
            }
            .font(.caption)
        }
    }

    private func cohortView(_ cohort: ExperimentCohortHealth, showSampleRatio: Bool = false) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            if let verdict = cohort.verdict {
                Text("Verdict sample: Treatment \(verdict.treatmentMeasuredFamilies) / Control \(verdict.controlMeasuredFamilies) measured families")
                    .font(.caption)
            }
            if showSampleRatio || health.balance == nil {
                let ratio = cohort.sampleRatio
                let p = ratio.twoSidedPValue.map { String(format: "%.6f", $0) } ?? "unknown"
                Text("Treatment \(ratio.treatmentFamilies) / Control \(ratio.controlFamilies) families · expected \(String(format: "%.0f%%", ratio.expectedTreatmentShare * 100)) treatment · two-sided binomial p=\(p)")
                    .font(.caption).textSelection(.enabled)
                if ratio.warning {
                    Label("Sample-ratio mismatch (p < 0.01)", systemImage: "exclamationmark.triangle.fill")
                        .font(.callout.weight(.semibold)).foregroundStyle(.orange)
                }
            }
            if !cohort.excluded.isEmpty {
                Text("Left out: " + cohort.excluded.map { "\($0.families) \($0.arm) (\($0.reason.replacingOccurrences(of: "_", with: " ")))" }.joined(separator: "; "))
                    .font(.caption).foregroundStyle(.secondary)
            }
            ForEach(cohort.arms, id: \.arm) { arm in
                Text(arm.eventSummary)
                    .font(.callout.weight(.medium))
                    .help(FriendlyDate.absolute(arm.qualificationRecordedSince) ?? "")
                Text("Comparison: \(arm.comparisonProjection.summary(recordedSince: arm.qualificationRecordedSince))")
                    .font(.caption)
                    .help(FriendlyDate.absolute(epochSeconds: arm.comparisonProjection.projectedEpochS) ?? FriendlyDate.absolute(arm.qualificationRecordedSince) ?? "")
                if let gate = arm.guardrailProjection {
                    Text("Guardrail: \(gate.summary(recordedSince: arm.qualificationRecordedSince))")
                        .font(.caption)
                        .help(FriendlyDate.absolute(epochSeconds: gate.projectedEpochS) ?? FriendlyDate.absolute(arm.qualificationRecordedSince) ?? "")
                }
            }
        }.frame(maxWidth: .infinity, alignment: .leading)
    }
}

extension ExperimentComparisonBuilder {
    /// Synthetic values for the isolated capture and decoding tests.
    static func previewSnapshotForHealth() -> ExperimentComparisonSnapshot {
        let pending = ExperimentGateProjection(requiredPerArm: 15, unit: "families", observed: 10,
            daysRemaining: 1, projectedEpochS: 1_796_406_400)
        let reached = ExperimentGateProjection(requiredPerArm: 15, unit: "families", observed: 30,
            daysRemaining: 0)
        let guardrail = ExperimentGateProjection(requiredPerArm: 40, unit: "enrolled families", observed: 30,
            daysRemaining: 2.0 / 3.0, projectedEpochS: 1_796_377_600)
        let arms = [
            ExperimentArmHealth(arm: "treatment", qualifyingEvents: 1, unknownQualificationRuns: 5,
                qualificationRecordedSince: "2026-12-03T17:50:39Z",
                qualifyingEventsPerDay: 0.5, windowDays: 2, comparisonProjection: reached, guardrailProjection: guardrail),
            ExperimentArmHealth(arm: "control", qualifyingEvents: 0, unknownQualificationRuns: 0,
                qualifyingEventsPerDay: 0, windowDays: 2, comparisonProjection: pending,
                guardrailProjection: ExperimentGateProjection(requiredPerArm: 40, unit: "enrolled families", observed: 10,
                    daysRemaining: 6, projectedEpochS: 1_796_838_400))
        ]
        let cohort = ExperimentCohortHealth(sampleRatio: ExperimentSampleRatio(treatmentFamilies: 30,
            controlFamilies: 10, expectedTreatmentShare: 0.5, twoSidedPValue: 0.002221433773, warning: true),
            arms: arms, excluded: [ExperimentExcludedFamilies(arm: "unassigned", reason: "mixed", families: 3)])
        var driver = cohort
        driver.driver = "claude"
        let key = "ci_fix_standard_tier"
        let treatment = FamilyOutcomeMetrics(families: 30, enrolledFamilies: 30, qualifyingFamilies: 1,
            affectedStageRuns: AffectedStageRunStats(stage: "ci_fix_revision", runs: 1, runsUnmeasured: 1))
        let control = FamilyOutcomeMetrics(families: 10, enrolledFamilies: 10, qualifyingFamilies: 0,
            affectedStageRuns: AffectedStageRunStats(stage: "ci_fix_revision"))
        var outcomes = ExperimentOutcomes(primaryStage: "ci_fix_revision", experiment: key,
            arms: [ArmOutcomes(arm: "treatment", outcomes: treatment, byDriver: [DriverOutcomes(driver: "claude", outcomes: treatment)]),
                   ArmOutcomes(arm: "control", outcomes: control, byDriver: [DriverOutcomes(driver: "claude", outcomes: control)])],
            mixedFamilies: 3, minComparableFamilies: 15, notComparableReason: "control has 10 families; need 15",
            byDriver: [DriverComparison(driver: "claude", notComparableReason: "control has 10 families; need 15")])
        outcomes.health = ExperimentHealth(overall: cohort, byDriver: [driver])
        var snapshot = buildExperiment(key: key, usageReport: nil,
            outcomesReport: ExperimentOutcomesReport(masterSwitchOn: true,
                experiments: [ExperimentListEntry(key: key, state: "split")], outcomes: outcomes), estimateUsd: false)
        snapshot.title = "Experiment health (synthetic fixture)"
        return snapshot
    }
}
