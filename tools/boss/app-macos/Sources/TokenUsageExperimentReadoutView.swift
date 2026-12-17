import SwiftUI

struct TokenUsageExperimentReadoutView: View {
    let readout: ExperimentReadout

    var body: some View {
        ExperimentSectionCard {
            VStack(alignment: .leading, spacing: 10) {
                Text(readout.title).font(.headline)
                Text("All applicable drivers · Treatment \(readout.treatmentFamilies) / \(readout.minPerArm) · Control \(readout.controlFamilies) / \(readout.minPerArm) families")
                    .font(.callout.monospacedDigit())
                Text("95% intervals for treatment − control. Each outcome needs at least \(readout.minPerArm) observations per arm.")
                    .font(.caption).foregroundStyle(.secondary)
                if readout.unknownQualificationFamilies > 0 {
                    Text("\(readout.unknownQualificationFamilies) families have unknown qualification and are excluded here.")
                        .font(.caption).foregroundStyle(.secondary)
                }
                ForEach(Array(readout.metrics.enumerated()), id: \.offset) { _, metric in
                    Divider()
                    VStack(alignment: .leading, spacing: 4) {
                        HStack(alignment: .firstTextBaseline) {
                            Text(metric.estimand).font(.callout.weight(.semibold))
                            Spacer()
                            Text(metric.verdictText(minPerArm: readout.minPerArm)).font(.callout)
                        }
                        Text("Treatment \(metric.formatted(metric.treatment)) (n=\(metric.treatmentN)) · Control \(metric.formatted(metric.control)) (n=\(metric.controlN))")
                            .font(.caption.monospacedDigit())
                        if metric.treatmentN >= readout.minPerArm, metric.controlN >= readout.minPerArm,
                           metric.verdict != "not_enough_data", let low = metric.intervalLow, let high = metric.intervalHigh {
                            Text("Difference \(metric.formatted(metric.difference, signed: true)) · 95% interval [\(metric.formatted(low, signed: true)), \(metric.formatted(high, signed: true))]")
                                .font(.caption.monospacedDigit())
                        }
                        if let reason = metric.reason {
                            Text(reason).font(.caption).foregroundStyle(.secondary)
                        }
                    }
                }
                if readout.metrics.isEmpty {
                    Text("not enough data · Outcome estimates unavailable in this report")
                        .font(.callout).foregroundStyle(.secondary)
                }
            }
            .textSelection(.enabled)
        }
    }
}

struct TokenUsageExperimentTimingView: View {
    let timing: ExperimentTiming

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            timestamp("First launch of this key", epoch: timing.firstLaunchEpochS)
            if timing.running {
                if timing.switchedOnEpochS != nil {
                    timestamp("Current split/all state since", epoch: timing.switchedOnEpochS)
                } else if timing.switchedOnByEpochS != nil {
                    timestamp("Switch time unknown; already in effect", epoch: timing.switchedOnByEpochS)
                } else {
                    Text("Current split/all state since: unknown")
                }
            } else {
                Text("Not running now. This window may mix states.")
            }
            if timing.stateChangedInWindow {
                Text("State changed inside this window. Choose a range starting at the switch time, or use --since with boss cost experiment, to read only the current state.")
                    .foregroundStyle(.orange)
            }
        }
        .font(.caption)
    }

    private func timestamp(_ label: String, epoch: Int64?) -> some View {
        let date = epoch.flatMap { FriendlyDate.parse(epochSeconds: $0) }
        return Text("\(label): \(date.map { FriendlyDate.format($0, includeTodayLabel: true) } ?? "unknown")")
            .help(date.map { FriendlyDate.absolute($0) } ?? "No timestamp recorded")
    }
}

// Shared by the window and the isolated capture scene.
struct ExperimentComparisonPicker: View {
    let options: [ExperimentPickerOption]
    @Binding var selection: ExperimentComparisonTarget?
    var error: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Picker("Experiment", selection: $selection) {
                if options.isEmpty {
                    Text(error == nil ? "Loading experiments…" : "Experiments unavailable")
                        .tag(Optional<ExperimentComparisonTarget>.none)
                }
                ForEach(options) { option in
                    Text(option.label)
                        .help(option.description)
                        .tag(Optional(option.target))
                }
            }
            .disabled(options.isEmpty)
            if let option = options.first(where: { $0.target == selection }), !option.description.isEmpty {
                Text(option.description)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
        .frame(maxWidth: 320, alignment: .leading)
        .help(error ?? "Select an experiment (or Sol vs Astra) to compare Treatment vs Control")
    }
}
