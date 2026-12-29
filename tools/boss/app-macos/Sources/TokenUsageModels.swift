import Foundation

/// Wire shapes for `get_token_usage_rows` / `token_usage_rows`.
///
/// Field names follow the engine's snake_case JSON via
/// `JSONDecoder.keyDecodingStrategy = .convertFromSnakeCase`. Enum raw
/// values match the wire strings (`task_kind`, `subscription_estimate`)
/// because convertFromSnakeCase does not rewrite enum payloads.
///
/// These types carry every figure the Token Usage window can show. The
/// app never adds, divides or compares two token counts; it picks a
/// field and formats it.

enum UsageDimension: String, Codable, CaseIterable, Identifiable, Hashable, Sendable {
    case product
    case project
    case taskKind = "task_kind"
    case executionKind = "execution_kind"
    case spendClass = "spend_class"
    case driver
    case model
    case effort
    case reasoning
    case taskStatus = "task_status"
    case executionStatus = "execution_status"
    case endReason = "end_reason"
    case coverage
    case host
    case experimentArm = "experiment_arm"
    case pipelineStage = "pipeline_stage"

    var id: String { rawValue }

    /// Menu title. Reasoning is the task's current setting, not a launch-tuple value.
    var pickerLabel: String {
        switch self {
        case .product: return "Product"
        case .project: return "Project"
        case .taskKind: return "Task kind"
        case .executionKind: return "Execution kind"
        case .spendClass: return "Spend class"
        case .driver: return "Driver"
        case .model: return "Model"
        case .effort: return "Effort"
        case .reasoning: return "Reasoning (current)"
        case .taskStatus: return "Task status"
        case .executionStatus: return "Execution status"
        case .endReason: return "End reason"
        case .coverage: return "Coverage"
        case .host: return "Host"
        case .experimentArm: return "Experiment arm"
        case .pipelineStage: return "Pipeline stage"
        }
    }
}

struct UsageFilter: Codable, Equatable, Hashable, Sendable {
    var dimension: UsageDimension
    var values: [String]
}

enum SpendClass: String, Codable, Hashable, Sendable {
    case implementation
    case design
    case overhead
    case unclassified

    var label: String {
        switch self {
        case .implementation: return "Implementation"
        case .design: return "Design"
        case .overhead: return "Overhead"
        case .unclassified: return "Unclassified"
        }
    }
}

enum InputConvention: String, Codable, Hashable, Sendable {
    case net
    case gross
    case unknown
}

enum RunCoverage: String, Codable, Hashable, Sendable {
    case measured
    case partial
    case unmeasured
    case zero
}

enum DriverSource: String, Codable, Hashable, Sendable {
    case launchTuple = "launch_tuple"
    case resolved
    case unknown
}

struct TokenClasses: Codable, Equatable, Hashable, Sendable {
    var input: Int64?
    var output: Int64?
    var cacheCreation: Int64?
    var cacheCreation5m: Int64?
    var cacheCreation1h: Int64?
    var cacheRead: Int64?

    // Foundation capitalizes letters following digits when converting snake case.
    // Match the converted wire keys so recorded cache durations remain present.
    private enum CodingKeys: String, CodingKey {
        case input, output, cacheCreation, cacheRead
        case cacheCreation5m = "cacheCreation5M"
        case cacheCreation1h = "cacheCreation1H"
    }
}

struct ModelUsage: Codable, Equatable, Hashable, Sendable {
    var model: String
    var tokens: TokenClasses?
}

struct UsageCaveat: Codable, Equatable, Hashable, Sendable {
    var code: String
    var detail: String?
}

/// Engine-computed call statistics over one set of runs. Every figure is
/// taken only over the runs that recorded it; a ratio is `nil` when no run
/// contributes, never zero.
struct CallStats: Codable, Equatable, Hashable, Sendable {
    var runsWithRounds: UInt32 = 0
    var rounds: Int64 = 0
    var roundsPerRun: Double?
    var tokensPerRound: Double?
    var runsWithFirstCallContext: UInt32 = 0
    var medianFirstCallContext: Double?
    var runsWithPeakContext: UInt32 = 0
    var medianPeakContext: Double?
    var maxPeakContext: Int64?
    var runsWithCompactionsRecorded: UInt32 = 0
    var runsCompacted: UInt32 = 0

    static let empty = CallStats()

    init(
        runsWithRounds: UInt32 = 0,
        rounds: Int64 = 0,
        roundsPerRun: Double? = nil,
        tokensPerRound: Double? = nil,
        runsWithFirstCallContext: UInt32 = 0,
        medianFirstCallContext: Double? = nil,
        runsWithPeakContext: UInt32 = 0,
        medianPeakContext: Double? = nil,
        maxPeakContext: Int64? = nil,
        runsWithCompactionsRecorded: UInt32 = 0,
        runsCompacted: UInt32 = 0
    ) {
        self.runsWithRounds = runsWithRounds
        self.rounds = rounds
        self.roundsPerRun = roundsPerRun
        self.tokensPerRound = tokensPerRound
        self.runsWithFirstCallContext = runsWithFirstCallContext
        self.medianFirstCallContext = medianFirstCallContext
        self.runsWithPeakContext = runsWithPeakContext
        self.medianPeakContext = medianPeakContext
        self.maxPeakContext = maxPeakContext
        self.runsWithCompactionsRecorded = runsWithCompactionsRecorded
        self.runsCompacted = runsCompacted
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        runsWithRounds = try c.decodeIfPresent(UInt32.self, forKey: .runsWithRounds) ?? 0
        rounds = try c.decodeIfPresent(Int64.self, forKey: .rounds) ?? 0
        roundsPerRun = try c.decodeIfPresent(Double.self, forKey: .roundsPerRun)
        tokensPerRound = try c.decodeIfPresent(Double.self, forKey: .tokensPerRound)
        runsWithFirstCallContext = try c.decodeIfPresent(UInt32.self, forKey: .runsWithFirstCallContext) ?? 0
        medianFirstCallContext = try c.decodeIfPresent(Double.self, forKey: .medianFirstCallContext)
        runsWithPeakContext = try c.decodeIfPresent(UInt32.self, forKey: .runsWithPeakContext) ?? 0
        medianPeakContext = try c.decodeIfPresent(Double.self, forKey: .medianPeakContext)
        maxPeakContext = try c.decodeIfPresent(Int64.self, forKey: .maxPeakContext)
        runsWithCompactionsRecorded = try c.decodeIfPresent(UInt32.self, forKey: .runsWithCompactionsRecorded) ?? 0
        runsCompacted = try c.decodeIfPresent(UInt32.self, forKey: .runsCompacted) ?? 0
    }
}

/// Per-run provider credits in a non-token unit (for example Kiro credits).
/// Main, auxiliary and delegated portions stay separate; an unrecorded portion
/// is nil (unknown, never zero).
struct RunProviderCredits: Codable, Equatable, Hashable, Sendable {
    var unit: String
    var main: Double?
    var auxiliary: Double?
    var delegated: Double?
    var basis: String?
}

/// A USD figure derived from provider credits at a configured per-credit
/// rate (for example Kiro credits at the published overage price). Derived,
/// labelled view only: credits stay the stored unit and this is not billing
/// truth or token list pricing.
struct CreditUsdDerivation: Codable, Equatable, Hashable, Sendable {
    var unit: String
    var credits: Double
    var usdPerCredit: Double
    var usd: Double

    /// Human-readable label, e.g. `≈ $0.16 (4 credits at $0.04/credit)`.
    var label: String {
        let amount = (usd > 0 && usd < 0.01)
            ? String(format: "$%.4f", usd)
            : String(format: "$%.2f", usd)
        return "≈ \(amount) (\(Self.compact(credits)) credits at $\(Self.compact(usdPerCredit))/credit)"
    }

    private static func compact(_ value: Double) -> String {
        guard value.isFinite else { return "unknown" }
        if value == 0 { return "0" }
        var formatted = String(format: "%.6f", value)
        while formatted.hasSuffix("0") { formatted.removeLast() }
        if formatted.hasSuffix(".") { formatted.removeLast() }
        return formatted.isEmpty || formatted == "-0" ? "0" : formatted
    }
}

/// Credit-only aggregate in one provider unit across a set of runs.
/// Portions are never combined with each other, with tokens, or with dollars.
struct ProviderCreditTotals: Codable, Equatable, Hashable, Sendable {
    var unit: String
    var runsWithCredits: UInt32
    var main: Double?
    var runsWithMain: UInt32
    var auxiliary: Double?
    var runsWithAuxiliary: UInt32
    var delegated: Double?
    var runsWithDelegated: UInt32

    init(
        unit: String,
        runsWithCredits: UInt32,
        main: Double? = nil,
        runsWithMain: UInt32 = 0,
        auxiliary: Double? = nil,
        runsWithAuxiliary: UInt32 = 0,
        delegated: Double? = nil,
        runsWithDelegated: UInt32 = 0
    ) {
        self.unit = unit
        self.runsWithCredits = runsWithCredits
        self.main = main
        self.runsWithMain = runsWithMain
        self.auxiliary = auxiliary
        self.runsWithAuxiliary = runsWithAuxiliary
        self.delegated = delegated
        self.runsWithDelegated = runsWithDelegated
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        unit = try c.decode(String.self, forKey: .unit)
        runsWithCredits = try c.decode(UInt32.self, forKey: .runsWithCredits)
        main = try c.decodeIfPresent(Double.self, forKey: .main)
        runsWithMain = try c.decodeIfPresent(UInt32.self, forKey: .runsWithMain) ?? 0
        auxiliary = try c.decodeIfPresent(Double.self, forKey: .auxiliary)
        runsWithAuxiliary = try c.decodeIfPresent(UInt32.self, forKey: .runsWithAuxiliary) ?? 0
        delegated = try c.decodeIfPresent(Double.self, forKey: .delegated)
        runsWithDelegated = try c.decodeIfPresent(UInt32.self, forKey: .runsWithDelegated) ?? 0
    }

    var mainPartial: Bool { runsWithMain > 0 && runsWithMain < runsWithCredits }
    var auxiliaryPartial: Bool { runsWithAuxiliary > 0 && runsWithAuxiliary < runsWithCredits }
    var delegatedPartial: Bool { runsWithDelegated > 0 && runsWithDelegated < runsWithCredits }
}

/// How many runs folded into a measurement were left unpriced under a named
/// cause (`subscription_unpriced`, `credit_billed_unpriced`).
struct UnpricedCauseCount: Codable, Equatable, Hashable, Sendable {
    var cause: String
    var runs: UInt32
}

struct CostMeasurement: Codable, Equatable, Hashable, Sendable {
    var usageUnavailable: [String]
    var tokensPartial: Bool
    var containsGross: Bool
    var agentActiveMs: Int64?
    var runsWithActiveTime: UInt32?
    var cacheCreationTokens: Int64?
    var cacheReadTokens: Int64?
    var estimatedUsdPartial: Bool
    var inputTokens: Int64?
    var outputTokens: Int64?
    var runsMeasured: UInt32
    var runsTotal: UInt32
    var runsUnmeasured: UInt32
    var runsZero: UInt32
    var totalTokens: Int64
    var estimatedUsd: Double?
    var subscriptionEstimatedUsd: Double?
    /// Credit-billed runs left out of every token total (never counted as zero).
    /// Included in `runsTotal` (`runsTotal == runsMeasured + runsUnmeasured + runsExcludedCreditBilled`).
    var runsExcludedCreditBilled: UInt32
    /// Credit-only totals grouped by unit; never mixed with tokens.
    var providerCredits: [ProviderCreditTotals]
    /// Portion of `estimatedUsd` derived from provider credits at a configured
    /// per-credit rate. Derived view only.
    var creditDerivedUsd: [CreditUsdDerivation] = []
    /// Named unpriced causes when a USD estimate was requested.
    var unpricedCauses: [UnpricedCauseCount]
    /// Tokens the USD estimate leaves out for lack of a price; nil when no
    /// estimate was requested.
    var unpricedTokens: Int64? = nil

    /// Share of this measurement's tokens the USD estimate leaves out, 0...1.
    var unpricedTokenShare: Double? {
        guard let unpricedTokens, totalTokens > 0 else { return nil }
        return Double(unpricedTokens) / Double(totalTokens)
    }

    var hasCredits: Bool {
        runsExcludedCreditBilled > 0 || !providerCredits.isEmpty
    }

    /// Runs eligible for token coverage (`runsTotal` minus credit-billed runs
    /// that are intentionally excluded from token totals).
    var tokenApplicableRuns: UInt32 {
        runsTotal >= runsExcludedCreditBilled
            ? runsTotal - runsExcludedCreditBilled
            : runsMeasured + runsUnmeasured
    }

    init(
        usageUnavailable: [String],
        tokensPartial: Bool,
        containsGross: Bool = false,
        agentActiveMs: Int64?,
        runsWithActiveTime: UInt32? = nil,
        cacheCreationTokens: Int64?,
        cacheReadTokens: Int64?,
        estimatedUsdPartial: Bool,
        inputTokens: Int64?,
        outputTokens: Int64?,
        runsMeasured: UInt32,
        runsTotal: UInt32,
        runsUnmeasured: UInt32,
        runsZero: UInt32,
        totalTokens: Int64,
        subscriptionEstimatedUsd: Double? = nil,
        estimatedUsd: Double?,
        runsExcludedCreditBilled: UInt32 = 0,
        providerCredits: [ProviderCreditTotals] = [],
        creditDerivedUsd: [CreditUsdDerivation] = [],
        unpricedCauses: [UnpricedCauseCount] = []
    ) {
        self.usageUnavailable = usageUnavailable
        self.tokensPartial = tokensPartial
        self.containsGross = containsGross
        self.agentActiveMs = agentActiveMs
        self.runsWithActiveTime = runsWithActiveTime
        self.cacheCreationTokens = cacheCreationTokens
        self.cacheReadTokens = cacheReadTokens
        self.estimatedUsdPartial = estimatedUsdPartial
        self.inputTokens = inputTokens
        self.outputTokens = outputTokens
        self.runsMeasured = runsMeasured
        self.runsTotal = runsTotal
        self.runsUnmeasured = runsUnmeasured
        self.runsZero = runsZero
        self.totalTokens = totalTokens
        self.estimatedUsd = estimatedUsd
        self.subscriptionEstimatedUsd = subscriptionEstimatedUsd
        self.runsExcludedCreditBilled = runsExcludedCreditBilled
        self.providerCredits = providerCredits
        self.creditDerivedUsd = creditDerivedUsd
        self.unpricedCauses = unpricedCauses
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        usageUnavailable = try c.decodeIfPresent([String].self, forKey: .usageUnavailable) ?? []
        tokensPartial = try c.decodeIfPresent(Bool.self, forKey: .tokensPartial) ?? false
        containsGross = try c.decodeIfPresent(Bool.self, forKey: .containsGross) ?? false
        agentActiveMs = try c.decodeIfPresent(Int64.self, forKey: .agentActiveMs)
        runsWithActiveTime = try c.decodeIfPresent(UInt32.self, forKey: .runsWithActiveTime)
        cacheCreationTokens = try c.decodeIfPresent(Int64.self, forKey: .cacheCreationTokens)
        cacheReadTokens = try c.decodeIfPresent(Int64.self, forKey: .cacheReadTokens)
        estimatedUsdPartial = try c.decodeIfPresent(Bool.self, forKey: .estimatedUsdPartial) ?? false
        inputTokens = try c.decodeIfPresent(Int64.self, forKey: .inputTokens)
        outputTokens = try c.decodeIfPresent(Int64.self, forKey: .outputTokens)
        runsMeasured = try c.decode(UInt32.self, forKey: .runsMeasured)
        runsTotal = try c.decode(UInt32.self, forKey: .runsTotal)
        runsUnmeasured = try c.decode(UInt32.self, forKey: .runsUnmeasured)
        runsZero = try c.decode(UInt32.self, forKey: .runsZero)
        totalTokens = try c.decode(Int64.self, forKey: .totalTokens)
        estimatedUsd = try c.decodeIfPresent(Double.self, forKey: .estimatedUsd)
        subscriptionEstimatedUsd = try c.decodeIfPresent(Double.self, forKey: .subscriptionEstimatedUsd)
        runsExcludedCreditBilled = try c.decodeIfPresent(UInt32.self, forKey: .runsExcludedCreditBilled) ?? 0
        providerCredits = try c.decodeIfPresent([ProviderCreditTotals].self, forKey: .providerCredits) ?? []
        creditDerivedUsd = try c.decodeIfPresent([CreditUsdDerivation].self, forKey: .creditDerivedUsd) ?? []
        unpricedCauses = try c.decodeIfPresent([UnpricedCauseCount].self, forKey: .unpricedCauses) ?? []
        unpricedTokens = try c.decodeIfPresent(Int64.self, forKey: .unpricedTokens)
    }

    static let empty = CostMeasurement(
        usageUnavailable: [],
        tokensPartial: false,
        agentActiveMs: nil,
        runsWithActiveTime: 0,
        cacheCreationTokens: nil,
        cacheReadTokens: nil,
        estimatedUsdPartial: false,
        inputTokens: nil,
        outputTokens: nil,
        runsMeasured: 0,
        runsTotal: 0,
        runsUnmeasured: 0,
        runsZero: 0,
        totalTokens: 0,
        estimatedUsd: nil
    )
}

struct CostBucket: Codable, Equatable, Hashable, Sendable {
    var label: String
    var measurement: CostMeasurement
}

struct RunUsageRow: Codable, Equatable, Hashable, Sendable, Identifiable {
    var runId: String
    var coverage: RunCoverage
    var createdAtEpochS: Int64
    var hostId: String
    var inputConvention: InputConvention
    var status: String
    var caveats: [UsageCaveat]
    var models: [ModelUsage]
    var tokens: TokenClasses?
    var agentActiveMs: Int64?
    var finishedAtEpochS: Int64?
    var modelObserved: String?
    var rounds: Int64?
    var startedAtEpochS: Int64?
    var totalTokens: Int64?
    var usageUnavailable: String?
    var estimatedUsd: Double?
    var unpriceableCause: String?
    var firstCallContextTokens: Int64? = nil
    var firstCallCacheWriteTokens: Int64? = nil
    /// Largest prompt any call sent; nil when not every call's size is known.
    var peakContextTokens: Int64? = nil
    /// Context compactions recorded; nil is "not recorded", never zero.
    var compactions: Int64? = nil
    /// Captured tool classes; nil means this run has no capture.
    var toolCalls: RunToolCalls? = nil
    /// Coordinator slices: inbound-message turns, or resolved questions on
    /// the background coordinator.
    var inboundTurns: Int64? = nil
    /// Provider credits for this run, in their own unit. Absent when the run
    /// recorded none; never mixed with token classes.
    var providerCredits: RunProviderCredits? = nil
    /// USD derived from this run's recorded credits at the configured rate.
    /// Derived view only, never billing truth.
    var creditDerivedUsd: CreditUsdDerivation? = nil

    var id: String { runId }

    /// Whether the engine classified this run as credit-billed (left out of
    /// token totals rather than scored as zero tokens).
    var isCreditBilled: Bool {
        caveats.contains { $0.code == "credit_billed" }
    }
}

/// One coordinator session's context shape on one local calendar day.
struct CoordinatorDayUsage: Codable, Equatable, Hashable, Sendable, Identifiable {
    var dayStartEpochS: Int64
    var peakContextTokens: Int64?
    var compactions: Int64?
    var inboundTurns: Int64?
    /// Coordinator experiment arms in force, as the `experiment_arm`
    /// dimension encodes them; nil when captured before arms were recorded.
    var experimentArms: String? = nil

    var id: Int64 { dayStartEpochS }
}

/// Engine-computed context shape over a set of coordinator slices.
struct CoordinatorContextSummary: Codable, Equatable, Hashable, Sendable {
    var peakContextTokens: Int64?
    var compactions: Int64?
    var inboundTurns: Int64?
    var sessions: UInt32 = 0
}

struct ExecutionUsageNode: Codable, Equatable, Hashable, Sendable, Identifiable {
    var executionId: String
    var workItemId: String
    var createdAtEpochS: Int64
    var driverSource: DriverSource
    var kind: String
    var measurement: CostMeasurement
    var spendClass: SpendClass
    var status: String
    var runs: [RunUsageRow]
    var driver: String?
    var effortLaunched: String?
    var finishedAtEpochS: Int64?
    var hostId: String?
    var modelLaunched: String?
    var prUrl: String?
    var startedAtEpochS: Int64?
    /// Engine-supplied name for a non-worker execution (a coordinator session).
    var displayLabel: String? = nil
    var toolCalls: ToolCallStats? = nil
    var calls: CallStats? = nil
    var experimentArms: String? = nil
    /// A coordinator session's per-day context shape; absent for other executions.
    var coordinatorDays: [CoordinatorDayUsage]? = nil
    /// A coordinator session's rolled-up context shape; absent for other executions.
    var coordinatorContext: CoordinatorContextSummary? = nil

    var id: String { executionId }
}

struct TaskUsageNode: Codable, Equatable, Hashable, Sendable, Identifiable {
    var taskId: String
    var chainRootId: String
    var direct: CostMeasurement
    var isChainRoot: Bool
    var kind: String
    var name: String
    var productId: String
    var runsOutsideWindow: UInt32
    var status: String
    var bySpendClass: [CostBucket]
    var executions: [ExecutionUsageNode]
    var revisions: [TaskUsageNode]
    var completedAtEpochS: Int64?
    var effortCurrent: String?
    var inclusive: CostMeasurement?
    var prUrl: String?
    var projectId: String?
    var reasoningCurrent: String?
    var shortId: Int64?
    var toolCalls: ToolCallStats? = nil
    var calls: CallStats? = nil
    /// Stands in for `executions` on a paged reply's unfetched rows.
    var detail: UsageRowDigest? = nil

    var id: String { taskId }
}

struct UsageGroupKey: Codable, Equatable, Hashable, Sendable {
    var dimension: UsageDimension
    var value: String
    var label: String
}

struct UsageGroup: Codable, Equatable, Hashable, Sendable {
    var key: [UsageGroupKey]
    var measurement: CostMeasurement
    var subgroups: [UsageGroup]
    var tasks: [TaskUsageNode]
    var taskless: [ExecutionUsageNode]
    var coordinatorMeasurement: CostMeasurement? = nil
    var toolCalls: ToolCallStats? = nil
    var calls: CallStats = .empty
    var coordinatorContext: CoordinatorContextSummary? = nil
    var bgCoordinatorMeasurement: CostMeasurement? = nil
    var bgCoordinatorContext: CoordinatorContextSummary? = nil
    /// Set on a paged reply, whose `tasks` and `taskless` are left out.
    var listing: UsageListing? = nil
}

struct UsageDimensionValue: Codable, Equatable, Hashable, Sendable, Identifiable {
    var value: String
    var label: String
    var runs: UInt32

    var id: String { value }
}

struct UsageDimensionValues: Codable, Equatable, Hashable, Sendable, Identifiable {
    var dimension: UsageDimension
    var values: [UsageDimensionValue]

    var id: String { dimension.rawValue }
}

struct UsageCaveatCount: Codable, Equatable, Hashable, Sendable {
    var code: String
    var runs: UInt32
}

struct UsageNote: Codable, Equatable, Hashable, Sendable {
    var code: String
    var detail: String
}

/// Counts of runs and distinct launch families in one recorded arm.
struct UsageExperimentArm: Codable, Equatable, Hashable, Sendable, Identifiable {
    var arm: String
    var runs: UInt32
    var families: UInt32

    var id: String { arm }
}

/// Experiment observed in the requested window, before filters and the row cap.
struct UsageObservedExperiment: Codable, Equatable, Hashable, Sendable, Identifiable {
    var experiment: String
    var arms: [UsageExperimentArm]

    var id: String { experiment }
}

struct UsageCoverage: Codable, Equatable, Hashable, Sendable {
    var runsComplete: UInt32
    var runsPartial: UInt32
    var runsTotal: UInt32
    var runsUnmeasured: UInt32
    var runsZero: UInt32
    var byCaveat: [UsageCaveatCount]
    var notes: [UsageNote]
    var runsPriceable: UInt32?
    /// Credit-billed runs left out of the token coverage breakdown rather than
    /// counted as zero tokens. Omitted on the wire when zero.
    var runsExcludedCreditBilled: UInt32
    /// Priced share and token-class coverage per driver. Empty from an engine
    /// that does not compute it.
    var byDriver: [DriverUsageCoverage]

    init(
        runsComplete: UInt32,
        runsPartial: UInt32,
        runsTotal: UInt32,
        runsUnmeasured: UInt32,
        runsZero: UInt32,
        byCaveat: [UsageCaveatCount],
        notes: [UsageNote],
        runsPriceable: UInt32?,
        runsExcludedCreditBilled: UInt32 = 0,
        byDriver: [DriverUsageCoverage] = []
    ) {
        self.runsComplete = runsComplete
        self.runsPartial = runsPartial
        self.runsTotal = runsTotal
        self.runsUnmeasured = runsUnmeasured
        self.runsZero = runsZero
        self.byCaveat = byCaveat
        self.notes = notes
        self.runsPriceable = runsPriceable
        self.runsExcludedCreditBilled = runsExcludedCreditBilled
        self.byDriver = byDriver
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        runsComplete = try c.decode(UInt32.self, forKey: .runsComplete)
        runsPartial = try c.decode(UInt32.self, forKey: .runsPartial)
        runsTotal = try c.decode(UInt32.self, forKey: .runsTotal)
        runsUnmeasured = try c.decode(UInt32.self, forKey: .runsUnmeasured)
        runsZero = try c.decode(UInt32.self, forKey: .runsZero)
        byCaveat = try c.decodeIfPresent([UsageCaveatCount].self, forKey: .byCaveat) ?? []
        notes = try c.decodeIfPresent([UsageNote].self, forKey: .notes) ?? []
        runsPriceable = try c.decodeIfPresent(UInt32.self, forKey: .runsPriceable)
        runsExcludedCreditBilled = try c.decodeIfPresent(UInt32.self, forKey: .runsExcludedCreditBilled) ?? 0
        byDriver = try c.decodeIfPresent([DriverUsageCoverage].self, forKey: .byDriver) ?? []
    }
}

struct TokenUsageRowsReport: Codable, Equatable, Hashable, Sendable {
    var captureStartEpochS: Int64
    var coverage: UsageCoverage
    var generatedAtEpochS: Int64
    var overall: CostMeasurement
    var runCap: UInt32
    var sinceEpochS: Int64
    var spansCaptureBoundary: Bool
    var truncated: Bool
    var untilEpochS: Int64
    var dimensionValues: [UsageDimensionValues]
    var groupBy: [UsageDimension]
    var groups: [UsageGroup]
    var pricingGaps: [String]
    var taskless: [ExecutionUsageNode]
    var tasks: [TaskUsageNode]
    var coordinatorMeasurement: CostMeasurement? = nil
    var observedExperiments: [UsageObservedExperiment] = []
    var overallToolCalls: ToolCallStats? = nil
    var overallCalls: CallStats = .empty
    var coordinatorContext: CoordinatorContextSummary? = nil
    var bgCoordinatorMeasurement: CostMeasurement? = nil
    var bgCoordinatorContext: CoordinatorContextSummary? = nil
    /// Execution-duration statistics for the same request window. Absent on
    /// reports from engines that do not compute duration.
    var duration: ExecutionDurationReport? = nil
    /// Set on a paged overview; absent when the engine sent every row.
    var listing: UsageListing? = nil
    /// Set on a reply that is one page of rows, whose lists are empty.
    var page: UsagePage? = nil

    static func parse(_ value: Any) -> TokenUsageRowsReport? {
        guard JSONSerialization.isValidJSONObject(value),
              let data = try? JSONSerialization.data(withJSONObject: value)
        else { return nil }
        return parse(data: data)
    }

    static func parse(data: Data) -> TokenUsageRowsReport? {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try? decoder.decode(TokenUsageRowsReport.self, from: data)
    }
}

/// Toolbar query the window sends. Changing any field is one round trip.
struct TokenUsageQuery: Equatable, Sendable {
    var sinceEpochS: Int64
    var untilEpochS: Int64
    var filters: [UsageFilter]
    var groupBy: [UsageDimension]
    var rollUpRevisions: Bool
    var estimateUsd: Bool
    var experiment: String? = nil
    /// Ask for part of the rows; nil asks for all of them.
    var page: UsagePageRequest? = nil
}

/// Request/reply bookkeeping shared by the rows and series requests: one
/// in-flight request id, a generation counter for timeouts, and an expected
/// id that rejects any late or untagged reply.
struct UsageRequestState<Report: Equatable & Sendable>: Equatable, Sendable {
    var report: Report?
    var error: String?
    var loading: Bool = false
    var receivedAt: Date?
    /// Request id of the currently in-flight request; cleared on reply, error,
    /// timeout, or disconnect.
    var pendingRequestId: String?
    /// Request id of the latest issued request, kept independent of settlement
    /// so late replies from superseded requests are always rejected.
    var expectedRequestId: String?
    var generation: UInt64 = 0
    /// Rows fetched beyond the overview. Used by the rows request only.
    var paging = TokenUsagePaging()
    /// Counts the engine's "stored usage changed" notices.
    var invalidations: UInt64 = 0
    /// Counts requests that could not be sent, errored, or timed out.
    var failures: UInt64 = 0
    /// Set by a failed request until one succeeds.
    var lastReadFailed = false

    /// Start a new usage request. Returns the generation token to watch for
    /// timeout, or `nil` if the request could not be sent.
    @discardableResult
    mutating func beginRequest(requestId: String?, clearingReport: Bool = false) -> UInt64? {
        if clearingReport { report = nil }
        generation += 1
        error = nil
        guard let requestId, !requestId.isEmpty else {
            loading = false
            pendingRequestId = nil
            expectedRequestId = nil
            error = "Could not send token usage request."
            noteFailure()
            return nil
        }
        loading = true
        pendingRequestId = requestId
        expectedRequestId = requestId
        return generation
    }

    /// Supersede any in-flight request before a debounced query is sent so
    /// replies for the previous toolbar state cannot overwrite the window.
    mutating func invalidatePending(clearingReport: Bool = false) {
        if clearingReport { report = nil }
        generation += 1
        pendingRequestId = nil
        expectedRequestId = nil
    }

    /// Accept a reply only when it matches the latest expected in-flight
    /// request id. Missing or mismatched ids are rejected.
    @discardableResult
    mutating func receive(_ report: Report, requestId: String?, now: Date = Date()) -> Bool {
        guard let requestId,
              let expected = expectedRequestId,
              requestId == expected,
              pendingRequestId == expected
        else {
            return false
        }
        self.report = report
        loading = false
        error = nil
        lastReadFailed = false
        receivedAt = now
        pendingRequestId = nil
        return true
    }

    /// Claim an error only when its request id matches the in-flight usage
    /// request. Untagged errors (`requestId == nil`) are never claimed here.
    @discardableResult
    mutating func receiveError(message: String, requestId: String?) -> Bool {
        guard let requestId, let pending = pendingRequestId, requestId == pending else {
            return false
        }
        loading = false
        error = message
        pendingRequestId = nil
        noteFailure()
        return true
    }

    @discardableResult
    mutating func failOnTimeout(generation: UInt64) -> Bool {
        guard self.generation == generation, pendingRequestId != nil else {
            return false
        }
        loading = false
        error = "The engine did not answer in time."
        pendingRequestId = nil
        noteFailure()
        return true
    }

    private mutating func noteFailure() {
        failures &+= 1
        lastReadFailed = true
    }

    @discardableResult
    mutating func failOnDisconnect() -> Bool {
        paging.disconnected()
        guard pendingRequestId != nil || loading else { return false }
        loading = false
        error = "Connection lost while loading token usage."
        pendingRequestId = nil
        return true
    }
}

typealias TokenUsageSessionState = UsageRequestState<TokenUsageRowsReport>

extension UsageRequestState where Report == TokenUsageRowsReport {
    /// A page of rows is matched against the page requests and leaves the
    /// report as it is; anything else is the report itself.
    @discardableResult
    mutating func receiveRows(_ report: TokenUsageRowsReport, requestId: String?, now: Date = Date()) -> Bool {
        if let page = report.page {
            return paging.receive(page, requestId: requestId)
        }
        guard receive(report, requestId: requestId, now: now) else { return false }
        paging.overviewAccepted(paged: report.listing != nil, snapshot: report.listing?.snapshot)
        return true
    }
}

/// Skip only unknown dimension names. A malformed entry for a known dimension
/// still fails decoding, so forward compatibility cannot hide corrupt figures.
private struct KnownUsageDimensionEntry<Value: Decodable>: Decodable {
    var value: Value?
    private enum CodingKeys: String, CodingKey { case dimension }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        let name = try container.decode(String.self, forKey: .dimension)
        value = UsageDimension(rawValue: name) == nil ? nil : try Value(from: decoder)
    }
}

extension TokenUsageRowsReport {
    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        captureStartEpochS = try c.decode(Int64.self, forKey: .captureStartEpochS)
        coverage = try c.decode(UsageCoverage.self, forKey: .coverage)
        generatedAtEpochS = try c.decode(Int64.self, forKey: .generatedAtEpochS)
        overall = try c.decode(CostMeasurement.self, forKey: .overall)
        runCap = try c.decode(UInt32.self, forKey: .runCap)
        sinceEpochS = try c.decode(Int64.self, forKey: .sinceEpochS)
        spansCaptureBoundary = try c.decode(Bool.self, forKey: .spansCaptureBoundary)
        truncated = try c.decode(Bool.self, forKey: .truncated)
        untilEpochS = try c.decode(Int64.self, forKey: .untilEpochS)
        dimensionValues = try c.decode([KnownUsageDimensionEntry<UsageDimensionValues>].self, forKey: .dimensionValues).compactMap(\.value)
        groupBy = try c.decode([String].self, forKey: .groupBy).compactMap(UsageDimension.init(rawValue:))
        groups = try c.decode([UsageGroup].self, forKey: .groups)
        pricingGaps = try c.decode([String].self, forKey: .pricingGaps)
        taskless = try c.decode([ExecutionUsageNode].self, forKey: .taskless)
        tasks = try c.decode([TaskUsageNode].self, forKey: .tasks)
        observedExperiments = try c.decodeIfPresent([UsageObservedExperiment].self, forKey: .observedExperiments) ?? []
        overallToolCalls = try c.decodeIfPresent(ToolCallStats.self, forKey: .overallToolCalls)
        overallCalls = try c.decodeIfPresent(CallStats.self, forKey: .overallCalls) ?? .empty
        duration = try c.decodeIfPresent(ExecutionDurationReport.self, forKey: .duration)
        coordinatorMeasurement = try c.decodeIfPresent(CostMeasurement.self, forKey: .coordinatorMeasurement)
        coordinatorContext = try c.decodeIfPresent(CoordinatorContextSummary.self, forKey: .coordinatorContext)
        bgCoordinatorMeasurement = try c.decodeIfPresent(CostMeasurement.self, forKey: .bgCoordinatorMeasurement)
        bgCoordinatorContext = try c.decodeIfPresent(CoordinatorContextSummary.self, forKey: .bgCoordinatorContext)
        listing = try c.decodeIfPresent(UsageListing.self, forKey: .listing)
        page = try c.decodeIfPresent(UsagePage.self, forKey: .page)
    }
}

extension UsageGroup {
    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        key = try c.decode([KnownUsageDimensionEntry<UsageGroupKey>].self, forKey: .key).compactMap(\.value)
        measurement = try c.decode(CostMeasurement.self, forKey: .measurement)
        subgroups = try c.decode([UsageGroup].self, forKey: .subgroups)
        tasks = try c.decode([TaskUsageNode].self, forKey: .tasks)
        taskless = try c.decode([ExecutionUsageNode].self, forKey: .taskless)
        toolCalls = try c.decodeIfPresent(ToolCallStats.self, forKey: .toolCalls)
        calls = try c.decodeIfPresent(CallStats.self, forKey: .calls) ?? .empty
        coordinatorMeasurement = try c.decodeIfPresent(CostMeasurement.self, forKey: .coordinatorMeasurement)
        coordinatorContext = try c.decodeIfPresent(CoordinatorContextSummary.self, forKey: .coordinatorContext)
        bgCoordinatorMeasurement = try c.decodeIfPresent(CostMeasurement.self, forKey: .bgCoordinatorMeasurement)
        bgCoordinatorContext = try c.decodeIfPresent(CoordinatorContextSummary.self, forKey: .bgCoordinatorContext)
        listing = try c.decodeIfPresent(UsageListing.self, forKey: .listing)
    }
}
