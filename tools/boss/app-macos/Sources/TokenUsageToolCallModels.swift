import Foundation

/// The engine supplies these measurements and averages. Missing fields stay unknown.
struct ToolCallClassSummary: Codable, Equatable, Hashable, Sendable {
    var calls: Int64?
    var resultBytes: Int64?
}

struct ToolCallClassAverage: Codable, Equatable, Hashable, Sendable {
    var callsPerRun: Double?
    var resultBytesPerRun: Double?
}

struct RunToolCalls: Codable, Equatable, Hashable, Sendable {
    var fileRead: ToolCallClassSummary?
    var search: ToolCallClassSummary?
    var edit: ToolCallClassSummary?
    var buildOrTest: ToolCallClassSummary?
    var poll: ToolCallClassSummary?
    var wait: ToolCallClassSummary?
    var ciWatch: ToolCallClassSummary?
    var other: ToolCallClassSummary?
    var shellClassesApproximate: Bool?
    var pollRequestedYieldMs: Int64?
    var pollWallGapMs: Int64?
    var waitWallGapMs: Int64?
}

struct ToolCallStats: Codable, Equatable, Hashable, Sendable {
    var fileRead: ToolCallClassAverage?
    var search: ToolCallClassAverage?
    var edit: ToolCallClassAverage?
    var buildOrTest: ToolCallClassAverage?
    var poll: ToolCallClassAverage?
    var wait: ToolCallClassAverage?
    var ciWatch: ToolCallClassAverage?
    var other: ToolCallClassAverage?
    var shellClassesApproximate: Bool?
    var runsWithToolCalls: UInt32?
    var pollRequestedYieldMsPerRun: Double?
    var pollWallGapMsPerRun: Double?
    var waitWallGapMsPerRun: Double?
}

enum UsageToolClass: String, CaseIterable, Identifiable {
    case fileRead, search, edit, buildOrTest, poll, wait, ciWatch, other

    var id: Self { self }
    var title: String {
        switch self {
        case .fileRead: return "Reads"
        case .search: return "Searches"
        case .edit: return "Edits"
        case .buildOrTest: return "Build / test"
        case .poll: return "Polls"
        case .wait: return "Waits"
        case .ciWatch: return "CI watches"
        case .other: return "Other"
        }
    }

    var runKey: KeyPath<RunToolCalls, ToolCallClassSummary?> {
        switch self {
        case .fileRead: return \.fileRead
        case .search: return \.search
        case .edit: return \.edit
        case .buildOrTest: return \.buildOrTest
        case .poll: return \.poll
        case .wait: return \.wait
        case .ciWatch: return \.ciWatch
        case .other: return \.other
        }
    }

    var averageKey: KeyPath<ToolCallStats, ToolCallClassAverage?> {
        switch self {
        case .fileRead: return \.fileRead
        case .search: return \.search
        case .edit: return \.edit
        case .buildOrTest: return \.buildOrTest
        case .poll: return \.poll
        case .wait: return \.wait
        case .ciWatch: return \.ciWatch
        case .other: return \.other
        }
    }
}

enum TokenUsageColumnSet: String, CaseIterable, Identifiable {
    case tokens = "Tokens and context"
    case toolCounts = "Tool calls"
    case toolBytes = "Tool result bytes"
    case toolTime = "Poll and wait time"

    var id: Self { self }
}

extension TokenUsageTableNode {
    func toolValue(_ tool: UsageToolClass, bytes: Bool) -> Double? {
        if kind == .run {
            let summary = runToolCalls?[keyPath: tool.runKey]
            return (bytes ? summary?.resultBytes : summary?.calls).map(Double.init)
        }
        let average = toolCalls?[keyPath: tool.averageKey]
        return bytes ? average?.resultBytesPerRun : average?.callsPerRun
    }

    var toolClassesApproximate: Bool {
        (kind == .run ? runToolCalls?.shellClassesApproximate : toolCalls?.shellClassesApproximate) == true
    }

    var toolPollYield: Double? {
        kind == .run ? runToolCalls?.pollRequestedYieldMs.map(Double.init) : toolCalls?.pollRequestedYieldMsPerRun
    }

    var toolPollGap: Double? {
        kind == .run ? runToolCalls?.pollWallGapMs.map(Double.init) : toolCalls?.pollWallGapMsPerRun
    }

    var toolWaitGap: Double? {
        kind == .run ? runToolCalls?.waitWallGapMs.map(Double.init) : toolCalls?.waitWallGapMsPerRun
    }
}

extension TokenUsageFormatter {
    static func toolFigure(_ value: Double?, unit: String = "", approximate: Bool = false) -> String {
        guard let value, value.isFinite else { return "unknown" }
        let number = value.formatted(.number.precision(.fractionLength(0...2)))
        return number + unit + (approximate ? " ≈" : "")
    }

    static func toolDuration(_ ms: Double?, approximate: Bool = false) -> String {
        toolFigure(ms.map { $0 / 1_000 }, unit: " s", approximate: approximate)
    }
}
