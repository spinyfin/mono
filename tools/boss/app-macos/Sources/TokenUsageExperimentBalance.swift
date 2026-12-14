import SwiftUI

struct ExperimentBalance: Codable, Equatable, Hashable, Sendable {
    var byFirstDriver: [ExperimentBalanceGroup]
    var byProduct: [ExperimentBalanceGroup]
}

struct ExperimentBalanceGroup: Codable, Equatable, Hashable, Sendable, Identifiable {
    var key: String?
    var label: String
    var sampleRatio: ExperimentSampleRatio

    var id: String { key.map { "known:\($0)" } ?? "unknown" }
    var displayLabel: String {
        guard let key, key != label else { return label }
        return "\(label) (\(key))"
    }
    var summary: String {
        let ratio = sampleRatio
        let p = ratio.twoSidedPValue.map { String(format: "%.6f", $0) } ?? "unknown"
        return "Treatment \(ratio.treatmentFamilies) / Control \(ratio.controlFamilies) · expected \(String(format: "%.0f%%", ratio.expectedTreatmentShare * 100)) treatment · two-sided binomial p=\(p)"
    }
}

struct TokenUsageExperimentBalanceView: View {
    let balance: ExperimentBalance

    var body: some View {
        ExperimentSectionCard {
            VStack(alignment: .leading, spacing: 10) {
                Text("Balance checks").font(.headline)
                groups("By first-launch driver", balance.byFirstDriver, isDriver: true)
                groups("By product", balance.byProduct)
                Text("Enrolled families before PR/stage exclusions. These checks use the full selected experiment window, including when a driver is selected. Warnings flag possible assignment or population differences; they do not withhold deltas. Historical split changes can explain a warning.")
                    .font(.caption).foregroundStyle(.secondary)
            }
        }
    }

    private func groups(_ title: String, _ groups: [ExperimentBalanceGroup], isDriver: Bool = false) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(title).font(.subheadline.weight(.semibold))
            if groups.isEmpty {
                Text("No enrolled families").font(.caption).foregroundStyle(.secondary)
            }
            ForEach(groups) { group in
                VStack(alignment: .leading, spacing: 3) {
                    Text(isDriver ? TokenUsageFormatter.experimentDriverLabel(group.key ?? "unknown") : group.displayLabel).font(.callout.weight(.medium))
                    Text(group.summary).font(.caption.monospacedDigit()).textSelection(.enabled)
                    if group.sampleRatio.warning {
                        Label("Imbalance (p < 0.01)", systemImage: "exclamationmark.triangle.fill")
                            .font(.callout.weight(.semibold)).foregroundStyle(.orange)
                    }
                }
            }
        }
    }
}

/// Reuses the same formatted metrics and comparability gates as the full tables.
/// Always visible alongside pooled outcomes; the toggle adds full arm detail.
struct ExperimentDriverDeltaSummary: View {
    let snapshot: ExperimentComparisonSnapshot

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Divider()
            Text("Deltas by first-launch driver").font(.subheadline.weight(.semibold))
            Text("Treatment − Control. Family counts are Treatment/Control. Driver columns use the same outcome cohort as Pooled, after PR exclusions and any reached-stage filter, so counts can differ from the balance checks. These are not adjusted causal estimates.")
                .font(.caption).foregroundStyle(.secondary)
            if snapshot.driverBreakdowns.isEmpty {
                Text("No first-driver outcome data in this range.").font(.caption).foregroundStyle(.secondary)
            } else {
                ScrollView(.horizontal) {
                    Grid(alignment: .leading, horizontalSpacing: 20, verticalSpacing: 6) {
                        GridRow {
                            Text("Metric")
                            Text("Pooled")
                            ForEach(snapshot.driverBreakdowns) { driver in
                                Text("\(driver.label) (\(driver.treatmentFamilies)/\(driver.controlFamilies))")
                            }
                        }.fontWeight(.semibold)
                        ForEach(snapshot.outcomeRows + snapshot.affectedStageRunRows) { row in
                            GridRow {
                                Text(row.metric)
                                Text(snapshot.showDeltaColumn ? (row.delta?.display ?? "unknown") : "not comparable")
                                ForEach(snapshot.driverBreakdowns) { driver in
                                    Text(Self.deltaText(rowID: row.id, driver: driver))
                                }
                            }
                        }
                    }.font(.caption.monospacedDigit())
                }
                ForEach(snapshot.driverBreakdowns) { driver in
                    if let reason = driver.notComparableReason {
                        Text("\(driver.label): \(reason)").font(.caption).foregroundStyle(.secondary)
                    }
                    if let reason = driver.estimatedUsdNotComparableReason {
                        Text("\(driver.label) cost: \(reason)").font(.caption).foregroundStyle(.secondary)
                    }
                }
            }
        }
    }

    nonisolated static func deltaText(rowID: String, driver: ExperimentDriverComparison) -> String {
        guard driver.showDeltaColumn else { return "not comparable" }
        return (driver.rows + driver.affectedStageRunRows).first { $0.id == rowID }?.delta?.display ?? "unknown"
    }
}
