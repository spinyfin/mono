import SwiftUI

extension ExperimentComparisonSnapshot {
    var selectedHealthCohort: ExperimentCohortHealth? {
        guard let health else { return nil }
        if let selectedDriverFilter {
            return health.byDriver.first { $0.driver == selectedDriverFilter }
        }
        return health.overall
    }
}

struct ExperimentVerdict: Codable, Equatable, Hashable, Sendable {
    var state: String
    var metric: String
    var treatment: Double?
    var control: Double?
    var delta: Double?
    var intervalLow: Double?
    var intervalHigh: Double?
    var treatmentMeasuredFamilies: UInt64
    var controlMeasuredFamilies: UInt64
    var detail: String
    var explanation: String? = nil
    /// Why a guard held the verdict back, when `state` is `cannot_tell`.
    var cannotTellReason: String? = nil
    /// How the comparison was made, when it was not on everything recorded.
    var caveats: [String]? = nil

    /// Matches `ExperimentVerdict::title` in the protocol, which `boss cost
    /// experiment` prints.
    var title: String {
        switch state {
        case "too_early": return "Too early"
        case "cannot_tell":
            guard let reason = cannotTellReason, !reason.isEmpty else { return "Cannot tell" }
            return "Cannot tell: \(reason)"
        case "promising": return "Promising"
        case "not_promising": return "Not promising"
        default: return "No clear difference yet"
        }
    }

    var color: Color {
        switch state {
        case "promising": return .green
        case "not_promising": return .orange
        default: return .secondary
        }
    }

    static func number(_ value: Double?) -> String {
        value.map { $0.formatted(.number.precision(.fractionLength(0))) } ?? "—"
    }
}

struct TokenUsageExperimentVerdictView: View {
    let verdict: ExperimentVerdict

    var body: some View {
        VStack(alignment: .leading, spacing: 5) {
            HStack(alignment: .firstTextBaseline, spacing: 10) {
                Text(verdict.title).font(.title2.weight(.semibold)).foregroundStyle(verdict.color)
                    .fixedSize(horizontal: false, vertical: true)
                Text("Token signal").font(.caption).foregroundStyle(.secondary)
            }
            if let explanation = verdict.explanation, !explanation.isEmpty {
                Text(explanation)
                    .font(.callout)
                    .foregroundStyle(.primary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            Text(verdict.metric).font(.subheadline.weight(.medium))
            Text("Treatment \(ExperimentVerdict.number(verdict.treatment))  vs  Control \(ExperimentVerdict.number(verdict.control))")
                .font(.body.monospacedDigit())
            if let delta = verdict.delta, let low = verdict.intervalLow, let high = verdict.intervalHigh {
                Text("Δ \(ExperimentVerdict.number(delta)) tokens · approximate 95% interval \(ExperimentVerdict.number(low)) to \(ExperimentVerdict.number(high))")
                    .font(.callout.monospacedDigit())
            } else {
                Text("Delta & uncertainty available after the sample threshold")
                    .font(.caption).foregroundStyle(.secondary)
            }
            ForEach(verdict.caveats ?? [], id: \.self) { caveat in
                Label(caveat, systemImage: "info.circle")
                    .font(.caption)
                    .fixedSize(horizontal: false, vertical: true)
            }
            Text(verdict.detail).font(.caption).foregroundStyle(.secondary)
        }
        .textSelection(.enabled)
        .accessibilityElement(children: .combine)
    }
}

struct TokenUsageExperimentProgressView: View {
    let cohort: ExperimentCohortHealth

    var body: some View {
        VStack(alignment: .leading, spacing: 5) {
            ForEach(cohort.arms, id: \.arm) { arm in
                HStack(spacing: 8) {
                    Text(arm.arm.capitalized).font(.caption.weight(.semibold)).frame(width: 65, alignment: .leading)
                    chip("comparison", gate: arm.comparisonProjection, recordedSince: arm.qualificationRecordedSince)
                    if let gate = arm.guardrailProjection { chip("guardrail", gate: gate, recordedSince: arm.qualificationRecordedSince) }
                }
            }
            if cohort.sampleRatio.warning {
                Label("Sample-ratio mismatch · see sample health", systemImage: "exclamationmark.triangle.fill")
                    .font(.caption).foregroundStyle(.orange)
            }
        }
    }

    private func chip(_ label: String, gate: ExperimentGateProjection, recordedSince: String?) -> some View {
        Text(gate.compactSummary(label))
            .font(.caption.monospacedDigit())
            .padding(.horizontal, 8).padding(.vertical, 4)
            .background(Color.secondary.opacity(0.1), in: Capsule())
            .help([gate.summary(recordedSince: recordedSince),
                   gate.exactDateHelp()]
                .compactMap { $0 }.joined(separator: "\n"))
    }
}

extension ExperimentGateProjection {
    func compactSummary(_ label: String) -> String {
        let observedText = observedUnknown == true ? "?" : "\(observed)"
        let progress = "\(observedText)/\(requiredPerArm) \(label)"
        guard let days = daysRemaining else { return "\(progress) · ETA unknown" }
        return days == 0 ? "\(progress) · reached" : "\(progress) · ~\(String(format: "%.1f", days)) days"
    }
}
