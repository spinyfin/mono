import SwiftUI

/// How often one driver's runs reported one token class. `notProvided` is a
/// limit of the driver; `missing` is a run that should have reported it.
struct TokenClassCoverage: Codable, Equatable, Hashable, Sendable {
    var `class`: String
    var measured: UInt32
    var notProvided: UInt32
    var missing: UInt32
}

/// Usage of one recorded model that the USD estimate leaves out for one
/// reason, computed by the engine.
struct UnpricedModelUsage: Codable, Equatable, Hashable, Sendable {
    var cause: String
    /// Nil when no model was recorded; `<mixed>` for several in one run.
    var model: String?
    var runs: UInt32
    var tokens: Int64
    /// Share of all the driver's recorded tokens, 0...1.
    var tokenShare: Double?

    /// What could not be priced, without reason codes.
    var summary: String {
        if cause == "model_mixed" || model == "<mixed>" {
            return TokenUsageFormatter.unpricedCauseLabel("model_mixed")
        }
        let reason = TokenUsageFormatter.unpricedCauseLabel(cause)
        guard let model else { return reason }
        return cause == "unknown_model" ? "\(model) has no list price" : "\(model): \(reason)"
    }

    func line(driver: String) -> String {
        let count = runs == 1 ? "1 run" : "\(runs) runs"
        guard let tokenShare else { return "\(driver): \(summary) (\(count))" }
        let share = TokenUsageFormatter.tokenShareText(tokenShare)
        return "\(driver): \(summary) — \(share) of \(driver) tokens (\(count))"
    }
}

/// Coverage of one driver's runs, computed by the engine.
struct DriverUsageCoverage: Codable, Equatable, Hashable, Sendable {
    var driver: String
    var runsTotal: UInt32
    var runsMeasured: UInt32
    var runsPriced: UInt32
    var runsUnpriced: UInt32
    var runsCreditBilled: UInt32
    var runsUnmeasured: UInt32
    var runsNeverLaunched: UInt32
    var classes: [TokenClassCoverage]
    var unpricedCauses: [UnpricedCauseCount]
    /// Unpriced usage by reason and model, most tokens first. Nil from an
    /// engine that does not compute it.
    var unpricedModels: [UnpricedModelUsage]? = nil

    /// Share of measured runs with a list price, or why there is none.
    var pricedText: String {
        let tokenBilled = runsPriced + runsUnpriced
        if tokenBilled > 0 {
            return "\(Self.share(runsPriced, of: tokenBilled)) (\(runsPriced)/\(tokenBilled))"
        }
        return runsCreditBilled > 0 ? "credit-billed" : "unknown"
    }

    func classText(_ name: String) -> String {
        guard let coverage = classes.first(where: { $0.class == name }) else { return "—" }
        let expected = coverage.measured + coverage.missing
        if expected == 0 {
            return coverage.notProvided > 0 ? "not provided" : "—"
        }
        let share = Self.share(coverage.measured, of: expected)
        return coverage.notProvided > 0 ? "\(share) (\(coverage.notProvided) not provided)" : share
    }

    /// Floors, so a share short of complete never reads as 100%.
    private static func share(_ part: UInt32, of whole: UInt32) -> String {
        String(format: "%.1f%%", (Double(part) * 1000 / Double(whole)).rounded(.down) / 10)
    }
}

/// Footer disclosure: each driver's priced share and measured token classes.
struct TokenUsageDriverCoverageView: View {
    let drivers: [DriverUsageCoverage]
    @State private var expanded = false

    private static let classes = [
        (key: "input", title: "Input"), (key: "output", title: "Output"),
        (key: "cache_creation", title: "Cache write"), (key: "cache_read", title: "Cache read"),
    ]

    var body: some View {
        DisclosureGroup(isExpanded: $expanded) {
            VStack(alignment: .leading, spacing: 6) {
                ScrollView(.vertical) {
                    grid
                }
                .frame(maxHeight: 190)
                .fixedSize(horizontal: false, vertical: true)
                Text("Priced is the share of token-measured runs with a list price. Credit-billed runs have no dollar price and are left out of it. Token columns show the share of runs that reported the class; “not provided” is a limit of the driver, not a gap.")
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            .padding(.top, 4)
        } label: {
            Text("Coverage by driver")
        }
        .disclosureGroupStyle(.fullRow)
        .font(.caption.monospacedDigit())
        .accessibilityIdentifier("token-usage-driver-coverage")
    }

    private var grid: some View {
        Grid(alignment: .leading, horizontalSpacing: 18, verticalSpacing: 4) {
            GridRow {
                Text("Driver")
                Text("Runs")
                Text("Priced")
                ForEach(Self.classes, id: \.key) { Text($0.title) }
                Text("Unmeasured")
                Text("Credit-billed")
                Text("Never launched")
            }
            .foregroundStyle(.secondary)
            ForEach(drivers, id: \.driver) { driver in
                GridRow {
                    Text(driver.driver)
                    Text(String(driver.runsTotal))
                    Text(driver.pricedText)
                    ForEach(Self.classes, id: \.key) { Text(driver.classText($0.key)) }
                    Text(String(driver.runsUnmeasured))
                    Text(String(driver.runsCreditBilled))
                    Text(String(driver.runsNeverLaunched))
                }
                if !driver.unpricedCauses.isEmpty {
                    GridRow {
                        Text("")
                        Text("Unpriced: \(TokenUsageFormatter.formatUnpricedCauses(driver.unpricedCauses))")
                            .foregroundStyle(.orange)
                            .gridCellColumns(9)
                    }
                }
            }
        }
        .textSelection(.enabled)
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

/// Names what the dollar figures leave out, beside them. Draws nothing when
/// everything is priced.
struct TokenUsageUnpricedNotice: View {
    let drivers: [DriverUsageCoverage]

    nonisolated static func lines(_ drivers: [DriverUsageCoverage]) -> [String] {
        drivers.flatMap { driver in
            (driver.unpricedModels ?? []).map { $0.line(driver: driver.driver) }
        }
    }

    var body: some View {
        let lines = Self.lines(drivers)
        if !lines.isEmpty {
            VStack(alignment: .leading, spacing: 2) {
                Label("Not priced, so dollar figures are minimums", systemImage: "exclamationmark.triangle.fill")
                    .fontWeight(.semibold)
                ScrollView(.vertical) {
                    VStack(alignment: .leading, spacing: 2) {
                        ForEach(lines, id: \.self) { Text($0) }
                    }
                    .textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading)
                }
                .frame(maxHeight: 96)
                .fixedSize(horizontal: false, vertical: true)
            }
            .font(.caption.monospacedDigit())
            .foregroundStyle(.orange)
            .accessibilityIdentifier("token-usage-unpriced")
        }
    }
}
