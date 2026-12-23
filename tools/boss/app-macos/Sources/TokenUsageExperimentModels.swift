import Foundation

/// Wire shapes for `get_experiment_outcomes` / `experiment_outcomes_report`
/// and `get_sol_comparison_report` / `sol_comparison_report`.
///
/// Every ratio, median, and delta is computed by the engine. The app only
/// selects and formats fields; an absent figure stays unknown and is never
/// rendered as zero.

struct ExperimentListEntry: Codable, Equatable, Hashable, Sendable, Identifiable {
    var key: String
    var description: String = ""
    /// `off`, `waiting`, `held`, `split`, or `all`.
    var state: String
    var lane: String?
    var splits: Bool
    var requires: [String] = []
    var waitingOn: [String] = []
    var heldBy: String?
    var applicableDrivers: [String] = []
    var primaryStage: String? = nil
    var runPredicateLabel: String? = nil

    var id: String { key }

    init(
        key: String,
        state: String,
        lane: String? = nil,
        splits: Bool = true,
        requires: [String] = [],
        waitingOn: [String] = [],
        heldBy: String? = nil,
        applicableDrivers: [String] = [],
        primaryStage: String? = nil,
        runPredicateLabel: String? = nil
    ) {
        self.key = key
        self.state = state
        self.lane = lane
        self.splits = splits
        self.requires = requires
        self.waitingOn = waitingOn
        self.heldBy = heldBy
        self.applicableDrivers = applicableDrivers
        self.primaryStage = primaryStage
        self.runPredicateLabel = runPredicateLabel
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        key = try c.decode(String.self, forKey: .key)
        description = try c.decodeIfPresent(String.self, forKey: .description) ?? ""
        state = try c.decode(String.self, forKey: .state)
        lane = try c.decodeIfPresent(String.self, forKey: .lane)
        splits = try c.decode(Bool.self, forKey: .splits)
        requires = try c.decodeIfPresent([String].self, forKey: .requires) ?? []
        waitingOn = try c.decodeIfPresent([String].self, forKey: .waitingOn) ?? []
        heldBy = try c.decodeIfPresent(String.self, forKey: .heldBy)
        applicableDrivers = try c.decodeIfPresent([String].self, forKey: .applicableDrivers) ?? []
        primaryStage = try c.decodeIfPresent(String.self, forKey: .primaryStage)
        runPredicateLabel = try c.decodeIfPresent(String.self, forKey: .runPredicateLabel)
    }

    /// Decode one engine `feature_flags_list` experiment row from a
    /// `JSONSerialization` dictionary.
    static func parse(_ value: Any) -> ExperimentListEntry? {
        guard JSONSerialization.isValidJSONObject(value),
              let data = try? JSONSerialization.data(withJSONObject: value)
        else { return nil }
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try? decoder.decode(ExperimentListEntry.self, from: data)
    }
}

struct AffectedStageRunStats: Codable, Equatable, Hashable, Sendable {
    var stage: String
    var predicateLabel: String?
    var runs: UInt64
    var runsMeasured: UInt64
    var runsUnmeasured: UInt64
    var meanTokensPerRun: Double?
    var medianTokensPerRun: Double?
    var runsPerQualifyingFamily: Double?
    var runsUnpriced: UInt64 = 0
    var runsPriced: UInt64 = 0
    var meanEstimatedUsdPerRun: Double?
    var medianEstimatedUsdPerRun: Double?

    init(
        stage: String,
        predicateLabel: String? = nil,
        runs: UInt64 = 0,
        runsMeasured: UInt64 = 0,
        runsUnmeasured: UInt64 = 0,
        meanTokensPerRun: Double? = nil,
        medianTokensPerRun: Double? = nil,
        runsPerQualifyingFamily: Double? = nil,
        runsUnpriced: UInt64 = 0,
        runsPriced: UInt64 = 0,
        meanEstimatedUsdPerRun: Double? = nil,
        medianEstimatedUsdPerRun: Double? = nil
    ) {
        self.stage = stage
        self.predicateLabel = predicateLabel
        self.runs = runs
        self.runsMeasured = runsMeasured
        self.runsUnmeasured = runsUnmeasured
        self.meanTokensPerRun = meanTokensPerRun
        self.medianTokensPerRun = medianTokensPerRun
        self.runsPerQualifyingFamily = runsPerQualifyingFamily
        self.runsUnpriced = runsUnpriced
        self.runsPriced = runsPriced
        self.meanEstimatedUsdPerRun = meanEstimatedUsdPerRun
        self.medianEstimatedUsdPerRun = medianEstimatedUsdPerRun
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        stage = try c.decode(String.self, forKey: .stage)
        predicateLabel = try c.decodeIfPresent(String.self, forKey: .predicateLabel)
        runs = try c.decodeIfPresent(UInt64.self, forKey: .runs) ?? 0
        runsMeasured = try c.decodeIfPresent(UInt64.self, forKey: .runsMeasured) ?? 0
        runsUnmeasured = try c.decodeIfPresent(UInt64.self, forKey: .runsUnmeasured) ?? 0
        meanTokensPerRun = try c.decodeIfPresent(Double.self, forKey: .meanTokensPerRun)
        medianTokensPerRun = try c.decodeIfPresent(Double.self, forKey: .medianTokensPerRun)
        runsPerQualifyingFamily = try c.decodeIfPresent(Double.self, forKey: .runsPerQualifyingFamily)
        runsUnpriced = try c.decodeIfPresent(UInt64.self, forKey: .runsUnpriced) ?? 0
        runsPriced = try c.decodeIfPresent(UInt64.self, forKey: .runsPriced) ?? 0
        meanEstimatedUsdPerRun = try c.decodeIfPresent(Double.self, forKey: .meanEstimatedUsdPerRun)
        medianEstimatedUsdPerRun = try c.decodeIfPresent(Double.self, forKey: .medianEstimatedUsdPerRun)
    }
}

struct AffectedStageRunDeltas: Codable, Equatable, Hashable, Sendable {
    var meanTokensPerRun: Double?
    var medianTokensPerRun: Double?
    var runsPerQualifyingFamily: Double?
    var meanEstimatedUsdPerRun: Double?
    var medianEstimatedUsdPerRun: Double?
    var estimatedUsdNotComparableReason: String? = nil

    init(
        meanTokensPerRun: Double? = nil,
        medianTokensPerRun: Double? = nil,
        runsPerQualifyingFamily: Double? = nil,
        meanEstimatedUsdPerRun: Double? = nil,
        medianEstimatedUsdPerRun: Double? = nil,
        estimatedUsdNotComparableReason: String? = nil
    ) {
        self.meanTokensPerRun = meanTokensPerRun
        self.medianTokensPerRun = medianTokensPerRun
        self.runsPerQualifyingFamily = runsPerQualifyingFamily
        self.meanEstimatedUsdPerRun = meanEstimatedUsdPerRun
        self.medianEstimatedUsdPerRun = medianEstimatedUsdPerRun
        self.estimatedUsdNotComparableReason = estimatedUsdNotComparableReason
    }
}

struct StageTokens: Codable, Equatable, Hashable, Sendable {
    var stage: String
    var totalTokens: UInt64?
    var meanTokensPerMergedFamily: Double?
    var medianTokensPerMergedFamily: Double?
    var meanEstimatedUsdPerMergedFamily: Double? = nil
    var medianEstimatedUsdPerMergedFamily: Double? = nil
}

struct FamilyOutcomeMetrics: Codable, Equatable, Hashable, Sendable {
    var families: UInt64 = 0
    var enrolledFamilies: UInt64? = nil
    var qualifyingFamilies: UInt64? = nil
    var affectedStageRuns: AffectedStageRunStats? = nil
    var mergedFamilies: UInt64 = 0
    var mergeRate: Double?
    var ciObservedFamilies: UInt64 = 0
    var firstAttemptCiPasses: UInt64 = 0
    var ciFixLoops: UInt64 = 0
    var revisionsBeforeMerge: UInt64 = 0
    var revisions: UInt64 = 0
    var reviewBatches: UInt64 = 0
    var reviewFindings: UInt64 = 0
    var postMergeFollowups: UInt64 = 0
    var mergedCost: CostMeasurement = .empty
    var firstAttemptCiPassRate: Double?
    var ciFixLoopsPerFamily: Double?
    var medianCiFixLoopsPerFamily: Double?
    var medianTimeToMergeSecs: Double?
    var revisionsPerFamily: Double?
    var revisionsPerMergedPr: Double?
    var reviewBatchesPerPr: Double?
    var reviewFindingsPerPr: Double?
    var postMergeFollowupsPerMergedPr: Double?
    var tokensPerMergedFamily: Double?
    /// Median and trimmed mean over the same families as the mean; one runaway
    /// family moves the mean but not these.
    var medianTokensPerMergedFamily: Double?
    var stageTokens: [StageTokens] = []
    var trimmedMeanTokensPerMergedFamily: Double?
    var mergedFamiliesTokensUnmeasured: UInt64 = 0
    var outputTokensPerMergedFamily: Double?
    var mergedFamiliesOutputTokensUnmeasured: UInt64 = 0
    var cacheReadTokensPerMergedFamily: Double?
    var mergedFamiliesCacheReadTokensUnmeasured: UInt64 = 0
    var inputTokensPerMergedFamily: Double?
    var mergedFamiliesInputTokensUnmeasured: UInt64 = 0
    var cacheCreationTokensPerMergedFamily: Double?
    var mergedFamiliesCacheCreationTokensUnmeasured: UInt64 = 0
    var estimatedUsdPerMergedFamily: Double?
    var medianEstimatedUsdPerMergedFamily: Double?
    var trimmedMeanEstimatedUsdPerMergedFamily: Double?
    var mergedFamiliesCostUnpriced: UInt64 = 0
    var pricedRuns: UInt64 = 0
    var unpricedRuns: UInt64 = 0

    static let empty = FamilyOutcomeMetrics()

    init(
        families: UInt64 = 0,
        enrolledFamilies: UInt64? = nil,
        qualifyingFamilies: UInt64? = nil,
        affectedStageRuns: AffectedStageRunStats? = nil,
        mergedFamilies: UInt64 = 0,
        mergeRate: Double? = nil,
        ciObservedFamilies: UInt64 = 0,
        firstAttemptCiPasses: UInt64 = 0,
        ciFixLoops: UInt64 = 0,
        revisionsBeforeMerge: UInt64 = 0,
        revisions: UInt64 = 0,
        reviewBatches: UInt64 = 0,
        reviewFindings: UInt64 = 0,
        postMergeFollowups: UInt64 = 0,
        mergedCost: CostMeasurement = .empty,
        firstAttemptCiPassRate: Double? = nil,
        ciFixLoopsPerFamily: Double? = nil,
        medianCiFixLoopsPerFamily: Double? = nil,
        medianTimeToMergeSecs: Double? = nil,
        revisionsPerFamily: Double? = nil,
        revisionsPerMergedPr: Double? = nil,
        reviewBatchesPerPr: Double? = nil,
        reviewFindingsPerPr: Double? = nil,
        postMergeFollowupsPerMergedPr: Double? = nil,
        tokensPerMergedFamily: Double? = nil,
        medianTokensPerMergedFamily: Double? = nil,
        stageTokens: [StageTokens] = [],
        trimmedMeanTokensPerMergedFamily: Double? = nil,
        mergedFamiliesTokensUnmeasured: UInt64 = 0,
        outputTokensPerMergedFamily: Double? = nil,
        mergedFamiliesOutputTokensUnmeasured: UInt64 = 0,
        cacheReadTokensPerMergedFamily: Double? = nil,
        mergedFamiliesCacheReadTokensUnmeasured: UInt64 = 0,
        inputTokensPerMergedFamily: Double? = nil,
        mergedFamiliesInputTokensUnmeasured: UInt64 = 0,
        cacheCreationTokensPerMergedFamily: Double? = nil,
        mergedFamiliesCacheCreationTokensUnmeasured: UInt64 = 0,
        estimatedUsdPerMergedFamily: Double? = nil,
        medianEstimatedUsdPerMergedFamily: Double? = nil,
        trimmedMeanEstimatedUsdPerMergedFamily: Double? = nil,
        mergedFamiliesCostUnpriced: UInt64 = 0,
        pricedRuns: UInt64 = 0,
        unpricedRuns: UInt64 = 0
    ) {
        self.families = families
        self.enrolledFamilies = enrolledFamilies
        self.qualifyingFamilies = qualifyingFamilies
        self.affectedStageRuns = affectedStageRuns
        self.mergedFamilies = mergedFamilies
        self.mergeRate = mergeRate
        self.ciObservedFamilies = ciObservedFamilies
        self.firstAttemptCiPasses = firstAttemptCiPasses
        self.ciFixLoops = ciFixLoops
        self.revisionsBeforeMerge = revisionsBeforeMerge
        self.revisions = revisions
        self.reviewBatches = reviewBatches
        self.reviewFindings = reviewFindings
        self.postMergeFollowups = postMergeFollowups
        self.mergedCost = mergedCost
        self.firstAttemptCiPassRate = firstAttemptCiPassRate
        self.ciFixLoopsPerFamily = ciFixLoopsPerFamily
        self.medianCiFixLoopsPerFamily = medianCiFixLoopsPerFamily
        self.medianTimeToMergeSecs = medianTimeToMergeSecs
        self.revisionsPerFamily = revisionsPerFamily
        self.revisionsPerMergedPr = revisionsPerMergedPr
        self.reviewBatchesPerPr = reviewBatchesPerPr
        self.reviewFindingsPerPr = reviewFindingsPerPr
        self.postMergeFollowupsPerMergedPr = postMergeFollowupsPerMergedPr
        self.tokensPerMergedFamily = tokensPerMergedFamily
        self.medianTokensPerMergedFamily = medianTokensPerMergedFamily
        self.stageTokens = stageTokens
        self.trimmedMeanTokensPerMergedFamily = trimmedMeanTokensPerMergedFamily
        self.mergedFamiliesTokensUnmeasured = mergedFamiliesTokensUnmeasured
        self.outputTokensPerMergedFamily = outputTokensPerMergedFamily
        self.mergedFamiliesOutputTokensUnmeasured = mergedFamiliesOutputTokensUnmeasured
        self.cacheReadTokensPerMergedFamily = cacheReadTokensPerMergedFamily
        self.mergedFamiliesCacheReadTokensUnmeasured = mergedFamiliesCacheReadTokensUnmeasured
        self.inputTokensPerMergedFamily = inputTokensPerMergedFamily
        self.mergedFamiliesInputTokensUnmeasured = mergedFamiliesInputTokensUnmeasured
        self.cacheCreationTokensPerMergedFamily = cacheCreationTokensPerMergedFamily
        self.mergedFamiliesCacheCreationTokensUnmeasured = mergedFamiliesCacheCreationTokensUnmeasured
        self.estimatedUsdPerMergedFamily = estimatedUsdPerMergedFamily
        self.medianEstimatedUsdPerMergedFamily = medianEstimatedUsdPerMergedFamily
        self.trimmedMeanEstimatedUsdPerMergedFamily = trimmedMeanEstimatedUsdPerMergedFamily
        self.mergedFamiliesCostUnpriced = mergedFamiliesCostUnpriced
        self.pricedRuns = pricedRuns
        self.unpricedRuns = unpricedRuns
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        families = try c.decode(UInt64.self, forKey: .families)
        enrolledFamilies = try c.decodeIfPresent(UInt64.self, forKey: .enrolledFamilies)
        qualifyingFamilies = try c.decodeIfPresent(UInt64.self, forKey: .qualifyingFamilies)
        affectedStageRuns = try c.decodeIfPresent(AffectedStageRunStats.self, forKey: .affectedStageRuns)
        mergedFamilies = try c.decode(UInt64.self, forKey: .mergedFamilies)
        mergeRate = try c.decodeIfPresent(Double.self, forKey: .mergeRate)
        ciObservedFamilies = try c.decode(UInt64.self, forKey: .ciObservedFamilies)
        firstAttemptCiPasses = try c.decode(UInt64.self, forKey: .firstAttemptCiPasses)
        ciFixLoops = try c.decodeIfPresent(UInt64.self, forKey: .ciFixLoops) ?? 0
        revisionsBeforeMerge = try c.decode(UInt64.self, forKey: .revisionsBeforeMerge)
        revisions = try c.decodeIfPresent(UInt64.self, forKey: .revisions) ?? 0
        reviewBatches = try c.decode(UInt64.self, forKey: .reviewBatches)
        reviewFindings = try c.decode(UInt64.self, forKey: .reviewFindings)
        postMergeFollowups = try c.decode(UInt64.self, forKey: .postMergeFollowups)
        mergedCost = try c.decode(CostMeasurement.self, forKey: .mergedCost)
        firstAttemptCiPassRate = try c.decodeIfPresent(Double.self, forKey: .firstAttemptCiPassRate)
        ciFixLoopsPerFamily = try c.decodeIfPresent(Double.self, forKey: .ciFixLoopsPerFamily)
        medianCiFixLoopsPerFamily = try c.decodeIfPresent(Double.self, forKey: .medianCiFixLoopsPerFamily)
        medianTimeToMergeSecs = try c.decodeIfPresent(Double.self, forKey: .medianTimeToMergeSecs)
        revisionsPerFamily = try c.decodeIfPresent(Double.self, forKey: .revisionsPerFamily)
        revisionsPerMergedPr = try c.decodeIfPresent(Double.self, forKey: .revisionsPerMergedPr)
        reviewBatchesPerPr = try c.decodeIfPresent(Double.self, forKey: .reviewBatchesPerPr)
        reviewFindingsPerPr = try c.decodeIfPresent(Double.self, forKey: .reviewFindingsPerPr)
        postMergeFollowupsPerMergedPr = try c.decodeIfPresent(Double.self, forKey: .postMergeFollowupsPerMergedPr)
        tokensPerMergedFamily = try c.decodeIfPresent(Double.self, forKey: .tokensPerMergedFamily)
        medianTokensPerMergedFamily = try c.decodeIfPresent(Double.self, forKey: .medianTokensPerMergedFamily)
        trimmedMeanTokensPerMergedFamily = try c.decodeIfPresent(
            Double.self, forKey: .trimmedMeanTokensPerMergedFamily
        )
        stageTokens = try c.decodeIfPresent([StageTokens].self, forKey: .stageTokens) ?? []
        mergedFamiliesTokensUnmeasured = try c.decodeIfPresent(UInt64.self, forKey: .mergedFamiliesTokensUnmeasured) ?? 0
        outputTokensPerMergedFamily = try c.decodeIfPresent(Double.self, forKey: .outputTokensPerMergedFamily)
        mergedFamiliesOutputTokensUnmeasured = try c.decodeIfPresent(UInt64.self, forKey: .mergedFamiliesOutputTokensUnmeasured) ?? 0
        cacheReadTokensPerMergedFamily = try c.decodeIfPresent(Double.self, forKey: .cacheReadTokensPerMergedFamily)
        mergedFamiliesCacheReadTokensUnmeasured = try c.decodeIfPresent(UInt64.self, forKey: .mergedFamiliesCacheReadTokensUnmeasured) ?? 0
        inputTokensPerMergedFamily = try c.decodeIfPresent(Double.self, forKey: .inputTokensPerMergedFamily)
        mergedFamiliesInputTokensUnmeasured = try c.decodeIfPresent(UInt64.self, forKey: .mergedFamiliesInputTokensUnmeasured) ?? 0
        cacheCreationTokensPerMergedFamily = try c.decodeIfPresent(Double.self, forKey: .cacheCreationTokensPerMergedFamily)
        mergedFamiliesCacheCreationTokensUnmeasured = try c.decodeIfPresent(UInt64.self, forKey: .mergedFamiliesCacheCreationTokensUnmeasured) ?? 0
        estimatedUsdPerMergedFamily = try c.decodeIfPresent(Double.self, forKey: .estimatedUsdPerMergedFamily)
        medianEstimatedUsdPerMergedFamily = try c.decodeIfPresent(Double.self, forKey: .medianEstimatedUsdPerMergedFamily)
        trimmedMeanEstimatedUsdPerMergedFamily = try c.decodeIfPresent(Double.self, forKey: .trimmedMeanEstimatedUsdPerMergedFamily)
        mergedFamiliesCostUnpriced = try c.decodeIfPresent(UInt64.self, forKey: .mergedFamiliesCostUnpriced) ?? 0
        pricedRuns = try c.decodeIfPresent(UInt64.self, forKey: .pricedRuns) ?? 0
        unpricedRuns = try c.decodeIfPresent(UInt64.self, forKey: .unpricedRuns) ?? 0
    }
}

struct ExperimentOutcomeDeltas: Codable, Equatable, Hashable, Sendable {
    var mergeRate: Double?
    var firstAttemptCiPassRate: Double?
    var ciFixLoopsPerFamily: Double?
    var medianCiFixLoopsPerFamily: Double?
    var medianTimeToMergeSecs: Double?
    var revisionsPerFamily: Double?
    var revisionsPerMergedPr: Double?
    var reviewBatchesPerPr: Double?
    var reviewFindingsPerPr: Double?
    var postMergeFollowupsPerMergedPr: Double?
    var tokensPerMergedFamily: Double?
    var medianTokensPerMergedFamily: Double?
    var stageTokens: [StageTokens] = []
    var affectedStageRuns: AffectedStageRunDeltas? = nil
    var trimmedMeanTokensPerMergedFamily: Double?
    var outputTokensPerMergedFamily: Double?
    var cacheReadTokensPerMergedFamily: Double?
    var inputTokensPerMergedFamily: Double?
    var cacheCreationTokensPerMergedFamily: Double?
    var estimatedUsdPerMergedFamily: Double?
    var medianEstimatedUsdPerMergedFamily: Double?
    var trimmedMeanEstimatedUsdPerMergedFamily: Double?

    init(
        mergeRate: Double? = nil,
        firstAttemptCiPassRate: Double? = nil,
        ciFixLoopsPerFamily: Double? = nil,
        medianCiFixLoopsPerFamily: Double? = nil,
        medianTimeToMergeSecs: Double? = nil,
        revisionsPerFamily: Double? = nil,
        revisionsPerMergedPr: Double? = nil,
        reviewBatchesPerPr: Double? = nil,
        reviewFindingsPerPr: Double? = nil,
        postMergeFollowupsPerMergedPr: Double? = nil,
        tokensPerMergedFamily: Double? = nil,
        medianTokensPerMergedFamily: Double? = nil,
        stageTokens: [StageTokens] = [],
        affectedStageRuns: AffectedStageRunDeltas? = nil,
        trimmedMeanTokensPerMergedFamily: Double? = nil,
        outputTokensPerMergedFamily: Double? = nil,
        cacheReadTokensPerMergedFamily: Double? = nil,
        inputTokensPerMergedFamily: Double? = nil,
        cacheCreationTokensPerMergedFamily: Double? = nil,
        estimatedUsdPerMergedFamily: Double? = nil,
        medianEstimatedUsdPerMergedFamily: Double? = nil,
        trimmedMeanEstimatedUsdPerMergedFamily: Double? = nil
    ) {
        self.mergeRate = mergeRate
        self.firstAttemptCiPassRate = firstAttemptCiPassRate
        self.ciFixLoopsPerFamily = ciFixLoopsPerFamily
        self.medianCiFixLoopsPerFamily = medianCiFixLoopsPerFamily
        self.medianTimeToMergeSecs = medianTimeToMergeSecs
        self.revisionsPerFamily = revisionsPerFamily
        self.revisionsPerMergedPr = revisionsPerMergedPr
        self.reviewBatchesPerPr = reviewBatchesPerPr
        self.reviewFindingsPerPr = reviewFindingsPerPr
        self.postMergeFollowupsPerMergedPr = postMergeFollowupsPerMergedPr
        self.tokensPerMergedFamily = tokensPerMergedFamily
        self.medianTokensPerMergedFamily = medianTokensPerMergedFamily
        self.stageTokens = stageTokens
        self.affectedStageRuns = affectedStageRuns
        self.trimmedMeanTokensPerMergedFamily = trimmedMeanTokensPerMergedFamily
        self.outputTokensPerMergedFamily = outputTokensPerMergedFamily
        self.cacheReadTokensPerMergedFamily = cacheReadTokensPerMergedFamily
        self.inputTokensPerMergedFamily = inputTokensPerMergedFamily
        self.cacheCreationTokensPerMergedFamily = cacheCreationTokensPerMergedFamily
        self.estimatedUsdPerMergedFamily = estimatedUsdPerMergedFamily
        self.medianEstimatedUsdPerMergedFamily = medianEstimatedUsdPerMergedFamily
        self.trimmedMeanEstimatedUsdPerMergedFamily = trimmedMeanEstimatedUsdPerMergedFamily
    }
    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        mergeRate = try c.decodeIfPresent(Double.self, forKey: .mergeRate)
        firstAttemptCiPassRate = try c.decodeIfPresent(Double.self, forKey: .firstAttemptCiPassRate)
        ciFixLoopsPerFamily = try c.decodeIfPresent(Double.self, forKey: .ciFixLoopsPerFamily)
        medianCiFixLoopsPerFamily = try c.decodeIfPresent(Double.self, forKey: .medianCiFixLoopsPerFamily)
        medianTimeToMergeSecs = try c.decodeIfPresent(Double.self, forKey: .medianTimeToMergeSecs)
        revisionsPerFamily = try c.decodeIfPresent(Double.self, forKey: .revisionsPerFamily)
        revisionsPerMergedPr = try c.decodeIfPresent(Double.self, forKey: .revisionsPerMergedPr)
        reviewBatchesPerPr = try c.decodeIfPresent(Double.self, forKey: .reviewBatchesPerPr)
        reviewFindingsPerPr = try c.decodeIfPresent(Double.self, forKey: .reviewFindingsPerPr)
        postMergeFollowupsPerMergedPr = try c.decodeIfPresent(Double.self, forKey: .postMergeFollowupsPerMergedPr)
        tokensPerMergedFamily = try c.decodeIfPresent(Double.self, forKey: .tokensPerMergedFamily)
        medianTokensPerMergedFamily = try c.decodeIfPresent(Double.self, forKey: .medianTokensPerMergedFamily)
        trimmedMeanTokensPerMergedFamily = try c.decodeIfPresent(Double.self, forKey: .trimmedMeanTokensPerMergedFamily)
        outputTokensPerMergedFamily = try c.decodeIfPresent(Double.self, forKey: .outputTokensPerMergedFamily)
        cacheReadTokensPerMergedFamily = try c.decodeIfPresent(Double.self, forKey: .cacheReadTokensPerMergedFamily)
        inputTokensPerMergedFamily = try c.decodeIfPresent(Double.self, forKey: .inputTokensPerMergedFamily)
        cacheCreationTokensPerMergedFamily = try c.decodeIfPresent(Double.self, forKey: .cacheCreationTokensPerMergedFamily)
        estimatedUsdPerMergedFamily = try c.decodeIfPresent(Double.self, forKey: .estimatedUsdPerMergedFamily)
        medianEstimatedUsdPerMergedFamily = try c.decodeIfPresent(Double.self, forKey: .medianEstimatedUsdPerMergedFamily)
        trimmedMeanEstimatedUsdPerMergedFamily = try c.decodeIfPresent(Double.self, forKey: .trimmedMeanEstimatedUsdPerMergedFamily)
        stageTokens = try c.decodeIfPresent([StageTokens].self, forKey: .stageTokens) ?? []
        affectedStageRuns = try c.decodeIfPresent(AffectedStageRunDeltas.self, forKey: .affectedStageRuns)
    }
}

enum KiroAllowanceSource: String, Codable, Equatable, Hashable, Sendable {
    case providerReport = "provider_report"
    case setting
}

/// Estimated share of one provider weekly allowance per merged family.
struct QuotaShareLine: Codable, Equatable, Hashable, Sendable {
    var driver: String
    var coversAllModels: Bool = false
    var excludedClasses: [String] = []
    var activeBlocks: UInt32?
    var fittedAtEpochS: Int64?
    var limitId: String?
    var limitLabel: String?
    var modelGroup: String?
    var notCalibratedReason: String?
    var percentPerMergedFamily: Double?
    var rSquared: Double?
    var standardError: Double?

    init(
        driver: String,
        coversAllModels: Bool = false,
        excludedClasses: [String] = [],
        activeBlocks: UInt32? = nil,
        fittedAtEpochS: Int64? = nil,
        limitId: String? = nil,
        limitLabel: String? = nil,
        modelGroup: String? = nil,
        notCalibratedReason: String? = nil,
        percentPerMergedFamily: Double? = nil,
        rSquared: Double? = nil,
        standardError: Double? = nil
    ) {
        self.driver = driver
        self.coversAllModels = coversAllModels
        self.excludedClasses = excludedClasses
        self.activeBlocks = activeBlocks
        self.fittedAtEpochS = fittedAtEpochS
        self.limitId = limitId
        self.limitLabel = limitLabel
        self.modelGroup = modelGroup
        self.notCalibratedReason = notCalibratedReason
        self.percentPerMergedFamily = percentPerMergedFamily
        self.rSquared = rSquared
        self.standardError = standardError
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        driver = try c.decode(String.self, forKey: .driver)
        coversAllModels = try c.decodeIfPresent(Bool.self, forKey: .coversAllModels) ?? false
        excludedClasses = try c.decodeIfPresent([String].self, forKey: .excludedClasses) ?? []
        activeBlocks = try c.decodeIfPresent(UInt32.self, forKey: .activeBlocks)
        fittedAtEpochS = try c.decodeIfPresent(Int64.self, forKey: .fittedAtEpochS)
        limitId = try c.decodeIfPresent(String.self, forKey: .limitId)
        limitLabel = try c.decodeIfPresent(String.self, forKey: .limitLabel)
        modelGroup = try c.decodeIfPresent(String.self, forKey: .modelGroup)
        notCalibratedReason = try c.decodeIfPresent(String.self, forKey: .notCalibratedReason)
        percentPerMergedFamily = try c.decodeIfPresent(Double.self, forKey: .percentPerMergedFamily)
        rSquared = try c.decodeIfPresent(Double.self, forKey: .rSquared)
        standardError = try c.decodeIfPresent(Double.self, forKey: .standardError)
    }
}

struct QuotaShareDelta: Codable, Equatable, Hashable, Sendable {
    var driver: String
    var coversAllModels: Bool = false
    var excludedClasses: [String] = []
    var limitId: String?
    var limitLabel: String?
    var modelGroup: String?
    var notCalibratedReason: String?
    var percentPerMergedFamily: Double?
    var standardError: Double?

    init(
        driver: String,
        coversAllModels: Bool = false,
        excludedClasses: [String] = [],
        limitId: String? = nil,
        limitLabel: String? = nil,
        modelGroup: String? = nil,
        notCalibratedReason: String? = nil,
        percentPerMergedFamily: Double? = nil,
        standardError: Double? = nil
    ) {
        self.driver = driver
        self.coversAllModels = coversAllModels
        self.excludedClasses = excludedClasses
        self.limitId = limitId
        self.limitLabel = limitLabel
        self.modelGroup = modelGroup
        self.notCalibratedReason = notCalibratedReason
        self.percentPerMergedFamily = percentPerMergedFamily
        self.standardError = standardError
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        driver = try c.decode(String.self, forKey: .driver)
        coversAllModels = try c.decodeIfPresent(Bool.self, forKey: .coversAllModels) ?? false
        excludedClasses = try c.decodeIfPresent([String].self, forKey: .excludedClasses) ?? []
        limitId = try c.decodeIfPresent(String.self, forKey: .limitId)
        limitLabel = try c.decodeIfPresent(String.self, forKey: .limitLabel)
        modelGroup = try c.decodeIfPresent(String.self, forKey: .modelGroup)
        notCalibratedReason = try c.decodeIfPresent(String.self, forKey: .notCalibratedReason)
        percentPerMergedFamily = try c.decodeIfPresent(Double.self, forKey: .percentPerMergedFamily)
        standardError = try c.decodeIfPresent(Double.self, forKey: .standardError)
    }
}

struct KiroQuotaShare: Codable, Equatable, Hashable, Sendable {
    var lowerBound: Bool = false
    var allowanceCredits: Double?
    var allowanceSource: KiroAllowanceSource?
    var percentPerMergedFamily: Double?

    init(
        lowerBound: Bool = false,
        allowanceCredits: Double? = nil,
        allowanceSource: KiroAllowanceSource? = nil,
        percentPerMergedFamily: Double? = nil
    ) {
        self.lowerBound = lowerBound
        self.allowanceCredits = allowanceCredits
        self.allowanceSource = allowanceSource
        self.percentPerMergedFamily = percentPerMergedFamily
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        lowerBound = try c.decodeIfPresent(Bool.self, forKey: .lowerBound) ?? false
        allowanceCredits = try c.decodeIfPresent(Double.self, forKey: .allowanceCredits)
        allowanceSource = try c.decodeIfPresent(KiroAllowanceSource.self, forKey: .allowanceSource)
        percentPerMergedFamily = try c.decodeIfPresent(Double.self, forKey: .percentPerMergedFamily)
    }
}

struct KiroQuotaShareDelta: Codable, Equatable, Hashable, Sendable {
    var notComparableReason: String?
    var percentPerMergedFamily: Double?

    init(
        notComparableReason: String? = nil,
        percentPerMergedFamily: Double? = nil
    ) {
        self.notComparableReason = notComparableReason
        self.percentPerMergedFamily = percentPerMergedFamily
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        notComparableReason = try c.decodeIfPresent(String.self, forKey: .notComparableReason)
        percentPerMergedFamily = try c.decodeIfPresent(Double.self, forKey: .percentPerMergedFamily)
    }
}

struct DriverOutcomes: Codable, Equatable, Hashable, Sendable, Identifiable {
    var driver: String
    var outcomes: FamilyOutcomeMetrics

    var id: String { driver }
}

/// Engine-computed treatment-vs-control comparability and deltas for one
/// driver cohort. Deltas are present only when the engine found the cohort
/// comparable.
struct DriverComparison: Codable, Equatable, Hashable, Sendable, Identifiable {
    var driver: String
    var comparable: Bool = false
    var notComparableReason: String?
    var deltas: ExperimentOutcomeDeltas?
    var estimatedUsdNotComparableReason: String?

    var id: String { driver }

    init(
        driver: String,
        comparable: Bool = false,
        notComparableReason: String? = nil,
        deltas: ExperimentOutcomeDeltas? = nil,
        estimatedUsdNotComparableReason: String? = nil
    ) {
        self.driver = driver
        self.comparable = comparable
        self.notComparableReason = notComparableReason
        self.deltas = deltas
        self.estimatedUsdNotComparableReason = estimatedUsdNotComparableReason
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        driver = try c.decode(String.self, forKey: .driver)
        comparable = try c.decodeIfPresent(Bool.self, forKey: .comparable) ?? false
        notComparableReason = try c.decodeIfPresent(String.self, forKey: .notComparableReason)
        deltas = try c.decodeIfPresent(ExperimentOutcomeDeltas.self, forKey: .deltas)
        estimatedUsdNotComparableReason = try c.decodeIfPresent(String.self, forKey: .estimatedUsdNotComparableReason)
    }
}

struct ArmOutcomes: Codable, Equatable, Hashable, Sendable, Identifiable {
    var arm: String
    var outcomes: FamilyOutcomeMetrics
    var byDriver: [DriverOutcomes]
    var quotaShare: [QuotaShareLine] = []
    var kiroQuotaShare: KiroQuotaShare? = nil

    var id: String { arm }

    init(
        arm: String,
        outcomes: FamilyOutcomeMetrics,
        byDriver: [DriverOutcomes],
        quotaShare: [QuotaShareLine] = [],
        kiroQuotaShare: KiroQuotaShare? = nil
    ) {
        self.arm = arm
        self.outcomes = outcomes
        self.byDriver = byDriver
        self.quotaShare = quotaShare
        self.kiroQuotaShare = kiroQuotaShare
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        arm = try c.decode(String.self, forKey: .arm)
        outcomes = try c.decode(FamilyOutcomeMetrics.self, forKey: .outcomes)
        byDriver = try c.decodeIfPresent([DriverOutcomes].self, forKey: .byDriver) ?? []
        quotaShare = try c.decodeIfPresent([QuotaShareLine].self, forKey: .quotaShare) ?? []
        kiroQuotaShare = try c.decodeIfPresent(KiroQuotaShare.self, forKey: .kiroQuotaShare)
    }
}

struct ExperimentOutcomes: Codable, Equatable, Hashable, Sendable {
    var experimentDescription: String? = nil
    var timing: ExperimentTiming? = nil
    var readout: ExperimentReadout? = nil
    var wholeFamilyReadout: ExperimentReadout? = nil
    var health: ExperimentHealth? = nil
    var primaryStage: String?
    var runPredicateLabel: String? = nil
    var reachedStage: Bool = false
    var experiment: String?
    var applicableDrivers: [String] = []
    var sinceEpochS: Int64?
    var untilEpochS: Int64?
    var arms: [ArmOutcomes] = []
    var mixedFamilies: UInt64 = 0
    var stoppedFamilies: UInt64 = 0
    var notEnrolledFamilies: UInt64 = 0
    var notApplicableFamilies: UInt64 = 0
    /// Families that could not run the treatment, so no arm was drawn.
    var notEligibleFamilies: UInt64 = 0
    /// Families first assigned with the split off: treated, never randomised.
    var unsplitFamilies: UInt64 = 0
    var notRecordedFamilies: UInt64 = 0
    var comparable: Bool = false
    var minComparableFamilies: UInt64 = 0
    var notComparableReason: String?
    var deltas: ExperimentOutcomeDeltas?
    var pricingTableAsOf: String?
    var estimatedUsdNotComparableReason: String?
    var byDriver: [DriverComparison] = []
    var quotaShareDeltas: [QuotaShareDelta] = []
    var kiroQuotaShareDelta: KiroQuotaShareDelta? = nil
    var notes: [String] = []
    /// Execution-grain duration and guardrail cohort. Absent on older engines.
    var executionDurations: ExperimentExecutionOutcomes? = nil

    init(
        primaryStage: String? = nil,
        runPredicateLabel: String? = nil,
        reachedStage: Bool = false,
        experiment: String? = nil,
        applicableDrivers: [String] = [],
        sinceEpochS: Int64? = nil,
        untilEpochS: Int64? = nil,
        arms: [ArmOutcomes] = [],
        mixedFamilies: UInt64 = 0,
        stoppedFamilies: UInt64 = 0,
        notEnrolledFamilies: UInt64 = 0,
        notApplicableFamilies: UInt64 = 0,
        notEligibleFamilies: UInt64 = 0,
        unsplitFamilies: UInt64 = 0,
        notRecordedFamilies: UInt64 = 0,
        comparable: Bool = false,
        minComparableFamilies: UInt64 = 0,
        notComparableReason: String? = nil,
        deltas: ExperimentOutcomeDeltas? = nil,
        pricingTableAsOf: String? = nil,
        estimatedUsdNotComparableReason: String? = nil,
        byDriver: [DriverComparison] = [],
        quotaShareDeltas: [QuotaShareDelta] = [],
        kiroQuotaShareDelta: KiroQuotaShareDelta? = nil,
        notes: [String] = [],
        executionDurations: ExperimentExecutionOutcomes? = nil
    ) {
        self.primaryStage = primaryStage
        self.runPredicateLabel = runPredicateLabel
        self.reachedStage = reachedStage
        self.experiment = experiment
        self.applicableDrivers = applicableDrivers
        self.sinceEpochS = sinceEpochS
        self.untilEpochS = untilEpochS
        self.arms = arms
        self.mixedFamilies = mixedFamilies
        self.stoppedFamilies = stoppedFamilies
        self.notEnrolledFamilies = notEnrolledFamilies
        self.notApplicableFamilies = notApplicableFamilies
        self.notEligibleFamilies = notEligibleFamilies
        self.unsplitFamilies = unsplitFamilies
        self.notRecordedFamilies = notRecordedFamilies
        self.comparable = comparable
        self.minComparableFamilies = minComparableFamilies
        self.notComparableReason = notComparableReason
        self.deltas = deltas
        self.pricingTableAsOf = pricingTableAsOf
        self.estimatedUsdNotComparableReason = estimatedUsdNotComparableReason
        self.byDriver = byDriver
        self.quotaShareDeltas = quotaShareDeltas
        self.kiroQuotaShareDelta = kiroQuotaShareDelta
        self.notes = notes
        self.executionDurations = executionDurations
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        primaryStage = try c.decodeIfPresent(String.self, forKey: .primaryStage)
        health = try c.decodeIfPresent(ExperimentHealth.self, forKey: .health)
        experimentDescription = try c.decodeIfPresent(String.self, forKey: .experimentDescription)
        timing = try c.decodeIfPresent(ExperimentTiming.self, forKey: .timing)
        readout = try c.decodeIfPresent(ExperimentReadout.self, forKey: .readout)
        wholeFamilyReadout = try c.decodeIfPresent(ExperimentReadout.self, forKey: .wholeFamilyReadout)
        runPredicateLabel = try c.decodeIfPresent(String.self, forKey: .runPredicateLabel)
        reachedStage = try c.decodeIfPresent(Bool.self, forKey: .reachedStage) ?? false
        experiment = try c.decodeIfPresent(String.self, forKey: .experiment)
        applicableDrivers = try c.decodeIfPresent([String].self, forKey: .applicableDrivers) ?? []
        sinceEpochS = try c.decodeIfPresent(Int64.self, forKey: .sinceEpochS)
        untilEpochS = try c.decodeIfPresent(Int64.self, forKey: .untilEpochS)
        arms = try c.decodeIfPresent([ArmOutcomes].self, forKey: .arms) ?? []
        mixedFamilies = try c.decodeIfPresent(UInt64.self, forKey: .mixedFamilies) ?? 0
        stoppedFamilies = try c.decodeIfPresent(UInt64.self, forKey: .stoppedFamilies) ?? 0
        notEnrolledFamilies = try c.decodeIfPresent(UInt64.self, forKey: .notEnrolledFamilies) ?? 0
        notApplicableFamilies = try c.decodeIfPresent(UInt64.self, forKey: .notApplicableFamilies) ?? 0
        notEligibleFamilies = try c.decodeIfPresent(UInt64.self, forKey: .notEligibleFamilies) ?? 0
        unsplitFamilies = try c.decodeIfPresent(UInt64.self, forKey: .unsplitFamilies) ?? 0
        notRecordedFamilies = try c.decodeIfPresent(UInt64.self, forKey: .notRecordedFamilies) ?? 0
        comparable = try c.decodeIfPresent(Bool.self, forKey: .comparable) ?? false
        minComparableFamilies = try c.decodeIfPresent(UInt64.self, forKey: .minComparableFamilies) ?? 0
        notComparableReason = try c.decodeIfPresent(String.self, forKey: .notComparableReason)
        deltas = try c.decodeIfPresent(ExperimentOutcomeDeltas.self, forKey: .deltas)
        pricingTableAsOf = try c.decodeIfPresent(String.self, forKey: .pricingTableAsOf)
        estimatedUsdNotComparableReason = try c.decodeIfPresent(String.self, forKey: .estimatedUsdNotComparableReason)
        byDriver = try c.decodeIfPresent([DriverComparison].self, forKey: .byDriver) ?? []
        quotaShareDeltas = try c.decodeIfPresent([QuotaShareDelta].self, forKey: .quotaShareDeltas) ?? []
        kiroQuotaShareDelta = try c.decodeIfPresent(KiroQuotaShareDelta.self, forKey: .kiroQuotaShareDelta)
        notes = try c.decodeIfPresent([String].self, forKey: .notes) ?? []
        executionDurations = try c.decodeIfPresent(ExperimentExecutionOutcomes.self, forKey: .executionDurations)
    }
}

struct ExperimentOutcomesReport: Codable, Equatable, Hashable, Sendable {
    var masterSwitchOn: Bool
    var experiments: [ExperimentListEntry]
    var outcomes: ExperimentOutcomes

    static func parse(_ value: Any) -> ExperimentOutcomesReport? {
        guard JSONSerialization.isValidJSONObject(value),
              let data = try? JSONSerialization.data(withJSONObject: value)
        else { return nil }
        return parse(data: data)
    }

    static func parse(data: Data) -> ExperimentOutcomesReport? {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try? decoder.decode(ExperimentOutcomesReport.self, from: data)
    }
}

struct SolArmReport: Codable, Equatable, Hashable, Sendable, Identifiable {
    var outcomes: FamilyOutcomeMetrics? = nil
    var byDriver: [DriverOutcomes] = []
    var calls: CallStats = .empty
    var arm: String
    var ciObservedPrs: UInt64
    var firstAttemptCiPasses: UInt64
    var mergedPrs: UInt64
    var mergeRate: Double?
    var prs: UInt64
    var reviewFindings: UInt64
    var revisionsBeforeMerge: UInt64
    var mergedPrCost: CostMeasurement
    var firstAttemptCiPassRate: Double?
    var findingsPerPr: Double?
    var revisionsPerMergedPr: Double?
    var tokensPerMergedPr: Double?
    var mergedPrsTokensUnmeasured: UInt64 = 0

    var id: String { arm }

    init(
        arm: String,
        outcomes: FamilyOutcomeMetrics? = nil,
        byDriver: [DriverOutcomes] = [],
        calls: CallStats = .empty,
        ciObservedPrs: UInt64 = 0,
        firstAttemptCiPasses: UInt64 = 0,
        mergedPrs: UInt64 = 0,
        mergeRate: Double? = nil,
        prs: UInt64 = 0,
        reviewFindings: UInt64 = 0,
        revisionsBeforeMerge: UInt64 = 0,
        mergedPrCost: CostMeasurement = .empty,
        firstAttemptCiPassRate: Double? = nil,
        findingsPerPr: Double? = nil,
        revisionsPerMergedPr: Double? = nil,
        tokensPerMergedPr: Double? = nil,
        mergedPrsTokensUnmeasured: UInt64 = 0
    ) {
        self.arm = arm
        self.outcomes = outcomes
        self.byDriver = byDriver
        self.calls = calls
        self.ciObservedPrs = ciObservedPrs
        self.firstAttemptCiPasses = firstAttemptCiPasses
        self.mergedPrs = mergedPrs
        self.mergeRate = mergeRate
        self.prs = prs
        self.reviewFindings = reviewFindings
        self.revisionsBeforeMerge = revisionsBeforeMerge
        self.mergedPrCost = mergedPrCost
        self.firstAttemptCiPassRate = firstAttemptCiPassRate
        self.findingsPerPr = findingsPerPr
        self.revisionsPerMergedPr = revisionsPerMergedPr
        self.tokensPerMergedPr = tokensPerMergedPr
        self.mergedPrsTokensUnmeasured = mergedPrsTokensUnmeasured
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        outcomes = try c.decodeIfPresent(FamilyOutcomeMetrics.self, forKey: .outcomes)
        byDriver = try c.decodeIfPresent([DriverOutcomes].self, forKey: .byDriver) ?? []
        calls = try c.decodeIfPresent(CallStats.self, forKey: .calls) ?? .empty
        arm = try c.decode(String.self, forKey: .arm)
        ciObservedPrs = try c.decode(UInt64.self, forKey: .ciObservedPrs)
        firstAttemptCiPasses = try c.decode(UInt64.self, forKey: .firstAttemptCiPasses)
        mergedPrs = try c.decode(UInt64.self, forKey: .mergedPrs)
        mergeRate = try c.decodeIfPresent(Double.self, forKey: .mergeRate)
        prs = try c.decode(UInt64.self, forKey: .prs)
        reviewFindings = try c.decode(UInt64.self, forKey: .reviewFindings)
        revisionsBeforeMerge = try c.decode(UInt64.self, forKey: .revisionsBeforeMerge)
        mergedPrCost = try c.decode(CostMeasurement.self, forKey: .mergedPrCost)
        firstAttemptCiPassRate = try c.decodeIfPresent(Double.self, forKey: .firstAttemptCiPassRate)
        findingsPerPr = try c.decodeIfPresent(Double.self, forKey: .findingsPerPr)
        revisionsPerMergedPr = try c.decodeIfPresent(Double.self, forKey: .revisionsPerMergedPr)
        tokensPerMergedPr = try c.decodeIfPresent(Double.self, forKey: .tokensPerMergedPr)
        mergedPrsTokensUnmeasured = try c.decodeIfPresent(UInt64.self, forKey: .mergedPrsTokensUnmeasured) ?? 0
    }
}

struct SolComparisonReport: Codable, Equatable, Hashable, Sendable {
    var arms: [SolArmReport]
    var notes: [String]
    var excludedNotApplicableReason: String? = nil

    init(
        arms: [SolArmReport],
        notes: [String],
        excludedNotApplicableReason: String? = nil
    ) {
        self.arms = arms
        self.notes = notes
        self.excludedNotApplicableReason = excludedNotApplicableReason
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        arms = try c.decode([SolArmReport].self, forKey: .arms)
        notes = try c.decode([String].self, forKey: .notes)
        excludedNotApplicableReason = try c.decodeIfPresent(String.self, forKey: .excludedNotApplicableReason)
    }

    static func parse(_ value: Any) -> SolComparisonReport? {
        guard JSONSerialization.isValidJSONObject(value),
              let data = try? JSONSerialization.data(withJSONObject: value)
        else { return nil }
        return parse(data: data)
    }

    static func parse(data: Data) -> SolComparisonReport? {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try? decoder.decode(SolComparisonReport.self, from: data)
    }
}

struct ExperimentOutcomesQuery: Equatable, Sendable {
    var experiment: String?
    var sinceEpochS: Int64?
    var untilEpochS: Int64?
    var reachedStage: Bool = false
}

/// Last engine-supplied experiment registry roster, kept independent of
/// per-experiment outcome requests so selection, range, driver, or cohort
/// refreshes and per-key failures do not clear the Experiments picker.
struct ExperimentRegistryState: Equatable, Sendable {
    var entries: [ExperimentListEntry]?
    var masterSwitchOn: Bool?
    /// Error from a registry fetch when no roster is held. Per-experiment
    /// outcome failures remain on `ExperimentOutcomesSessionState`.
    var error: String?

    mutating func receive(_ report: ExperimentOutcomesReport) {
        entries = report.experiments
        masterSwitchOn = report.masterSwitchOn
        error = nil
    }

    mutating func receiveFailure(_ message: String) {
        if entries == nil {
            error = message
        }
    }

    mutating func clearError() {
        error = nil
    }
}

typealias ExperimentOutcomesSessionState = UsageRequestState<ExperimentOutcomesReport>
typealias SolComparisonSessionState = UsageRequestState<SolComparisonReport>
