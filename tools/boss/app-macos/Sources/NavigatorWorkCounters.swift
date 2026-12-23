import os

/// Main-thread work done while navigating, counted so a hosted test can put a
/// bound on each interaction. Like `UIUpdateCounters`, a call site costs one
/// unfair-lock increment.
enum NavigatorWork: Int, CaseIterable, Sendable {
    case navigatorBody, rowBody, detailBody, activityBody, agentBody, attentionBody, reviewBody, historyBody, detailComponentBody
    case sectionDerivation, chromeComparison, rowComparison
    case taskIndexBuild, deferredIndexBuild
    case projectScanStep, revisionScanStep
    case boardLayoutBuild, cardRefresh
    case modelPublish, presentationFlush
    /// Full `NavigatorDetailValue` builds (family scan, tabs, attention).
    case detailValueBuild
    /// `navigatorFamily(of:)` calls, each a copying pass over every task.
    case familyScan
}

final class NavigatorWorkCounters: Sendable {
    static let shared = NavigatorWorkCounters()

    private let counts = OSAllocatedUnfairLock(initialState: [Int](repeating: 0, count: NavigatorWork.allCases.count))

    func record(_ work: NavigatorWork, _ amount: Int = 1) {
        counts.withLock { $0[work.rawValue] += amount }
    }

    /// Everything counted since the last call.
    func drain() -> [NavigatorWork: Int] {
        let drained = counts.withLock { counts in
            defer { counts = [Int](repeating: 0, count: counts.count) }
            return counts
        }
        return Dictionary(uniqueKeysWithValues: NavigatorWork.allCases.map { ($0, drained[$0.rawValue]) })
    }
}
