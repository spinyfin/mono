import SwiftUI

/// The Token Usage window's Capacity tab: the engine's read-only router
/// state. Per driver it shows the routing switch, health, band, sustainable
/// and running workers, concurrency cap, funded-credit coverage, and every
/// allowance window. Below that it lists the classes whose policy fit has
/// exactly one driver (invariant I2).
struct TokenUsageCapacityView: View {
    let report: RouterStateReport?
    let loading: Bool
    let error: String?
    let connected: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            if let error {
                Label(error, systemImage: "exclamationmark.triangle.fill")
                    .font(.callout)
                    .foregroundStyle(.orange)
                    .padding(12)
                    .accessibilityIdentifier("token-usage-capacity-error")
            }
            if let report {
                content(report)
            } else if loading {
                ProgressView()
                    .controlSize(.regular)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            } else {
                emptyState
            }
        }
        .accessibilityIdentifier("token-usage-capacity")
    }

    private func content(_ report: RouterStateReport) -> some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 12) {
                header(report)
                if report.drivers.isEmpty {
                    Text("The engine reported no drivers.")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(12)
                        .background(Color.secondary.opacity(0.06), in: RoundedRectangle(cornerRadius: 8))
                } else {
                    ForEach(report.drivers) { driver in
                        driverCard(driver)
                    }
                }
                singleDriverClasses(report.singleDriverClasses)
            }
            .padding(12)
        }
        .opacity(error == nil ? 1 : 0.55)
    }

    private func header(_ report: RouterStateReport) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(alignment: .firstTextBaseline) {
                Text("Router capacity")
                    .font(.headline)
                Spacer()
                if let generated = FriendlyDate.format(epochSeconds: report.generatedAtEpochS) {
                    Text("Observed \(generated)")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .help(FriendlyDate.absolute(epochSeconds: report.generatedAtEpochS) ?? "")
                }
            }
            Text("Policy \(report.policyDigest)")
                .font(.caption)
                .foregroundStyle(.secondary)
                .textSelection(.enabled)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    private func driverCard(_ driver: RouteDriverState) -> some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                Text(RouteFormatter.driverLabel(driver.driver))
                    .font(.title3.weight(.semibold))
                badge(RouteCapacityFormatter.switchLabel(enabled: driver.enabled),
                      color: driver.enabled ? .green : .secondary)
                badge(RouteCapacityFormatter.healthLabel(driver.health),
                      color: driver.health == "held" ? .orange : .green)
                badge(RouteCapacityFormatter.bandLabel(driver.band),
                      color: bandColor(driver.band))
                Spacer(minLength: 8)
                VStack(alignment: .trailing, spacing: 2) {
                    Text("Sustainable \(RouteCapacityFormatter.workers(milli: driver.sustainableWorkersMilli))")
                    Text("Running \(RouteCapacityFormatter.runningWorkers(driver.runningWorkers))")
                }
                .font(.callout)
                .monospacedDigit()
            }
            if let coverage = RouteCapacityFormatter.creditCoverageLine(driver) {
                Label(coverage, systemImage: "creditcard")
                    .font(.callout)
                    .foregroundStyle(driver.creditCoverage?.available == true ? Color.green : Color.secondary)
            }
            if let cap = driver.concurrency {
                Label(RouteCapacityFormatter.concurrencyLine(cap), systemImage: "square.stack.3d.up")
                    .font(.callout)
                    .foregroundStyle(cap.occupancy >= cap.limit ? Color.orange : Color.secondary)
            }
            if !driver.holds.isEmpty {
                VStack(alignment: .leading, spacing: 4) {
                    ForEach(driver.holds) { hold in
                        Label(RouteCapacityFormatter.holdsLine(hold), systemImage: "pause.circle")
                            .font(.callout)
                            .foregroundStyle(.orange)
                    }
                }
            }
            Divider()
            if driver.allowances.isEmpty {
                Text("No quota allowance recorded.")
                    .font(.callout)
                    .foregroundStyle(.secondary)
            } else {
                let binding = RouteCapacityFormatter.bindingAllowances(in: driver)
                ForEach(driver.allowances) { allowance in
                    allowanceView(allowance, isBinding: binding.contains(allowance.allowance))
                }
            }
        }
        .padding(12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color.secondary.opacity(0.06), in: RoundedRectangle(cornerRadius: 10))
        .accessibilityIdentifier("token-usage-capacity-driver-\(driver.driver)")
    }

    private func allowanceView(_ allowance: RouteAllowanceState, isBinding: Bool) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                Text(RouteCapacityFormatter.allowanceLabel(allowance.allowance))
                    .font(.callout.weight(.semibold))
                if isBinding {
                    badge("Binding", color: .orange)
                }
                Spacer(minLength: 8)
                Text("Band \(RouteCapacityFormatter.bandLabel(allowance.band)) · Sustainable \(RouteCapacityFormatter.workers(milli: allowance.sustainableWorkersMilli)) · Running \(RouteCapacityFormatter.runningWorkers(allowance.runningWorkers))")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .monospacedDigit()
            }
            if allowance.consumers.count > 1 {
                Text("Shared by \(allowance.consumers.map { RouteFormatter.driverLabel($0) }.joined(separator: ", "))")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            if allowance.windows.isEmpty {
                Text(allowance.allowance == "bedrock_pay_per_token"
                     ? "No quota window; admission is bounded by the concurrency cap and throttle holds."
                     : "No window reading.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            } else {
                VStack(alignment: .leading, spacing: 0) {
                    ForEach(allowance.windows) { window in
                        windowRow(window)
                        if window.id != allowance.windows.last?.id {
                            Divider()
                        }
                    }
                }
            }
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color.secondary.opacity(0.06), in: RoundedRectangle(cornerRadius: 8))
    }

    private func windowRow(_ window: RouteWindowState) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                Text(RouteCapacityFormatter.windowLabel(window.id))
                    .font(.callout.weight(.medium))
                badge(RouteCapacityFormatter.roleLabel(window.role), color: .secondary)
                if window.status != "fresh" {
                    badge(RouteCapacityFormatter.statusLabel(window.status),
                          color: window.status == "stale" ? .orange : .secondary)
                }
                Spacer(minLength: 8)
                Text(RouteCapacityFormatter.usedLabel(window))
                    .font(.callout)
                    .monospacedDigit()
            }
            HStack(alignment: .firstTextBaseline, spacing: 12) {
                Text(RouteCapacityFormatter.resetLine(window))
                Text("Burn \(RouteCapacityFormatter.burn(window))")
                Text("Included budget \(RouteCapacityFormatter.includedBudgetLabel(window.includedBudget))")
            }
            .font(.caption)
            .foregroundStyle(.secondary)
        }
        .padding(.vertical, 6)
        .frame(maxWidth: .infinity, alignment: .leading)
        .help(RouteCapacityFormatter.resetHelp(window) ?? "")
    }

    private func singleDriverClasses(_ classes: [RouteSingleDriverClass]) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("Single-driver classes")
                .font(.headline)
            Text("Policy fit gives these classes exactly one driver, so that driver's outage stops them (invariant I2). This list comes from router state.")
                .font(.caption)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            if classes.isEmpty {
                Text("No class depends on a single driver.")
                    .font(.callout)
                    .foregroundStyle(.secondary)
            } else {
                VStack(alignment: .leading, spacing: 0) {
                    ForEach(classes) { row in
                        HStack(alignment: .firstTextBaseline) {
                            Text(RouteFormatter.workClassLabel(row.workClass))
                            Spacer(minLength: 8)
                            Text(RouteFormatter.driverLabel(row.driver))
                                .foregroundStyle(.secondary)
                        }
                        .font(.callout)
                        .padding(.vertical, 4)
                        .accessibilityIdentifier("token-usage-capacity-class-\(row.workClass)")
                        if row.id != classes.last?.id {
                            Divider()
                        }
                    }
                }
            }
        }
        .padding(12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color.secondary.opacity(0.06), in: RoundedRectangle(cornerRadius: 10))
    }

    private var emptyState: some View {
        ContentUnavailableView(
            connected ? "No router state" : "Waiting for engine connection",
            systemImage: connected ? "gauge.with.dots.needle.bottom.50percent" : "wifi.slash",
            description: Text(
                connected
                    ? "Router state appears after the engine answers the capacity request."
                    : "Reconnect to load router capacity."
            )
        )
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .accessibilityIdentifier("token-usage-capacity-empty")
    }

    private func badge(_ text: String, color: Color) -> some View {
        Text(text)
            .font(.caption2.weight(.semibold))
            .foregroundStyle(color)
            .padding(.horizontal, 6)
            .padding(.vertical, 2)
            .background(color.opacity(0.14), in: Capsule())
            .fixedSize()
    }

    private func bandColor(_ band: String) -> Color {
        switch band {
        case "open": return .green
        case "paced": return .yellow
        case "reserved": return .orange
        case "metered": return .purple
        case "held": return .red
        default: return .secondary
        }
    }
}
