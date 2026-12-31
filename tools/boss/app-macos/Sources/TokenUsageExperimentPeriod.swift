import SwiftUI

/// The span the Experiments tab reads. An experiment's evidence accumulates for
/// as long as it runs, so the tab starts on its whole life whatever range the
/// rest of the window shows.
enum ExperimentPeriod: String, Sendable {
    case wholeLife
    case windowRange

    struct Bounds: Equatable {
        /// Outcome reads: nil is unbounded.
        var since: Int64?
        var until: Int64?
        /// Usage rows always carry bounds.
        var usageSince: Int64
        var usageUntil: Int64
    }

    func isAllTime(range: TokenUsageRangePreset) -> Bool {
        self == .wholeLife || range == .all
    }

    /// Breakdown and Over time follow the window's Range control. A drill-down
    /// from Whole experiment must open them on all history so they show the
    /// same rows as the figure that was clicked.
    func destinationRange(current: TokenUsageRangePreset) -> TokenUsageRangePreset {
        self == .wholeLife ? .all : current
    }

    /// `rows` is the window's own rows query for `range`.
    func bounds(range: TokenUsageRangePreset, rows: TokenUsageQuery, now: Date) -> Bounds {
        if isAllTime(range: range) {
            return Bounds(since: nil, until: nil, usageSince: 0, usageUntil: Int64(now.timeIntervalSince1970))
        }
        return Bounds(
            since: rows.sinceEpochS, until: rows.untilEpochS,
            usageSince: rows.sinceEpochS, usageUntil: rows.untilEpochS
        )
    }
}

struct ExperimentPeriodPicker: View {
    @Binding var selection: ExperimentPeriod

    var body: some View {
        Picker("Period", selection: $selection) {
            Text("Whole experiment").tag(ExperimentPeriod.wholeLife)
            Text("Window range").tag(ExperimentPeriod.windowRange)
        }
        .frame(maxWidth: 220)
        .help("Whole experiment reads everything recorded; Window range follows the Range control above")
    }
}
