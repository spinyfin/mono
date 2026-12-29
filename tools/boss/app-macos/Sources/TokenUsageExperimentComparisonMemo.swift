/// Everything the Experiments tab's comparison is built from. Two equal values
/// build the same snapshot.
enum ExperimentComparisonInputs: Equatable {
    case sol(report: SolComparisonReport, isAllTime: Bool)
    case experiment(
        key: String,
        usageReport: TokenUsageRowsReport?,
        outcomesReport: ExperimentOutcomesReport?,
        registryEntries: [ExperimentListEntry]?,
        masterSwitchOn: Bool?,
        estimateUsd: Bool,
        driverFilter: String?,
        outcomesLoading: Bool,
        outcomesError: String?,
        isAllTime: Bool = false
    )

    func build() -> ExperimentComparisonSnapshot {
        switch self {
        case .sol(let report, let isAllTime):
            return ExperimentComparisonBuilder.buildSolComparison(report: report, isAllTime: isAllTime)
        case .experiment(
            let key, let usageReport, let outcomesReport, let registryEntries,
            let masterSwitchOn, let estimateUsd, let driverFilter, let outcomesLoading,
            let outcomesError, let isAllTime
        ):
            return ExperimentComparisonBuilder.buildExperiment(
                key: key,
                usageReport: usageReport,
                outcomesReport: outcomesReport,
                registryEntries: registryEntries,
                masterSwitchOn: masterSwitchOn,
                estimateUsd: estimateUsd,
                driverFilter: driverFilter,
                outcomesLoading: outcomesLoading,
                outcomesError: outcomesError,
                isAllTime: isAllTime
            )
        }
    }
}

/// Holds the last built comparison so a body evaluation with unchanged inputs
/// does not rebuild the usage tree. A plain class held in `@State`: filling it
/// during `body` must not invalidate the view.
@MainActor
final class ExperimentComparisonMemo {
    private var cached: (inputs: ExperimentComparisonInputs, snapshot: ExperimentComparisonSnapshot)?
    /// Reads and rebuilds so far, observed by tests.
    private(set) var lookupCount = 0
    private(set) var buildCount = 0

    func snapshot(for inputs: ExperimentComparisonInputs?) -> ExperimentComparisonSnapshot? {
        lookupCount += 1
        guard let inputs else { return nil }
        if let cached, cached.inputs == inputs { return cached.snapshot }
        buildCount += 1
        let snapshot = inputs.build()
        cached = (inputs, snapshot)
        return snapshot
    }
}
