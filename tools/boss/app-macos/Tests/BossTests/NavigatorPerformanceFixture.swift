import AppKit
import SwiftUI
import XCTest
@testable import Boss

/// The work area as `ContentView` mounts it: the board stays mounted behind
/// the navigator.
struct WorkAreaProbe: View {
    @ObservedObject var model: ChatViewModel
    var body: some View {
        ZStack {
            WorkBoardView(model: model, style: .classic).equatable()
                .opacity(model.navigator.mode == .kanban ? 1 : 0)
                .disabled(model.navigator.mode != .kanban)
            if model.navigator.mode == .navigator {
                WorkNavigatorView(model: model).equatable()
            }
        }
        .environmentObject(model)
    }
}

/// Parks navigator scroll-settle sleeps until the test resumes them.
///
/// Persist writes `@Published` navigator state, so a wall-clock 300 ms
/// debounce that fires while `measure` is still laying out one scroll step
/// looks like a mid-scroll model publish. Tests hold that sleep instead of
/// widening the debounce.
final class ManualNavigatorScrollSettler: @unchecked Sendable {
    private struct Sleeper {
        let id: Int
        let continuation: CheckedContinuation<Void, any Error>
    }

    private let lock = NSLock()
    private var sleepers: [Sleeper] = []
    private var nextID = 0

    var settler: NavigatorScrollSettler {
        NavigatorScrollSettler(
            delay: NavigatorScrollSettler.settleDelay,
            sleep: { try await self.sleep(for: $0) }
        )
    }

    /// Waits until the in-flight `.task(id:)` has parked, then resumes it so
    /// persist runs on the next main-actor turn.
    @MainActor
    func fire(file: StaticString = #filePath, line: UInt = #line) async {
        let giveUp = ContinuousClock.now + .seconds(10)
        while lock.withLock({ sleepers.isEmpty }) {
            guard ContinuousClock.now < giveUp else {
                XCTFail("scroll settle sleep did not park on the manual settler", file: file, line: line)
                return
            }
            await Task.yield()
        }
        let (latest, stale) = lock.withLock { () -> (Sleeper?, [Sleeper]) in
            guard let latest = sleepers.max(by: { $0.id < $1.id }) else { return (nil, []) }
            let stale = sleepers.filter { $0.id != latest.id }
            sleepers = []
            return (latest, stale)
        }
        for sleeper in stale {
            sleeper.continuation.resume(throwing: CancellationError())
        }
        latest?.continuation.resume()
        await Task.yield()
    }

    private func sleep(for duration: Duration) async throws {
        guard duration > .zero else { return try Task.checkCancellation() }
        let id = lock.withLock { () -> Int in
            nextID += 1
            return nextID
        }
        try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, any Error>) in
                let asleep = lock.withLock { () -> Bool in
                    guard !Task.isCancelled else { return false }
                    sleepers.append(Sleeper(id: id, continuation: continuation))
                    return true
                }
                if !asleep { continuation.resume(throwing: CancellationError()) }
            }
        } onCancel: {
            let sleeper = lock.withLock { () -> Sleeper? in
                guard let index = sleepers.firstIndex(where: { $0.id == id }) else { return nil }
                return sleepers.remove(at: index)
            }
            sleeper?.continuation.resume(throwing: CancellationError())
        }
    }
}

/// Shared fixtures and work-count bounds; subclasses own the test scenarios.
@MainActor
class NavigatorPerformanceFixture: XCTestCase {
    static let projectCount = 40
    static let rootsPerProject = 72
    static let revisionsPerProject = 8
    nonisolated static let mountedRowComparisons = 200

    func largeBoard() -> ChatViewModel {
        let model = NavigatorTestFixture.model([])
        let product = NavigatorTestFixture.product
        let projects = (0..<Self.projectCount).map {
            WorkProject(id: "p\($0)", productID: product.id, name: "Project \($0)", slug: "p\($0)", description: "",
                        goal: "", status: "active", priority: "medium", createdAt: "", updatedAt: "")
        }
        let shapes = [("ready", "in_review"), ("working", "active"), ("needs_attention", "blocked"),
                      ("backlog", "todo"), ("backlog", "todo"), ("backlog", "todo"),
                      ("landed", "done"), ("landed", "done")]
        var tasks: [WorkTask] = []
        for project in projects {
            for index in 0..<Self.rootsPerProject {
                let (section, status) = shapes[index % shapes.count]
                var task = NavigatorTestFixture.task("\(project.id)-t\(index)", section: section,
                                                     order: String(format: "%04d", index), project: project.id)
                task.status = status
                tasks.append(task)
            }
            for index in 0..<Self.revisionsPerProject {
                let root = "\(project.id)-t\(index * shapes.count + 1)"
                var task = NavigatorTestFixture.task("\(project.id)-r\(index)", project: project.id, rootID: root)
                task.parentTaskId = root
                tasks.append(task)
            }
        }
        model.applyWorkTree(product: product, projects: projects, tasks: tasks, chores: [], taskRuntimes: [],
                            dependencies: [], ideas: [], attentionItems: [], attentionGroups: [], attentionMembers: [])
        return model
    }

    func settle(_ model: ChatViewModel, _ host: NSView) async throws {
        for _ in 0..<3 {
            model.presentationUpdates.flush()
            try await Task.sleep(for: .milliseconds(20))
            host.layoutSubtreeIfNeeded()
        }
    }

    func measure(_ name: String, _ model: ChatViewModel, _ host: NSView,
                         _ steps: [() -> Void]) async throws -> [NavigatorWork: Int] {
        let started = ContinuousClock.now
        var worst: [NavigatorWork: Int] = [:]
        for step in steps {
            _ = NavigatorWorkCounters.shared.drain()
            step()
            try await settle(model, host)
            worst.merge(NavigatorWorkCounters.shared.drain(), uniquingKeysWith: max)
        }
        let line = NavigatorWork.allCases.map { "\($0)=\(worst[$0, default: 0])" }.joined(separator: " ")
        print("NAVIGATOR_PERF \(name) steps=\(steps.count) elapsed=\(started.duration(to: .now)) worst_per_step: \(line)")
        return worst
    }

    func assertNothingRescanned(_ work: [NavigatorWork: Int], _ name: String,
                                        rowComparisons: Int = mountedRowComparisons,
                                        derivedIndexRebuilds: Bool = false,
                                        file: StaticString = #filePath, line: UInt = #line) {
        XCTAssertLessThanOrEqual(work[.rowComparison, default: 0], rowComparisons, name, file: file, line: line)
        XCTAssertLessThanOrEqual(work[.chromeComparison, default: 0], 100, name, file: file, line: line)
        XCTAssertLessThanOrEqual(work[.navigatorBody, default: 0], 2, name, file: file, line: line)
        // The deferred-scope index derives from the task index, so a step that
        // may rebuild the task index (see `derivedIndexRebuilds`) rebuilds it too.
        var rescans: [NavigatorWork] = [.projectScanStep, .revisionScanStep, .boardLayoutBuild, .cardRefresh]
        if derivedIndexRebuilds {
            XCTAssertLessThanOrEqual(work[.deferredIndexBuild, default: 0], 1, name, file: file, line: line)
        } else {
            rescans.append(.deferredIndexBuild)
        }
        for kind in rescans {
            XCTAssertEqual(work[kind, default: 0], 0, "\(name): \(kind)", file: file, line: line)
        }
    }

    func largeBoardWithRedStateRows() -> ChatViewModel {
        let model = largeBoard()
        for (projectID, var tasks) in model.tasksByProjectID {
            for index in tasks.indices where tasks[index].navigator?.root?.knownSection == .needsAttention {
                // Match the engine projection for unanswered owner questions.
                tasks[index].status = "blocked"
                tasks[index].blockedReason = "awaiting_operator_answer"
                tasks[index].reviewSection = .needsAttention
                tasks[index].operatorQuestion = OperatorQuestion(
                    id: "question_\(tasks[index].id)", text: "Proceed with this change?",
                    answerType: .yesNo, explanation: "Review the proposed change.",
                    askedAt: "1791158400", executionID: "exec_\(tasks[index].id)"
                )
                tasks[index].shortID = 1000 + index
                switch index % 3 {
                case 0:
                    tasks[index].ciRequiredState = "fail"
                case 1:
                    tasks[index].prMergeableState = "conflicting"
                    tasks[index].mergePopoverStatus = WorkMergePopoverStatus(
                        summary: "Merge: conflicts", detail: "The pull request has merge conflicts.", tone: "attention"
                    )
                default:
                    tasks[index].aiReviewState = "not_reviewed"
                    tasks[index].reviewBlockedCategory = "review_gave_up"
                }
            }
            model.tasksByProjectID[projectID] = tasks
        }
        model.invalidateWorkCache()
        model.presentationUpdates.flush()
        return model
    }
}
