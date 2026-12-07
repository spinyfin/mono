import Foundation

/// Whether a smaller or larger value is an improvement for a PR-family
/// outcome metric. Declared next to each metric in ``FamilyOutcomeMetric``
/// so a new row cannot ship without a direction.
enum OutcomeMetricBetterWhen: Equatable, Sendable {
    case lower
    case higher

    /// Classify a *displayed* signed delta. Unknown, omitted, and exactly
    /// zero (no leading `+`/`-` on the formatted text) stay neutral so the
    /// colour always agrees with the displayed number.
    func tone(displayedDelta: TokenUsageFormatter.Figure?) -> OutcomeDeltaTone {
        guard let displayedDelta, !displayedDelta.isUnknown else {
            return .neutral
        }
        if displayedDelta.text.hasPrefix("+") {
            return self == .higher ? .better : .worse
        }
        if displayedDelta.text.hasPrefix("-") {
            return self == .lower ? .better : .worse
        }
        return .neutral
    }
}

/// Visual and spoken evaluation of a treatment-minus-control delta.
enum OutcomeDeltaTone: Equatable, Sendable {
    case better
    case worse
    case neutral

    /// Spoken cue paired with the signed number. `nil` when colour is not applied.
    var accessibilityWord: String? {
        switch self {
        case .better: return "better"
        case .worse: return "worse"
        case .neutral: return nil
        }
    }
}

/// One PR-family outcome row. The exhaustive `betterWhen` switch is the
/// single place a new metric must declare whether lower or higher is better.
enum FamilyOutcomeMetric: String, CaseIterable, Equatable, Sendable {
    case estimatedUsdPerFinishedFamily = "outcome-estimated-usd-per-family"
    case medianEstimatedUsdPerFinishedFamily = "outcome-estimated-usd-per-family-median"
    case trimmedMeanEstimatedUsdPerFinishedFamily = "outcome-estimated-usd-per-family-trimmed"
    case tokensPerFinishedFamily = "outcome-tokens-per-family"
    case medianTokensPerFinishedFamily = "outcome-tokens-per-family-median"
    case trimmedMeanTokensPerFinishedFamily = "outcome-tokens-per-family-trimmed"
    case inputTokensPerFinishedFamily = "outcome-input-tokens-per-family"
    case outputTokensPerFinishedFamily = "outcome-output-tokens-per-family"
    case cacheCreationTokensPerFinishedFamily = "outcome-cache-creation-tokens-per-family"
    case cacheReadTokensPerFinishedFamily = "outcome-cache-read-tokens-per-family"
    case mergeRate = "outcome-merge-rate"
    case revisionsPerFamily = "outcome-revisions-per-family"
    case revisionsPerMergedPr = "outcome-revisions-per-merged"
    case reviewFindingsPerPr = "outcome-review-findings"
    case reviewBatchesPerPr = "outcome-review-batches"
    case ciFixLoopsPerFamily = "outcome-ci-fix-loops"
    case firstAttemptCiPassRate = "outcome-first-ci"
    case medianTimeToMerge = "outcome-time-to-merge"
    case postMergeFollowupsPerMergedPr = "outcome-post-merge-followups"

    var rowId: String { rawValue }

    var title: String {
        switch self {
        case .estimatedUsdPerFinishedFamily: return "Estimated cost per finished family"
        case .medianEstimatedUsdPerFinishedFamily: return "Estimated cost per finished family (median)"
        case .trimmedMeanEstimatedUsdPerFinishedFamily: return "Estimated cost per finished family (trimmed mean)"
        case .tokensPerFinishedFamily: return "Tokens per finished family"
        case .medianTokensPerFinishedFamily: return "Tokens per finished family (median)"
        case .trimmedMeanTokensPerFinishedFamily: return "Tokens per finished family (trimmed mean)"
        case .inputTokensPerFinishedFamily: return "Input tokens per finished family"
        case .outputTokensPerFinishedFamily: return "Output tokens per finished family"
        case .cacheCreationTokensPerFinishedFamily: return "Cache-creation tokens per finished family"
        case .cacheReadTokensPerFinishedFamily: return "Cache-read tokens per finished family"
        case .mergeRate: return "Merge rate"
        case .revisionsPerFamily: return "Revisions per family"
        case .revisionsPerMergedPr: return "Revisions per merged PR"
        case .reviewFindingsPerPr: return "Review findings per PR"
        case .reviewBatchesPerPr: return "Review batches per PR"
        case .ciFixLoopsPerFamily: return "CI-fix loops per family"
        case .firstAttemptCiPassRate: return "First-attempt CI pass rate"
        case .medianTimeToMerge: return "Median time to merge"
        case .postMergeFollowupsPerMergedPr: return "Post-merge follow-ups / merged PR"
        }
    }

    var detail: String? {
        switch self {
        case .estimatedUsdPerFinishedFamily:
            return "API-equivalent list-price estimate over fully priced merged families; not billing"
        case .medianEstimatedUsdPerFinishedFamily:
            return "Median of the same per-family list-price estimates"
        case .trimmedMeanEstimatedUsdPerFinishedFamily:
            return "Mean after trimming 10% from each tail of the per-family estimates"
        case .tokensPerFinishedFamily:
            return "Mean tokens over fully measured merged families (revisions included)"
        case .medianTokensPerFinishedFamily:
            return "Median over fully measured merged families"
        case .trimmedMeanTokensPerFinishedFamily:
            return "Mean after trimming 10% from each tail (plain mean below ten families)"
        case .inputTokensPerFinishedFamily:
            return "Mean input tokens over merged families whose every run recorded input tokens"
        case .outputTokensPerFinishedFamily:
            return "Mean output tokens over merged families whose every run recorded output tokens"
        case .cacheCreationTokensPerFinishedFamily:
            return "Mean cache-creation tokens over merged families whose every run recorded cache writes"
        case .cacheReadTokensPerFinishedFamily:
            return "Mean cache-read tokens over merged families whose every run recorded cache reads"
        case .revisionsPerFamily:
            return "Mean revisions across all families (open and merged)"
        case .medianTimeToMerge:
            return "First launch to merge over merged families"
        case .mergeRate, .revisionsPerMergedPr, .reviewFindingsPerPr, .reviewBatchesPerPr,
             .ciFixLoopsPerFamily, .firstAttemptCiPassRate, .postMergeFollowupsPerMergedPr:
            return nil
        }
    }

    var betterWhen: OutcomeMetricBetterWhen {
        switch self {
        case .mergeRate, .firstAttemptCiPassRate:
            return .higher
        case .estimatedUsdPerFinishedFamily, .medianEstimatedUsdPerFinishedFamily,
             .trimmedMeanEstimatedUsdPerFinishedFamily,
             .tokensPerFinishedFamily, .medianTokensPerFinishedFamily, .trimmedMeanTokensPerFinishedFamily,
             .inputTokensPerFinishedFamily, .outputTokensPerFinishedFamily,
             .cacheCreationTokensPerFinishedFamily, .cacheReadTokensPerFinishedFamily,
             .revisionsPerFamily, .revisionsPerMergedPr, .reviewFindingsPerPr, .reviewBatchesPerPr,
             .ciFixLoopsPerFamily, .medianTimeToMerge, .postMergeFollowupsPerMergedPr:
            return .lower
        }
    }

    func figure(
        from metrics: FamilyOutcomeMetrics?,
        reasons: OutcomeUnknownReasons
    ) -> TokenUsageFormatter.Figure {
        switch self {
        case .estimatedUsdPerFinishedFamily:
            return TokenUsageFormatter.estimatedUsdPerFamily(
                metrics?.estimatedUsdPerMergedFamily,
                unpricedRuns: metrics?.unpricedRuns ?? 0,
                unpricedMerged: metrics?.mergedFamiliesCostUnpriced ?? 0,
                unknownReason: reasons.noMerged
            )
        case .medianEstimatedUsdPerFinishedFamily:
            return TokenUsageFormatter.estimatedUsdPerFamily(
                metrics?.medianEstimatedUsdPerMergedFamily,
                unpricedRuns: metrics?.unpricedRuns ?? 0,
                unpricedMerged: metrics?.mergedFamiliesCostUnpriced ?? 0,
                unknownReason: reasons.noMerged
            )
        case .trimmedMeanEstimatedUsdPerFinishedFamily:
            return TokenUsageFormatter.estimatedUsdPerFamily(
                metrics?.trimmedMeanEstimatedUsdPerMergedFamily,
                unpricedRuns: metrics?.unpricedRuns ?? 0,
                unpricedMerged: metrics?.mergedFamiliesCostUnpriced ?? 0,
                unknownReason: reasons.noMerged
            )
        case .tokensPerFinishedFamily:
            return TokenUsageFormatter.tokensPerFamily(
                metrics?.tokensPerMergedFamily,
                unmeasuredMerged: metrics?.mergedFamiliesTokensUnmeasured ?? 0,
                unknownReason: reasons.noMerged
            )
        case .medianTokensPerFinishedFamily:
            return TokenUsageFormatter.tokensPerFamily(
                metrics?.medianTokensPerMergedFamily,
                unmeasuredMerged: metrics?.mergedFamiliesTokensUnmeasured ?? 0,
                unknownReason: reasons.noMerged
            )
        case .trimmedMeanTokensPerFinishedFamily:
            return TokenUsageFormatter.tokensPerFamily(
                metrics?.trimmedMeanTokensPerMergedFamily,
                unmeasuredMerged: metrics?.mergedFamiliesTokensUnmeasured ?? 0,
                unknownReason: reasons.noMerged
            )
        case .inputTokensPerFinishedFamily:
            return TokenUsageFormatter.tokensPerFamily(
                metrics?.inputTokensPerMergedFamily,
                unmeasuredMerged: metrics?.mergedFamiliesInputTokensUnmeasured ?? 0,
                unknownReason: reasons.noMerged
            )
        case .outputTokensPerFinishedFamily:
            return TokenUsageFormatter.tokensPerFamily(
                metrics?.outputTokensPerMergedFamily,
                unmeasuredMerged: metrics?.mergedFamiliesOutputTokensUnmeasured ?? 0,
                unknownReason: reasons.noMerged
            )
        case .cacheCreationTokensPerFinishedFamily:
            return TokenUsageFormatter.tokensPerFamily(
                metrics?.cacheCreationTokensPerMergedFamily,
                unmeasuredMerged: metrics?.mergedFamiliesCacheCreationTokensUnmeasured ?? 0,
                unknownReason: reasons.noMerged
            )
        case .cacheReadTokensPerFinishedFamily:
            return TokenUsageFormatter.tokensPerFamily(
                metrics?.cacheReadTokensPerMergedFamily,
                unmeasuredMerged: metrics?.mergedFamiliesCacheReadTokensUnmeasured ?? 0,
                unknownReason: reasons.noMerged
            )
        case .mergeRate:
            return TokenUsageFormatter.ratePercent(
                metrics?.mergeRate,
                numerator: metrics?.mergedFamilies,
                denominator: metrics?.families,
                unknownReason: reasons.noFamilies
            )
        case .revisionsPerFamily:
            return TokenUsageFormatter.averageRatio(
                metrics?.revisionsPerFamily,
                annotation: metrics.map { "\($0.revisions) rev" },
                unknownReason: reasons.noFamilies
            )
        case .revisionsPerMergedPr:
            return TokenUsageFormatter.averageRatio(
                metrics?.revisionsPerMergedPr,
                annotation: metrics.map { "\($0.revisionsBeforeMerge) rev" },
                unknownReason: reasons.noMerged
            )
        case .reviewFindingsPerPr:
            return TokenUsageFormatter.averageRatio(
                metrics?.reviewFindingsPerPr,
                annotation: metrics.map { "\($0.reviewFindings) total" },
                unknownReason: reasons.noFamilies
            )
        case .reviewBatchesPerPr:
            return TokenUsageFormatter.averageRatio(
                metrics?.reviewBatchesPerPr,
                annotation: metrics.map { "\($0.reviewBatches) total" },
                unknownReason: reasons.noFamilies
            )
        case .ciFixLoopsPerFamily:
            return TokenUsageFormatter.ciFixLoops(
                mean: metrics?.ciFixLoopsPerFamily,
                median: metrics?.medianCiFixLoopsPerFamily,
                unknownReason: reasons.noFamilies
            )
        case .firstAttemptCiPassRate:
            return TokenUsageFormatter.ratePercent(
                metrics?.firstAttemptCiPassRate,
                numerator: metrics?.firstAttemptCiPasses,
                denominator: metrics?.ciObservedFamilies,
                unknownReason: reasons.noCi
            )
        case .medianTimeToMerge:
            return TokenUsageFormatter.durationSeconds(
                metrics?.medianTimeToMergeSecs,
                unknownReason: reasons.noMerged
            )
        case .postMergeFollowupsPerMergedPr:
            return TokenUsageFormatter.averageRatio(
                metrics?.postMergeFollowupsPerMergedPr,
                annotation: metrics.map { "\($0.postMergeFollowups) total" },
                unknownReason: reasons.noMerged
            )
        }
    }

    func deltaFigure(from deltas: ExperimentOutcomeDeltas?) -> TokenUsageFormatter.Figure {
        switch self {
        case .estimatedUsdPerFinishedFamily:
            return TokenUsageFormatter.signedUsdDelta(deltas?.estimatedUsdPerMergedFamily)
        case .medianEstimatedUsdPerFinishedFamily:
            return TokenUsageFormatter.signedUsdDelta(deltas?.medianEstimatedUsdPerMergedFamily)
        case .trimmedMeanEstimatedUsdPerFinishedFamily:
            return TokenUsageFormatter.signedUsdDelta(deltas?.trimmedMeanEstimatedUsdPerMergedFamily)
        case .tokensPerFinishedFamily:
            return TokenUsageFormatter.signedTokenDelta(deltas?.tokensPerMergedFamily)
        case .medianTokensPerFinishedFamily:
            return TokenUsageFormatter.signedTokenDelta(deltas?.medianTokensPerMergedFamily)
        case .trimmedMeanTokensPerFinishedFamily:
            return TokenUsageFormatter.signedTokenDelta(deltas?.trimmedMeanTokensPerMergedFamily)
        case .inputTokensPerFinishedFamily:
            return TokenUsageFormatter.signedTokenDelta(deltas?.inputTokensPerMergedFamily)
        case .outputTokensPerFinishedFamily:
            return TokenUsageFormatter.signedTokenDelta(deltas?.outputTokensPerMergedFamily)
        case .cacheCreationTokensPerFinishedFamily:
            return TokenUsageFormatter.signedTokenDelta(deltas?.cacheCreationTokensPerMergedFamily)
        case .cacheReadTokensPerFinishedFamily:
            return TokenUsageFormatter.signedTokenDelta(deltas?.cacheReadTokensPerMergedFamily)
        case .mergeRate:
            return TokenUsageFormatter.signedPercentagePointDelta(deltas?.mergeRate)
        case .revisionsPerFamily:
            return TokenUsageFormatter.signedAverageDelta(deltas?.revisionsPerFamily)
        case .revisionsPerMergedPr:
            return TokenUsageFormatter.signedAverageDelta(deltas?.revisionsPerMergedPr)
        case .reviewFindingsPerPr:
            return TokenUsageFormatter.signedAverageDelta(deltas?.reviewFindingsPerPr)
        case .reviewBatchesPerPr:
            return TokenUsageFormatter.signedAverageDelta(deltas?.reviewBatchesPerPr)
        case .ciFixLoopsPerFamily:
            return TokenUsageFormatter.signedAverageDelta(deltas?.ciFixLoopsPerFamily)
        case .firstAttemptCiPassRate:
            return TokenUsageFormatter.signedPercentagePointDelta(deltas?.firstAttemptCiPassRate)
        case .medianTimeToMerge:
            return TokenUsageFormatter.signedDurationSecondsDelta(deltas?.medianTimeToMergeSecs)
        case .postMergeFollowupsPerMergedPr:
            return TokenUsageFormatter.signedAverageDelta(deltas?.postMergeFollowupsPerMergedPr)
        }
    }
}

struct OutcomeUnknownReasons: Equatable, Sendable {
    var noFamilies: String
    var noMerged: String
    var noCi: String

    static let experiment = OutcomeUnknownReasons(
        noFamilies: "no families",
        noMerged: "no merged families",
        noCi: "no CI observed"
    )
}
