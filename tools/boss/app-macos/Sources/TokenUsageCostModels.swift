import Foundation

/// Wire shapes for the two engine cost reports the Token Usage window and the
/// work-item cost section show: `get_top_cost_consumers` (`top_cost_consumers`)
/// and `get_work_item_cost_report` (`work_item_cost_report`).
///
/// As with `TokenUsageRowsReport`, the engine computes every figure and the app
/// only picks a field and formats it. `CostMeasurement` is shared with the rows
/// report.

enum UsageWireDecoder {
    static func decode<Value: Decodable>(_ type: Value.Type, from value: Any) -> Value? {
        guard JSONSerialization.isValidJSONObject(value),
              let data = try? JSONSerialization.data(withJSONObject: value)
        else { return nil }
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try? decoder.decode(Value.self, from: data)
    }
}

/// One ranked run of `top_cost_consumers`.
struct CostTopRow: Codable, Equatable, Hashable, Sendable, Identifiable {
    var tokensPartial: Bool
    var executionId: String
    var runId: String
    var workItemId: String
    var shortId: Int64?
    var cacheCreationTokens: Int64?
    var cacheReadTokens: Int64?
    var inputTokens: Int64?
    var kind: String
    var name: String
    var outputTokens: Int64?
    var status: String
    var totalTokens: Int64
    var effortLevel: String?
    var driver: String?
    var caveats: [UsageCaveat]
    var inputConvention: InputConvention
    var estimatedUsd: Double?
    var unsplitCacheWrite: Bool
    var model: String?
    var reasoning: String?
    var startedAtEpochS: Int64?

    var id: String { runId }

    init(
        tokensPartial: Bool = false,
        executionId: String,
        runId: String,
        workItemId: String,
        shortId: Int64? = nil,
        cacheCreationTokens: Int64? = nil,
        cacheReadTokens: Int64? = nil,
        inputTokens: Int64? = nil,
        kind: String,
        name: String,
        outputTokens: Int64? = nil,
        status: String,
        totalTokens: Int64,
        effortLevel: String? = nil,
        driver: String? = nil,
        caveats: [UsageCaveat] = [],
        inputConvention: InputConvention = .unknown,
        estimatedUsd: Double? = nil,
        unsplitCacheWrite: Bool = false,
        model: String? = nil,
        reasoning: String? = nil,
        startedAtEpochS: Int64? = nil
    ) {
        self.tokensPartial = tokensPartial
        self.executionId = executionId
        self.runId = runId
        self.workItemId = workItemId
        self.shortId = shortId
        self.cacheCreationTokens = cacheCreationTokens
        self.cacheReadTokens = cacheReadTokens
        self.inputTokens = inputTokens
        self.kind = kind
        self.name = name
        self.outputTokens = outputTokens
        self.status = status
        self.totalTokens = totalTokens
        self.effortLevel = effortLevel
        self.driver = driver
        self.caveats = caveats
        self.inputConvention = inputConvention
        self.estimatedUsd = estimatedUsd
        self.unsplitCacheWrite = unsplitCacheWrite
        self.model = model
        self.reasoning = reasoning
        self.startedAtEpochS = startedAtEpochS
    }

    // The engine omits `unsplit_cache_write` when false and the optional fields
    // when absent, so each decodes leniently.
    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        tokensPartial = try c.decodeIfPresent(Bool.self, forKey: .tokensPartial) ?? false
        executionId = try c.decode(String.self, forKey: .executionId)
        runId = try c.decode(String.self, forKey: .runId)
        workItemId = try c.decode(String.self, forKey: .workItemId)
        shortId = try c.decodeIfPresent(Int64.self, forKey: .shortId)
        cacheCreationTokens = try c.decodeIfPresent(Int64.self, forKey: .cacheCreationTokens)
        cacheReadTokens = try c.decodeIfPresent(Int64.self, forKey: .cacheReadTokens)
        inputTokens = try c.decodeIfPresent(Int64.self, forKey: .inputTokens)
        kind = try c.decode(String.self, forKey: .kind)
        name = try c.decode(String.self, forKey: .name)
        outputTokens = try c.decodeIfPresent(Int64.self, forKey: .outputTokens)
        status = try c.decode(String.self, forKey: .status)
        totalTokens = try c.decode(Int64.self, forKey: .totalTokens)
        effortLevel = try c.decodeIfPresent(String.self, forKey: .effortLevel)
        driver = try c.decodeIfPresent(String.self, forKey: .driver)
        caveats = try c.decodeIfPresent([UsageCaveat].self, forKey: .caveats) ?? []
        inputConvention = try c.decodeIfPresent(InputConvention.self, forKey: .inputConvention) ?? .unknown
        estimatedUsd = try c.decodeIfPresent(Double.self, forKey: .estimatedUsd)
        unsplitCacheWrite = try c.decodeIfPresent(Bool.self, forKey: .unsplitCacheWrite) ?? false
        model = try c.decodeIfPresent(String.self, forKey: .model)
        reasoning = try c.decodeIfPresent(String.self, forKey: .reasoning)
        startedAtEpochS = try c.decodeIfPresent(Int64.self, forKey: .startedAtEpochS)
    }
}

/// A coordinator session whose usage could not be read: unknown, never zero.
struct CostUnmeasuredCoordinatorRow: Codable, Equatable, Hashable, Sendable {
    var executionId: String
    var label: String
    var status: String
    var reason: String?
}

struct UnmeasuredKindCount: Codable, Equatable, Hashable, Sendable {
    var kind: String
    var count: UInt32
}

/// One credit-billed run listed beside the token ranking. Kept out of
/// `TopCostReport.rows` so credits are never mixed with or ranked alongside tokens.
struct CostCreditTopRow: Codable, Equatable, Hashable, Sendable, Identifiable {
    var executionId: String
    var runId: String
    var workItemId: String
    var shortId: Int64?
    var kind: String
    var name: String
    var status: String
    var driver: String?
    var model: String?
    var effortLevel: String?
    var startedAtEpochS: Int64?
    var providerCredits: RunProviderCredits?
    var unpriceableCause: String?
    /// USD derived from this run's recorded credits at the configured rate.
    var creditDerivedUsd: CreditUsdDerivation? = nil
    var caveats: [UsageCaveat]

    var id: String { runId }

    init(
        executionId: String,
        runId: String,
        workItemId: String,
        shortId: Int64? = nil,
        kind: String,
        name: String,
        status: String,
        driver: String? = nil,
        model: String? = nil,
        effortLevel: String? = nil,
        startedAtEpochS: Int64? = nil,
        providerCredits: RunProviderCredits? = nil,
        unpriceableCause: String? = nil,
        creditDerivedUsd: CreditUsdDerivation? = nil,
        caveats: [UsageCaveat] = []
    ) {
        self.executionId = executionId
        self.runId = runId
        self.workItemId = workItemId
        self.shortId = shortId
        self.kind = kind
        self.name = name
        self.status = status
        self.driver = driver
        self.model = model
        self.effortLevel = effortLevel
        self.startedAtEpochS = startedAtEpochS
        self.providerCredits = providerCredits
        self.unpriceableCause = unpriceableCause
        self.creditDerivedUsd = creditDerivedUsd
        self.caveats = caveats
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        executionId = try c.decode(String.self, forKey: .executionId)
        runId = try c.decode(String.self, forKey: .runId)
        workItemId = try c.decode(String.self, forKey: .workItemId)
        shortId = try c.decodeIfPresent(Int64.self, forKey: .shortId)
        kind = try c.decode(String.self, forKey: .kind)
        name = try c.decode(String.self, forKey: .name)
        status = try c.decode(String.self, forKey: .status)
        driver = try c.decodeIfPresent(String.self, forKey: .driver)
        model = try c.decodeIfPresent(String.self, forKey: .model)
        effortLevel = try c.decodeIfPresent(String.self, forKey: .effortLevel)
        startedAtEpochS = try c.decodeIfPresent(Int64.self, forKey: .startedAtEpochS)
        providerCredits = try c.decodeIfPresent(RunProviderCredits.self, forKey: .providerCredits)
        unpriceableCause = try c.decodeIfPresent(String.self, forKey: .unpriceableCause)
        creditDerivedUsd = try c.decodeIfPresent(CreditUsdDerivation.self, forKey: .creditDerivedUsd)
        caveats = try c.decodeIfPresent([UsageCaveat].self, forKey: .caveats) ?? []
    }
}

struct TopCostReport: Codable, Equatable, Hashable, Sendable {
    var rows: [CostTopRow]
    var excludedUnmeasuredCount: UInt32
    var unmeasuredCoordinator: [CostUnmeasuredCoordinatorRow]
    var excludedUnmeasuredByKind: [UnmeasuredKindCount]
    var generatedAtEpochS: Int64
    var limit: UInt32
    var pricingGaps: [String]
    /// Priced share and unpriced models per driver over the in-range runs.
    /// Empty from an engine that predates this field.
    var driverCoverage: [DriverUsageCoverage]
    var sinceEpochS: Int64
    var truncated: Bool
    var untilEpochS: Int64
    var excludedCreditBilledCount: UInt32
    var creditRows: [CostCreditTopRow]
    var creditRowsTruncated: Bool
    var creditTotals: [ProviderCreditTotals]

    init(
        rows: [CostTopRow],
        excludedUnmeasuredCount: UInt32,
        unmeasuredCoordinator: [CostUnmeasuredCoordinatorRow],
        excludedUnmeasuredByKind: [UnmeasuredKindCount],
        generatedAtEpochS: Int64,
        limit: UInt32,
        pricingGaps: [String],
        driverCoverage: [DriverUsageCoverage] = [],
        sinceEpochS: Int64,
        truncated: Bool,
        untilEpochS: Int64,
        excludedCreditBilledCount: UInt32 = 0,
        creditRows: [CostCreditTopRow] = [],
        creditRowsTruncated: Bool = false,
        creditTotals: [ProviderCreditTotals] = []
    ) {
        self.rows = rows
        self.excludedUnmeasuredCount = excludedUnmeasuredCount
        self.unmeasuredCoordinator = unmeasuredCoordinator
        self.excludedUnmeasuredByKind = excludedUnmeasuredByKind
        self.generatedAtEpochS = generatedAtEpochS
        self.limit = limit
        self.pricingGaps = pricingGaps
        self.driverCoverage = driverCoverage
        self.sinceEpochS = sinceEpochS
        self.truncated = truncated
        self.untilEpochS = untilEpochS
        self.excludedCreditBilledCount = excludedCreditBilledCount
        self.creditRows = creditRows
        self.creditRowsTruncated = creditRowsTruncated
        self.creditTotals = creditTotals
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        rows = try c.decode([CostTopRow].self, forKey: .rows)
        excludedUnmeasuredCount = try c.decode(UInt32.self, forKey: .excludedUnmeasuredCount)
        unmeasuredCoordinator = try c.decodeIfPresent([CostUnmeasuredCoordinatorRow].self, forKey: .unmeasuredCoordinator) ?? []
        excludedUnmeasuredByKind = try c.decodeIfPresent([UnmeasuredKindCount].self, forKey: .excludedUnmeasuredByKind) ?? []
        generatedAtEpochS = try c.decode(Int64.self, forKey: .generatedAtEpochS)
        limit = try c.decode(UInt32.self, forKey: .limit)
        pricingGaps = try c.decodeIfPresent([String].self, forKey: .pricingGaps) ?? []
        driverCoverage = try c.decodeIfPresent([DriverUsageCoverage].self, forKey: .driverCoverage) ?? []
        sinceEpochS = try c.decode(Int64.self, forKey: .sinceEpochS)
        truncated = try c.decode(Bool.self, forKey: .truncated)
        untilEpochS = try c.decode(Int64.self, forKey: .untilEpochS)
        excludedCreditBilledCount = try c.decodeIfPresent(UInt32.self, forKey: .excludedCreditBilledCount) ?? 0
        creditRows = try c.decodeIfPresent([CostCreditTopRow].self, forKey: .creditRows) ?? []
        creditRowsTruncated = try c.decodeIfPresent(Bool.self, forKey: .creditRowsTruncated) ?? false
        creditTotals = try c.decodeIfPresent([ProviderCreditTotals].self, forKey: .creditTotals) ?? []
    }

    static func parse(_ value: Any) -> TopCostReport? {
        UsageWireDecoder.decode(TopCostReport.self, from: value)
    }
}

/// One execution of a work item's cost report.
struct ExecutionCostRow: Codable, Equatable, Hashable, Sendable, Identifiable {
    var executionId: String
    var kind: String
    var models: [String]
    var status: String
    var measurement: CostMeasurement

    var id: String { executionId }
}

struct TaskCostReport: Codable, Equatable, Hashable, Sendable {
    var workItemId: String
    var shortId: Int64?
    var byExecution: [ExecutionCostRow]
    var generatedAtEpochS: Int64
    var name: String
    var overall: CostMeasurement
    var pricingGaps: [String]
    /// Revision tasks folded into `overall`; zero when the request did not ask
    /// for revisions or the item has none.
    var revisionsIncluded: UInt32
    /// Inclusive created_at of the oldest run in this report.
    var firstRunCreatedAtEpochS: Int64?
    /// Inclusive created_at of the newest run in this report.
    var lastRunCreatedAtEpochS: Int64?

    init(
        workItemId: String,
        shortId: Int64? = nil,
        byExecution: [ExecutionCostRow],
        generatedAtEpochS: Int64,
        name: String,
        overall: CostMeasurement,
        pricingGaps: [String] = [],
        revisionsIncluded: UInt32 = 0,
        firstRunCreatedAtEpochS: Int64? = nil,
        lastRunCreatedAtEpochS: Int64? = nil
    ) {
        self.workItemId = workItemId
        self.shortId = shortId
        self.byExecution = byExecution
        self.generatedAtEpochS = generatedAtEpochS
        self.name = name
        self.overall = overall
        self.pricingGaps = pricingGaps
        self.revisionsIncluded = revisionsIncluded
        self.firstRunCreatedAtEpochS = firstRunCreatedAtEpochS
        self.lastRunCreatedAtEpochS = lastRunCreatedAtEpochS
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        workItemId = try c.decode(String.self, forKey: .workItemId)
        shortId = try c.decodeIfPresent(Int64.self, forKey: .shortId)
        byExecution = try c.decode([ExecutionCostRow].self, forKey: .byExecution)
        generatedAtEpochS = try c.decode(Int64.self, forKey: .generatedAtEpochS)
        name = try c.decode(String.self, forKey: .name)
        overall = try c.decode(CostMeasurement.self, forKey: .overall)
        pricingGaps = try c.decodeIfPresent([String].self, forKey: .pricingGaps) ?? []
        revisionsIncluded = try c.decodeIfPresent(UInt32.self, forKey: .revisionsIncluded) ?? 0
        firstRunCreatedAtEpochS = try c.decodeIfPresent(Int64.self, forKey: .firstRunCreatedAtEpochS)
        lastRunCreatedAtEpochS = try c.decodeIfPresent(Int64.self, forKey: .lastRunCreatedAtEpochS)
    }

    static func parse(_ value: Any) -> TaskCostReport? {
        UsageWireDecoder.decode(TaskCostReport.self, from: value)
    }
}

/// Query for the Top runs tab. The window's range is the only filter.
struct TopCostQuery: Equatable, Sendable {
    /// Rows the tab asks the engine for; the engine reports `truncated` when
    /// more measured runs matched.
    static let defaultLimit: UInt32 = 100

    var sinceEpochS: Int64
    var untilEpochS: Int64
    var limit: UInt32 = TopCostQuery.defaultLimit
    var estimateUsd: Bool
}

typealias TopCostSessionState = UsageRequestState<TopCostReport>
typealias WorkItemCostSessionState = UsageRequestState<TaskCostReport>

/// A request from elsewhere in the app to show one work item's runs in the
/// Token Usage window. `token` makes two requests for the same item distinct.
struct TokenUsageFocusRequest: Equatable, Sendable {
    var workItemId: String
    var token: UUID = UUID()
    var firstRunCreatedAtEpochS: Int64? = nil
    var lastRunCreatedAtEpochS: Int64? = nil
}

/// Whether a pending "Open in Token Usage" jump should select, wait, drop, or
/// surface a truncated miss. Extracted so the keep/drop decision is a pure
/// function of the matching report, not of whatever tree was on screen before
/// the jump reset the query.
enum TokenUsageFocusOutcome: Equatable, Sendable {
    /// The item is in the tree of a report that matches the jump's query.
    case select
    /// Hold the request until that matching report arrives.
    case wait
    /// A paged report was read without naming the item, which may sort beyond
    /// its first page: ask again, naming it.
    case read
    /// A complete matching report does not contain the item, so it has no runs.
    case drop
    /// A matching report was truncated and does not contain the item: absence
    /// is not proof that the item has no runs.
    case truncated
}

enum TokenUsageFocus {
    /// The work item an overview must include even beyond its first page: the
    /// one a jump is waiting for, else the one owning the selected row.
    static func workItemId(pending: TokenUsageFocusRequest?, selection: Set<String>) -> String? {
        if let pending { return pending.workItemId }
        // Row ids are paths; the innermost task segment owns the row.
        let segment = selection.first?.split(separator: "/").last { $0.hasPrefix("task:") }
        return segment.map { String($0.dropFirst("task:".count)) }
    }

    /// Half-open `[since, until)` covering every run in the work-item cost
    /// report. `nil` when the report has no runs, in which case the jump keeps
    /// all-history.
    static func jumpBounds(from request: TokenUsageFocusRequest) -> (since: Int64, until: Int64)? {
        guard let first = request.firstRunCreatedAtEpochS, let last = request.lastRunCreatedAtEpochS else {
            return nil
        }
        let start = min(first, last)
        let inclusiveEnd = max(first, last)
        // Exclusive until: include the newest run without overflowing Int64.max.
        let until = inclusiveEnd == Int64.max ? inclusiveEnd : inclusiveEnd + 1
        return (start, until)
    }

    /// The jump's own query: no grouping, no filters, no experiment, revisions
    /// rolled up, and either the item's run span or unscoped all-history.
    static func queryMatchesJump(_ query: TokenUsageQuery, request: TokenUsageFocusRequest) -> Bool {
        guard query.filters.isEmpty,
              query.groupBy.isEmpty,
              query.experiment == nil,
              query.rollUpRevisions
        else { return false }
        if let bounds = jumpBounds(from: request) {
            return query.sinceEpochS == bounds.since && query.untilEpochS == bounds.until
        }
        return query.sinceEpochS == 0
    }

    /// `matchesIntendedQuery` is true only for the report for this jump's own query
    /// (the item's run span, or all history when it has no runs), issued or
    /// already accepted for this jump — never for a leftover filtered or grouped tree.
    static func outcome(
        itemPresent: Bool,
        report: TokenUsageRowsReport?,
        matchesIntendedQuery: Bool,
        requestNamedItem: Bool = true
    ) -> TokenUsageFocusOutcome {
        guard matchesIntendedQuery, let report else { return .wait }
        if itemPresent { return .select }
        if report.listing != nil, !requestNamedItem { return .read }
        if report.truncated { return .truncated }
        return .drop
    }
}
