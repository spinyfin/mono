import Foundation

/// Wire shapes for `get_token_usage_series` / `token_usage_series`.
///
/// Every figure here is computed by the engine: bucket measurements, the
/// share of a bucket's total, and the five normalizer ratios. The app picks
/// a field and draws it; it never adds, divides or compares two token
/// counts. A ratio the engine could not compute is `nil` and is drawn as a
/// gap, never as zero.

enum UsageBucketWidth: String, Codable, CaseIterable, Hashable, Sendable {
    case hour
    case day
    case week
    case month

    var label: String { rawValue }
}

/// Engine-computed normalizer ratios for one `(bucket, group)` cell.
struct UsageRatios: Codable, Equatable, Hashable, Sendable {
    var tokensPerActiveHour: Double?
    var tokensPerCompletedExecution: Double?
    var tokensPerCompletedTask: Double?
    var tokensPerPr: Double?
    var tokensPerRun: Double?
    var usdPerPr: Double?
    var usdPerRun: Double?
    var usdPerCompletedExecution: Double?
    var usdPerActiveHour: Double?
    var usdPerCompletedTask: Double?
}

/// One `(bucket, group)` cell. Emitted only when the group has at least one
/// fact in the bucket, so an absent cell is "no activity", not zero.
struct UsageCell: Codable, Equatable, Hashable, Sendable {
    var distinctPrs: UInt32
    var executionsCompleted: UInt32
    var group: String
    var measurement: CostMeasurement
    var ratios: UsageRatios
    var tasksCompleted: UInt32
    var tasksCompletedCost: CostMeasurement
    var shareOfBucketTotalTokens: Double?
    var workerUsdRuns: UInt32? = nil
    var executionsCompletedUsd: UInt32? = nil
    var distinctPrsUsd: UInt32? = nil
    var tasksCompletedUsd: UInt32? = nil
    var tasksCompletedUsdCost: CostMeasurement? = nil
    var activeUsdMs: Int64? = nil
    var activeUsdCost: CostMeasurement? = nil
}

struct UsageBucket: Codable, Equatable, Hashable, Sendable {
    var startEpochS: Int64
    var cells: [UsageCell]
}

/// A coverage note. `epochS`, when present, is a boundary a chart can shade
/// up to (`capture_started`, `dimension_started`, `retention_bounded`).
struct UsageSeriesNote: Codable, Equatable, Hashable, Sendable {
    var code: String
    var epochS: Int64?
    var detail: String
}

struct UsageSeriesCoverage: Codable, Equatable, Hashable, Sendable {
    var byCaveat: [UsageCaveatCount]
    var notes: [UsageSeriesNote]
    var runsExcludedFromActiveHour: UInt32
    var dataFromEpochS: Int64?
    var dimensionFromEpochS: Int64?
    var runsExcludedCreditBilled: UInt32
    var executionsExcludedCreditBilled: UInt32
    var tasksExcludedCreditBilled: UInt32
    var excludedCreditTotals: [ProviderCreditTotals]
    /// Priced share and unpriced models per driver, when USD was requested.
    var byDriver: [DriverUsageCoverage]

    init(
        byCaveat: [UsageCaveatCount],
        notes: [UsageSeriesNote],
        runsExcludedFromActiveHour: UInt32,
        dataFromEpochS: Int64? = nil,
        dimensionFromEpochS: Int64? = nil,
        runsExcludedCreditBilled: UInt32 = 0,
        executionsExcludedCreditBilled: UInt32 = 0,
        tasksExcludedCreditBilled: UInt32 = 0,
        excludedCreditTotals: [ProviderCreditTotals] = [],
        byDriver: [DriverUsageCoverage] = []
    ) {
        self.byCaveat = byCaveat
        self.notes = notes
        self.runsExcludedFromActiveHour = runsExcludedFromActiveHour
        self.dataFromEpochS = dataFromEpochS
        self.dimensionFromEpochS = dimensionFromEpochS
        self.runsExcludedCreditBilled = runsExcludedCreditBilled
        self.executionsExcludedCreditBilled = executionsExcludedCreditBilled
        self.tasksExcludedCreditBilled = tasksExcludedCreditBilled
        self.excludedCreditTotals = excludedCreditTotals
        self.byDriver = byDriver
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        byCaveat = try c.decodeIfPresent([UsageCaveatCount].self, forKey: .byCaveat) ?? []
        notes = try c.decodeIfPresent([UsageSeriesNote].self, forKey: .notes) ?? []
        runsExcludedFromActiveHour = try c.decodeIfPresent(UInt32.self, forKey: .runsExcludedFromActiveHour) ?? 0
        dataFromEpochS = try c.decodeIfPresent(Int64.self, forKey: .dataFromEpochS)
        dimensionFromEpochS = try c.decodeIfPresent(Int64.self, forKey: .dimensionFromEpochS)
        runsExcludedCreditBilled = try c.decodeIfPresent(UInt32.self, forKey: .runsExcludedCreditBilled) ?? 0
        executionsExcludedCreditBilled = try c.decodeIfPresent(UInt32.self, forKey: .executionsExcludedCreditBilled) ?? 0
        tasksExcludedCreditBilled = try c.decodeIfPresent(UInt32.self, forKey: .tasksExcludedCreditBilled) ?? 0
        excludedCreditTotals = try c.decodeIfPresent([ProviderCreditTotals].self, forKey: .excludedCreditTotals) ?? []
        byDriver = try c.decodeIfPresent([DriverUsageCoverage].self, forKey: .byDriver) ?? []
    }
}

struct TokenUsageSeriesReport: Codable, Equatable, Hashable, Sendable {
    var bucketSecs: Int64
    var bucketWidth: UsageBucketWidth
    var captureStartEpochS: Int64
    var coverage: UsageSeriesCoverage
    var generatedAtEpochS: Int64
    var sinceEpochS: Int64
    var spansCaptureBoundary: Bool
    var untilEpochS: Int64
    var buckets: [UsageBucket]
    var groups: [String]
    var pricingGaps: [String]
    var groupBy: UsageDimension?
    /// Display labels keyed by machine group value. Filled by `parse` from the
    /// raw payload: `JSONDecoder.convertFromSnakeCase` would rewrite these
    /// dictionary keys (`task_kind` → `taskKind`), so they never go through it.
    var groupLabels: [String: String] = [:]
    /// Experiments recorded by runs in the requested range, before filters.
    /// Replies from an older engine omit it, which reads as none observed.
    var observedExperiments: [UsageObservedExperiment] = []
    var timeZone: String? = nil
    var quotaBuckets: [UsageQuotaBucket] = []
    var quotaHistoryError: String? = nil
    var maxGapSeconds: Int64? = nil
    var retentionDays: Int64? = nil

    private enum CodingKeys: String, CodingKey {
        case bucketSecs, bucketWidth, captureStartEpochS, coverage, generatedAtEpochS
        case sinceEpochS, spansCaptureBoundary, untilEpochS, buckets, groups
        case pricingGaps, groupBy, observedExperiments, timeZone, quotaBuckets
        case quotaHistoryError, maxGapSeconds, retentionDays
    }

    static func parse(_ value: Any) -> TokenUsageSeriesReport? {
        guard var object = value as? [String: Any] else { return nil }
        let labels = object.removeValue(forKey: "group_labels") as? [String: String] ?? [:]
        guard JSONSerialization.isValidJSONObject(object),
              let data = try? JSONSerialization.data(withJSONObject: object)
        else { return nil }
        guard var report = parse(data: data) else { return nil }
        report.groupLabels = labels
        return report
    }

    static func parse(data: Data) -> TokenUsageSeriesReport? {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try? decoder.decode(TokenUsageSeriesReport.self, from: data)
    }
}

extension TokenUsageSeriesReport {
    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        timeZone = try c.decodeIfPresent(String.self, forKey: .timeZone)
        bucketSecs = try c.decode(Int64.self, forKey: .bucketSecs)
        bucketWidth = try c.decode(UsageBucketWidth.self, forKey: .bucketWidth)
        captureStartEpochS = try c.decode(Int64.self, forKey: .captureStartEpochS)
        coverage = try c.decode(UsageSeriesCoverage.self, forKey: .coverage)
        generatedAtEpochS = try c.decode(Int64.self, forKey: .generatedAtEpochS)
        sinceEpochS = try c.decode(Int64.self, forKey: .sinceEpochS)
        spansCaptureBoundary = try c.decode(Bool.self, forKey: .spansCaptureBoundary)
        untilEpochS = try c.decode(Int64.self, forKey: .untilEpochS)
        buckets = try c.decode([UsageBucket].self, forKey: .buckets)
        groups = try c.decode([String].self, forKey: .groups)
        pricingGaps = try c.decode([String].self, forKey: .pricingGaps)
        groupBy = try c.decodeIfPresent(UsageDimension.self, forKey: .groupBy)
        observedExperiments = try c.decodeIfPresent([UsageObservedExperiment].self, forKey: .observedExperiments) ?? []
        quotaBuckets = try c.decodeIfPresent([UsageQuotaBucket].self, forKey: .quotaBuckets) ?? []
        quotaHistoryError = try c.decodeIfPresent(String.self, forKey: .quotaHistoryError)
        maxGapSeconds = try c.decodeIfPresent(Int64.self, forKey: .maxGapSeconds)
        retentionDays = try c.decodeIfPresent(Int64.self, forKey: .retentionDays)
    }
}

/// Toolbar query for the Over time tab. `bucketWidth` stays unset so the
/// engine picks a width from the span and coarsens at its cell cap.
struct TokenUsageSeriesQuery: Equatable, Sendable {
    var sinceEpochS: Int64
    var untilEpochS: Int64
    var filters: [UsageFilter]
    var groupBy: UsageDimension?
    var estimateUsd: Bool
    var experiment: String? = nil
}

typealias TokenUsageSeriesSessionState = UsageRequestState<TokenUsageSeriesReport>
