import Foundation

/// Wire shapes for the execution-duration section of `get_token_usage_rows`
/// and `get_experiment_outcomes`. Every quantile, coverage count and
/// guardrail rate is computed by the engine. The app only decodes and
/// formats; missing values stay unknown and are never rendered as zero.

enum DurationSampleUnit: String, Codable, Hashable, Sendable {
    case execution
}

enum DurationWindowBasis: String, Codable, Hashable, Sendable {
    case executionFirstStart = "execution_first_start"
}

enum DurationMetric: String, Codable, Hashable, Sendable {
    case rawWall = "raw_wall"
    case wallExclSleep = "wall_excl_sleep"
    case wallExclSleepAndEngineDown = "wall_excl_sleep_and_engine_down"
    case completeActive = "complete_active"
    case sleepCleanActive = "sleep_clean_active"
    case censoredAge = "censored_age"
}

enum TimingQuality: String, Codable, Hashable, Sendable {
    case measured
    case partial
    case missing
    case beforeCoverage = "before_coverage"
    case discontinuity
    case queryLimit = "query_limit"
    case uncertainExit = "uncertain_exit"
}

enum ActiveSleepOverlap: String, Codable, Hashable, Sendable {
    case confirmed
    case clean
    case unknown
}

enum ActiveTimingUnknownReason: String, Codable, Hashable, Sendable {
    case absentBounds = "absent_bounds"
    case partialSleepBracket = "partial_sleep_bracket"
    case beforeCoverage = "before_coverage"
    case uncovered
    case partialCoverage = "partial_coverage"
    case discontinuity
    case queryLimit = "query_limit"
    case invalidBounds = "invalid_bounds"
    case unprovenLegacy = "unproven_legacy"
    case sumMismatch = "sum_mismatch"
}

struct DurationCoverage: Codable, Equatable, Hashable, Sendable {
    var censored: UInt32 = 0
    var eligible: UInt32 = 0
    var excluded: UInt32 = 0
    var invalid: UInt32 = 0
    var measured: UInt32 = 0
    var missing: UInt32 = 0
    var neverStarted: UInt32 = 0
    var partial: UInt32 = 0
    var pending: UInt32 = 0
    var unsupported: UInt32 = 0

    init(
        censored: UInt32 = 0,
        eligible: UInt32 = 0,
        excluded: UInt32 = 0,
        invalid: UInt32 = 0,
        measured: UInt32 = 0,
        missing: UInt32 = 0,
        neverStarted: UInt32 = 0,
        partial: UInt32 = 0,
        pending: UInt32 = 0,
        unsupported: UInt32 = 0
    ) {
        self.censored = censored
        self.eligible = eligible
        self.excluded = excluded
        self.invalid = invalid
        self.measured = measured
        self.missing = missing
        self.neverStarted = neverStarted
        self.partial = partial
        self.pending = pending
        self.unsupported = unsupported
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        censored = try c.decodeIfPresent(UInt32.self, forKey: .censored) ?? 0
        eligible = try c.decodeIfPresent(UInt32.self, forKey: .eligible) ?? 0
        excluded = try c.decodeIfPresent(UInt32.self, forKey: .excluded) ?? 0
        invalid = try c.decodeIfPresent(UInt32.self, forKey: .invalid) ?? 0
        measured = try c.decodeIfPresent(UInt32.self, forKey: .measured) ?? 0
        missing = try c.decodeIfPresent(UInt32.self, forKey: .missing) ?? 0
        neverStarted = try c.decodeIfPresent(UInt32.self, forKey: .neverStarted) ?? 0
        partial = try c.decodeIfPresent(UInt32.self, forKey: .partial) ?? 0
        pending = try c.decodeIfPresent(UInt32.self, forKey: .pending) ?? 0
        unsupported = try c.decodeIfPresent(UInt32.self, forKey: .unsupported) ?? 0
    }
}

struct DurationCaveatCount: Codable, Equatable, Hashable, Sendable {
    var code: String
    var executions: UInt32
}

struct DurationStatistic: Codable, Equatable, Hashable, Sendable {
    var coverage: DurationCoverage
    var metric: DurationMetric
    var meanMs: Double?
    var medianMs: Double?
    var p90Ms: Double?
    var partialSumMs: Int64?
    var sumMs: Int64?

    init(
        coverage: DurationCoverage = DurationCoverage(),
        metric: DurationMetric,
        meanMs: Double? = nil,
        medianMs: Double? = nil,
        p90Ms: Double? = nil,
        partialSumMs: Int64? = nil,
        sumMs: Int64? = nil
    ) {
        self.coverage = coverage
        self.metric = metric
        self.meanMs = meanMs
        self.medianMs = medianMs
        self.p90Ms = p90Ms
        self.partialSumMs = partialSumMs
        self.sumMs = sumMs
    }
}

struct ExecutionDurationOutcome: Codable, Equatable, Hashable, Sendable {
    var endReason: String
    var endReasonLabel: String
    var status: String
    var executions: UInt32
    var wall: DurationStatistic
}

struct DurationCorrection: Codable, Equatable, Hashable, Sendable {
    var quality: TimingQuality
    var pointMs: UInt64?
    var lowerBoundMs: UInt64?
    var upperBoundMs: UInt64?
}

struct ExecutionDurationTiming: Codable, Equatable, Hashable, Sendable {
    var hostId: String
    var coverageStartEpochS: Int64?
    var coveredMs: UInt64
    var uncoveredMs: UInt64
    var resolutionMs: UInt64
    var wallExclSleep: DurationCorrection
    var wallExclSleepAndEngineDown: DurationCorrection
    var engineUnavailableMinMs: UInt64?
    var engineUnavailableMaxMs: UInt64?
}

struct ExecutionActiveTiming: Codable, Equatable, Hashable, Sendable {
    var complete: Bool = false
    var sleepClean: Bool = false
    var sleepOverlap: ActiveSleepOverlap = .unknown
    var subagentsIncomplete: Bool = false
    var turnsAbsentBounds: UInt32 = 0
    var turnsIncomplete: UInt32 = 0
    var turnsMeasured: UInt32 = 0
    var turnsNested: UInt32 = 0
    var turnsPartialSleepBracket: UInt32 = 0
    var turnsSleepClean: UInt32 = 0
    var turnsSleepOverlapConfirmed: UInt32 = 0
    var turnsSleepOverlapUnknown: UInt32 = 0
    var unknownReasons: [ActiveTimingUnknownReason] = []
    var rawActiveMs: Int64?

    init(
        complete: Bool = false,
        sleepClean: Bool = false,
        sleepOverlap: ActiveSleepOverlap = .unknown,
        subagentsIncomplete: Bool = false,
        turnsAbsentBounds: UInt32 = 0,
        turnsIncomplete: UInt32 = 0,
        turnsMeasured: UInt32 = 0,
        turnsNested: UInt32 = 0,
        turnsPartialSleepBracket: UInt32 = 0,
        turnsSleepClean: UInt32 = 0,
        turnsSleepOverlapConfirmed: UInt32 = 0,
        turnsSleepOverlapUnknown: UInt32 = 0,
        unknownReasons: [ActiveTimingUnknownReason] = [],
        rawActiveMs: Int64? = nil
    ) {
        self.complete = complete
        self.sleepClean = sleepClean
        self.sleepOverlap = sleepOverlap
        self.subagentsIncomplete = subagentsIncomplete
        self.turnsAbsentBounds = turnsAbsentBounds
        self.turnsIncomplete = turnsIncomplete
        self.turnsMeasured = turnsMeasured
        self.turnsNested = turnsNested
        self.turnsPartialSleepBracket = turnsPartialSleepBracket
        self.turnsSleepClean = turnsSleepClean
        self.turnsSleepOverlapConfirmed = turnsSleepOverlapConfirmed
        self.turnsSleepOverlapUnknown = turnsSleepOverlapUnknown
        self.unknownReasons = unknownReasons
        self.rawActiveMs = rawActiveMs
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        complete = try c.decodeIfPresent(Bool.self, forKey: .complete) ?? false
        sleepClean = try c.decodeIfPresent(Bool.self, forKey: .sleepClean) ?? false
        sleepOverlap = try c.decodeIfPresent(ActiveSleepOverlap.self, forKey: .sleepOverlap) ?? .unknown
        subagentsIncomplete = try c.decodeIfPresent(Bool.self, forKey: .subagentsIncomplete) ?? false
        turnsAbsentBounds = try c.decodeIfPresent(UInt32.self, forKey: .turnsAbsentBounds) ?? 0
        turnsIncomplete = try c.decodeIfPresent(UInt32.self, forKey: .turnsIncomplete) ?? 0
        turnsMeasured = try c.decodeIfPresent(UInt32.self, forKey: .turnsMeasured) ?? 0
        turnsNested = try c.decodeIfPresent(UInt32.self, forKey: .turnsNested) ?? 0
        turnsPartialSleepBracket = try c.decodeIfPresent(UInt32.self, forKey: .turnsPartialSleepBracket) ?? 0
        turnsSleepClean = try c.decodeIfPresent(UInt32.self, forKey: .turnsSleepClean) ?? 0
        turnsSleepOverlapConfirmed = try c.decodeIfPresent(UInt32.self, forKey: .turnsSleepOverlapConfirmed) ?? 0
        turnsSleepOverlapUnknown = try c.decodeIfPresent(UInt32.self, forKey: .turnsSleepOverlapUnknown) ?? 0
        unknownReasons = try c.decodeIfPresent([ActiveTimingUnknownReason].self, forKey: .unknownReasons) ?? []
        rawActiveMs = try c.decodeIfPresent(Int64.self, forKey: .rawActiveMs)
    }
}

struct ExecutionDurationTimingRow: Codable, Equatable, Hashable, Sendable {
    var executionId: String
    var executionWallMs: Int64
    var timing: ExecutionDurationTiming
    var activeTiming: ExecutionActiveTiming?
}

struct ActiveTimingSummary: Codable, Equatable, Hashable, Sendable {
    var completeActiveExcludedFromSleepClean: UInt32 = 0
    var executionsIncompleteTurns: UInt32 = 0
    var executionsSleepClean: UInt32 = 0
    var executionsSleepOverlapConfirmed: UInt32 = 0
    var executionsSleepOverlapUnknown: UInt32 = 0
    var executionsUnprovenCompleteness: UInt32 = 0
    var executionsWithNestedTurns: UInt32 = 0
    var turnsAbsentBounds: UInt32 = 0
    var turnsIncomplete: UInt32 = 0
    var turnsMeasured: UInt32 = 0
    var turnsNested: UInt32 = 0
    var turnsPartialSleepBracket: UInt32 = 0
    var turnsSleepClean: UInt32 = 0
    var turnsSleepOverlapConfirmed: UInt32 = 0
    var turnsSleepOverlapUnknown: UInt32 = 0

    init(
        completeActiveExcludedFromSleepClean: UInt32 = 0,
        executionsIncompleteTurns: UInt32 = 0,
        executionsSleepClean: UInt32 = 0,
        executionsSleepOverlapConfirmed: UInt32 = 0,
        executionsSleepOverlapUnknown: UInt32 = 0,
        executionsUnprovenCompleteness: UInt32 = 0,
        executionsWithNestedTurns: UInt32 = 0,
        turnsAbsentBounds: UInt32 = 0,
        turnsIncomplete: UInt32 = 0,
        turnsMeasured: UInt32 = 0,
        turnsNested: UInt32 = 0,
        turnsPartialSleepBracket: UInt32 = 0,
        turnsSleepClean: UInt32 = 0,
        turnsSleepOverlapConfirmed: UInt32 = 0,
        turnsSleepOverlapUnknown: UInt32 = 0
    ) {
        self.completeActiveExcludedFromSleepClean = completeActiveExcludedFromSleepClean
        self.executionsIncompleteTurns = executionsIncompleteTurns
        self.executionsSleepClean = executionsSleepClean
        self.executionsSleepOverlapConfirmed = executionsSleepOverlapConfirmed
        self.executionsSleepOverlapUnknown = executionsSleepOverlapUnknown
        self.executionsUnprovenCompleteness = executionsUnprovenCompleteness
        self.executionsWithNestedTurns = executionsWithNestedTurns
        self.turnsAbsentBounds = turnsAbsentBounds
        self.turnsIncomplete = turnsIncomplete
        self.turnsMeasured = turnsMeasured
        self.turnsNested = turnsNested
        self.turnsPartialSleepBracket = turnsPartialSleepBracket
        self.turnsSleepClean = turnsSleepClean
        self.turnsSleepOverlapConfirmed = turnsSleepOverlapConfirmed
        self.turnsSleepOverlapUnknown = turnsSleepOverlapUnknown
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        completeActiveExcludedFromSleepClean = try c.decodeIfPresent(UInt32.self, forKey: .completeActiveExcludedFromSleepClean) ?? 0
        executionsIncompleteTurns = try c.decodeIfPresent(UInt32.self, forKey: .executionsIncompleteTurns) ?? 0
        executionsSleepClean = try c.decodeIfPresent(UInt32.self, forKey: .executionsSleepClean) ?? 0
        executionsSleepOverlapConfirmed = try c.decodeIfPresent(UInt32.self, forKey: .executionsSleepOverlapConfirmed) ?? 0
        executionsSleepOverlapUnknown = try c.decodeIfPresent(UInt32.self, forKey: .executionsSleepOverlapUnknown) ?? 0
        executionsUnprovenCompleteness = try c.decodeIfPresent(UInt32.self, forKey: .executionsUnprovenCompleteness) ?? 0
        executionsWithNestedTurns = try c.decodeIfPresent(UInt32.self, forKey: .executionsWithNestedTurns) ?? 0
        turnsAbsentBounds = try c.decodeIfPresent(UInt32.self, forKey: .turnsAbsentBounds) ?? 0
        turnsIncomplete = try c.decodeIfPresent(UInt32.self, forKey: .turnsIncomplete) ?? 0
        turnsMeasured = try c.decodeIfPresent(UInt32.self, forKey: .turnsMeasured) ?? 0
        turnsNested = try c.decodeIfPresent(UInt32.self, forKey: .turnsNested) ?? 0
        turnsPartialSleepBracket = try c.decodeIfPresent(UInt32.self, forKey: .turnsPartialSleepBracket) ?? 0
        turnsSleepClean = try c.decodeIfPresent(UInt32.self, forKey: .turnsSleepClean) ?? 0
        turnsSleepOverlapConfirmed = try c.decodeIfPresent(UInt32.self, forKey: .turnsSleepOverlapConfirmed) ?? 0
        turnsSleepOverlapUnknown = try c.decodeIfPresent(UInt32.self, forKey: .turnsSleepOverlapUnknown) ?? 0
    }
}

struct ExecutionDurationGroup: Codable, Equatable, Hashable, Sendable {
    var completeActive: DurationStatistic
    var driver: String
    var driverSource: DriverSource
    var executionKind: String
    var experimentArm: String
    var pipelineStage: String
    var wall: DurationStatistic
    var wallExclHostSleep: DurationStatistic?
    var wallExclSleepAndEngineDown: DurationStatistic?
    var sleepCleanActive: DurationStatistic?
    var activeTiming: ActiveTimingSummary?
    var driverLabel: String?
    var outcomes: [ExecutionDurationOutcome]

    init(
        completeActive: DurationStatistic,
        driver: String,
        driverSource: DriverSource = .launchTuple,
        executionKind: String,
        experimentArm: String,
        pipelineStage: String,
        wall: DurationStatistic,
        wallExclHostSleep: DurationStatistic? = nil,
        wallExclSleepAndEngineDown: DurationStatistic? = nil,
        sleepCleanActive: DurationStatistic? = nil,
        activeTiming: ActiveTimingSummary? = nil,
        driverLabel: String? = nil,
        outcomes: [ExecutionDurationOutcome] = []
    ) {
        self.completeActive = completeActive
        self.driver = driver
        self.driverSource = driverSource
        self.executionKind = executionKind
        self.experimentArm = experimentArm
        self.pipelineStage = pipelineStage
        self.wall = wall
        self.wallExclHostSleep = wallExclHostSleep
        self.wallExclSleepAndEngineDown = wallExclSleepAndEngineDown
        self.sleepCleanActive = sleepCleanActive
        self.activeTiming = activeTiming
        self.driverLabel = driverLabel
        self.outcomes = outcomes
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        completeActive = try c.decode(DurationStatistic.self, forKey: .completeActive)
        driver = try c.decode(String.self, forKey: .driver)
        driverSource = try c.decode(DriverSource.self, forKey: .driverSource)
        executionKind = try c.decode(String.self, forKey: .executionKind)
        experimentArm = try c.decode(String.self, forKey: .experimentArm)
        pipelineStage = try c.decode(String.self, forKey: .pipelineStage)
        wall = try c.decode(DurationStatistic.self, forKey: .wall)
        wallExclHostSleep = try c.decodeIfPresent(DurationStatistic.self, forKey: .wallExclHostSleep)
        wallExclSleepAndEngineDown = try c.decodeIfPresent(DurationStatistic.self, forKey: .wallExclSleepAndEngineDown)
        sleepCleanActive = try c.decodeIfPresent(DurationStatistic.self, forKey: .sleepCleanActive)
        activeTiming = try c.decodeIfPresent(ActiveTimingSummary.self, forKey: .activeTiming)
        driverLabel = try c.decodeIfPresent(String.self, forKey: .driverLabel)
        outcomes = try c.decodeIfPresent([ExecutionDurationOutcome].self, forKey: .outcomes) ?? []
    }

    /// Engine-reported metrics in display order. Optional corrected figures
    /// appear only when the engine sent them.
    var statistics: [DurationStatistic] {
        [wall, completeActive]
            + [wallExclHostSleep, wallExclSleepAndEngineDown, sleepCleanActive].compactMap { $0 }
    }

    var displayDriver: String {
        if let driverLabel, !driverLabel.isEmpty { return driverLabel }
        switch driverSource {
        case .resolved: return "not recorded (inferred from routing)"
        case .unknown: return "not recorded (unknown)"
        case .launchTuple: return driver
        }
    }
}

struct ExecutionDurationReport: Codable, Equatable, Hashable, Sendable {
    var asOfEpochS: Int64
    var completeActive: DurationStatistic
    var sampleUnit: DurationSampleUnit
    var wall: DurationStatistic
    var windowBasis: DurationWindowBasis
    var caveats: [DurationCaveatCount]
    var censoredAge: DurationStatistic
    var groups: [ExecutionDurationGroup]
    var notes: [UsageNote]
    var outcomes: [ExecutionDurationOutcome]
    var unavailableReason: String?
    var wallExclHostSleep: DurationStatistic?
    var wallExclSleepAndEngineDown: DurationStatistic?
    var sleepCleanActive: DurationStatistic?
    var activeTiming: ActiveTimingSummary?
    var hostTimingSinceEpochS: Int64?
    var timing: [ExecutionDurationTimingRow]
    /// Set when `timing` was cut short: how many rows there were.
    var timingTotal: UInt32? = nil

    init(
        asOfEpochS: Int64,
        completeActive: DurationStatistic,
        sampleUnit: DurationSampleUnit = .execution,
        wall: DurationStatistic,
        windowBasis: DurationWindowBasis = .executionFirstStart,
        caveats: [DurationCaveatCount] = [],
        censoredAge: DurationStatistic,
        groups: [ExecutionDurationGroup] = [],
        notes: [UsageNote] = [],
        outcomes: [ExecutionDurationOutcome] = [],
        unavailableReason: String? = nil,
        wallExclHostSleep: DurationStatistic? = nil,
        wallExclSleepAndEngineDown: DurationStatistic? = nil,
        sleepCleanActive: DurationStatistic? = nil,
        activeTiming: ActiveTimingSummary? = nil,
        hostTimingSinceEpochS: Int64? = nil,
        timing: [ExecutionDurationTimingRow] = []
    ) {
        self.asOfEpochS = asOfEpochS
        self.completeActive = completeActive
        self.sampleUnit = sampleUnit
        self.wall = wall
        self.windowBasis = windowBasis
        self.caveats = caveats
        self.censoredAge = censoredAge
        self.groups = groups
        self.notes = notes
        self.outcomes = outcomes
        self.unavailableReason = unavailableReason
        self.wallExclHostSleep = wallExclHostSleep
        self.wallExclSleepAndEngineDown = wallExclSleepAndEngineDown
        self.sleepCleanActive = sleepCleanActive
        self.activeTiming = activeTiming
        self.hostTimingSinceEpochS = hostTimingSinceEpochS
        self.timing = timing
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        asOfEpochS = try c.decode(Int64.self, forKey: .asOfEpochS)
        completeActive = try c.decode(DurationStatistic.self, forKey: .completeActive)
        sampleUnit = try c.decodeIfPresent(DurationSampleUnit.self, forKey: .sampleUnit) ?? .execution
        wall = try c.decode(DurationStatistic.self, forKey: .wall)
        windowBasis = try c.decodeIfPresent(DurationWindowBasis.self, forKey: .windowBasis) ?? .executionFirstStart
        caveats = try c.decodeIfPresent([DurationCaveatCount].self, forKey: .caveats) ?? []
        censoredAge = try c.decode(DurationStatistic.self, forKey: .censoredAge)
        groups = try c.decodeIfPresent([ExecutionDurationGroup].self, forKey: .groups) ?? []
        notes = try c.decodeIfPresent([UsageNote].self, forKey: .notes) ?? []
        outcomes = try c.decodeIfPresent([ExecutionDurationOutcome].self, forKey: .outcomes) ?? []
        unavailableReason = try c.decodeIfPresent(String.self, forKey: .unavailableReason)
        wallExclHostSleep = try c.decodeIfPresent(DurationStatistic.self, forKey: .wallExclHostSleep)
        wallExclSleepAndEngineDown = try c.decodeIfPresent(DurationStatistic.self, forKey: .wallExclSleepAndEngineDown)
        sleepCleanActive = try c.decodeIfPresent(DurationStatistic.self, forKey: .sleepCleanActive)
        activeTiming = try c.decodeIfPresent(ActiveTimingSummary.self, forKey: .activeTiming)
        hostTimingSinceEpochS = try c.decodeIfPresent(Int64.self, forKey: .hostTimingSinceEpochS)
        timing = try c.decodeIfPresent([ExecutionDurationTimingRow].self, forKey: .timing) ?? []
        timingTotal = try c.decodeIfPresent(UInt32.self, forKey: .timingTotal)
    }
}

struct ExecutionGuardrailCounts: Codable, Equatable, Hashable, Sendable {
    var cleanupFailures: UInt64 = 0
    var executionsReaped: UInt64 = 0
    var executionsWaitExpired: UInt64 = 0
    var staleReaps: UInt64 = 0
    var waitsDeclared: UInt64 = 0
    var waitsExpired: UInt64 = 0

    init(
        cleanupFailures: UInt64 = 0,
        executionsReaped: UInt64 = 0,
        executionsWaitExpired: UInt64 = 0,
        staleReaps: UInt64 = 0,
        waitsDeclared: UInt64 = 0,
        waitsExpired: UInt64 = 0
    ) {
        self.cleanupFailures = cleanupFailures
        self.executionsReaped = executionsReaped
        self.executionsWaitExpired = executionsWaitExpired
        self.staleReaps = staleReaps
        self.waitsDeclared = waitsDeclared
        self.waitsExpired = waitsExpired
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        cleanupFailures = try c.decodeIfPresent(UInt64.self, forKey: .cleanupFailures) ?? 0
        executionsReaped = try c.decodeIfPresent(UInt64.self, forKey: .executionsReaped) ?? 0
        executionsWaitExpired = try c.decodeIfPresent(UInt64.self, forKey: .executionsWaitExpired) ?? 0
        staleReaps = try c.decodeIfPresent(UInt64.self, forKey: .staleReaps) ?? 0
        waitsDeclared = try c.decodeIfPresent(UInt64.self, forKey: .waitsDeclared) ?? 0
        waitsExpired = try c.decodeIfPresent(UInt64.self, forKey: .waitsExpired) ?? 0
    }
}

struct ExecutionGuardrailStats: Codable, Equatable, Hashable, Sendable {
    var covered: ExecutionGuardrailCounts = ExecutionGuardrailCounts()
    var instrumentedExecutions: UInt64 = 0
    var observed: ExecutionGuardrailCounts = ExecutionGuardrailCounts()
    var ongoingInstrumentedExecutions: UInt64 = 0
    var uninstrumentedExecutions: UInt64 = 0
    var staleReapRate: Double?
    var waitExpiredExecutionRate: Double?
    var waitExpiryRate: Double?

    init(
        covered: ExecutionGuardrailCounts = ExecutionGuardrailCounts(),
        instrumentedExecutions: UInt64 = 0,
        observed: ExecutionGuardrailCounts = ExecutionGuardrailCounts(),
        ongoingInstrumentedExecutions: UInt64 = 0,
        uninstrumentedExecutions: UInt64 = 0,
        staleReapRate: Double? = nil,
        waitExpiredExecutionRate: Double? = nil,
        waitExpiryRate: Double? = nil
    ) {
        self.covered = covered
        self.instrumentedExecutions = instrumentedExecutions
        self.observed = observed
        self.ongoingInstrumentedExecutions = ongoingInstrumentedExecutions
        self.uninstrumentedExecutions = uninstrumentedExecutions
        self.staleReapRate = staleReapRate
        self.waitExpiredExecutionRate = waitExpiredExecutionRate
        self.waitExpiryRate = waitExpiryRate
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        covered = try c.decodeIfPresent(ExecutionGuardrailCounts.self, forKey: .covered) ?? ExecutionGuardrailCounts()
        instrumentedExecutions = try c.decodeIfPresent(UInt64.self, forKey: .instrumentedExecutions) ?? 0
        observed = try c.decodeIfPresent(ExecutionGuardrailCounts.self, forKey: .observed) ?? ExecutionGuardrailCounts()
        ongoingInstrumentedExecutions = try c.decodeIfPresent(UInt64.self, forKey: .ongoingInstrumentedExecutions) ?? 0
        uninstrumentedExecutions = try c.decodeIfPresent(UInt64.self, forKey: .uninstrumentedExecutions) ?? 0
        staleReapRate = try c.decodeIfPresent(Double.self, forKey: .staleReapRate)
        waitExpiredExecutionRate = try c.decodeIfPresent(Double.self, forKey: .waitExpiredExecutionRate)
        waitExpiryRate = try c.decodeIfPresent(Double.self, forKey: .waitExpiryRate)
    }
}

struct MeasuredDurationFamilies: Codable, Equatable, Hashable, Sendable {
    var families: UInt64
    var metric: DurationMetric
}

struct ExperimentExecutionGroup: Codable, Equatable, Hashable, Sendable {
    var duration: ExecutionDurationGroup
    var guardrails: ExecutionGuardrailStats
    var measuredFamilies: [MeasuredDurationFamilies]

    var statistics: [DurationStatistic] { duration.statistics }

    func measuredFamilyCount(for metric: DurationMetric) -> UInt64 {
        measuredFamilies.first(where: { $0.metric == metric })?.families ?? 0
    }
}

struct ExperimentDurationDelta: Codable, Equatable, Hashable, Sendable {
    var driver: String
    var executionKind: String
    var metric: DurationMetric
    var pipelineStage: String
    var controlMeasuredFamilies: UInt64
    var treatmentMeasuredFamilies: UInt64
    var meanMs: Double? = nil
    var medianMs: Double? = nil
    var medianRelativeChange: Double? = nil
    var notComparableReason: String? = nil
    var p90Ms: Double? = nil
}

struct ExperimentCohortExclusion: Codable, Equatable, Hashable, Sendable {
    var reason: String
    var families: UInt64 = 0
    var executions: UInt64 = 0

    init(reason: String, families: UInt64 = 0, executions: UInt64 = 0) {
        self.reason = reason
        self.families = families
        self.executions = executions
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        reason = try c.decode(String.self, forKey: .reason)
        families = try c.decodeIfPresent(UInt64.self, forKey: .families) ?? 0
        executions = try c.decodeIfPresent(UInt64.self, forKey: .executions) ?? 0
    }
}

struct ExperimentExecutionOutcomes: Codable, Equatable, Hashable, Sendable {
    var basis: String
    var version: UInt32
    var comparisons: [ExperimentDurationDelta]
    var groups: [ExperimentExecutionGroup]
    var maxUnmeasuredShare: Double
    var minMeasuredFamilies: UInt64
    var report: ExecutionDurationReport
    var guardrailsSinceEpochS: Int64?
    var exclusions: [ExperimentCohortExclusion]

    init(
        basis: String,
        version: UInt32,
        comparisons: [ExperimentDurationDelta] = [],
        groups: [ExperimentExecutionGroup] = [],
        maxUnmeasuredShare: Double,
        minMeasuredFamilies: UInt64,
        report: ExecutionDurationReport,
        guardrailsSinceEpochS: Int64? = nil,
        exclusions: [ExperimentCohortExclusion] = []
    ) {
        self.basis = basis
        self.version = version
        self.comparisons = comparisons
        self.groups = groups
        self.maxUnmeasuredShare = maxUnmeasuredShare
        self.minMeasuredFamilies = minMeasuredFamilies
        self.report = report
        self.guardrailsSinceEpochS = guardrailsSinceEpochS
        self.exclusions = exclusions
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        basis = try c.decode(String.self, forKey: .basis)
        version = try c.decode(UInt32.self, forKey: .version)
        comparisons = try c.decodeIfPresent([ExperimentDurationDelta].self, forKey: .comparisons) ?? []
        groups = try c.decodeIfPresent([ExperimentExecutionGroup].self, forKey: .groups) ?? []
        maxUnmeasuredShare = try c.decode(Double.self, forKey: .maxUnmeasuredShare)
        minMeasuredFamilies = try c.decode(UInt64.self, forKey: .minMeasuredFamilies)
        report = try c.decode(ExecutionDurationReport.self, forKey: .report)
        guardrailsSinceEpochS = try c.decodeIfPresent(Int64.self, forKey: .guardrailsSinceEpochS)
        exclusions = try c.decodeIfPresent([ExperimentCohortExclusion].self, forKey: .exclusions) ?? []
    }
}
