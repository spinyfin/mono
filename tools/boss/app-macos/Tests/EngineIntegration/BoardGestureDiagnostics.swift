import AppKit
import ObjectiveC
import XCTest
@testable import Boss

/// Test-bundle-only instrumentation. Never retains a view or recognizer, walks
/// the view tree on input, writes on the success path, or samples stacks per event.
final class BoardGestureJournal: @unchecked Sendable {
    static let shared = BoardGestureJournal()
    private let lock = NSLock()
    private static let ringCapacity = 256
    private var entries = [String](repeating: "", count: ringCapacity)
    private var cursor = 0
    private var lifecycleEntries = [String](repeating: "", count: ringCapacity)
    private var lifecycleCursor = 0
    private var preTeardownEntries: [String] = []
    private var preTeardownLifecycle: [String] = []
    private var active = false
    private var operation = "setup"
    private var boardEvents: [String] = []

    static func matches(_ issue: XCTIssue) -> Bool {
        let text = (issue.compactDescription + " " + (issue.detailedDescription ?? "")
            + " " + String(describing: issue.associatedError)).lowercased()
        return text.contains("invalidtransition") || text.contains("gestures") || text.contains("gesturephase")
    }

    func begin() {
        lock.lock()
        defer { lock.unlock() }
        entries = Array(repeating: "", count: Self.ringCapacity)
        cursor = 0
        lifecycleEntries = Array(repeating: "", count: Self.ringCapacity)
        lifecycleCursor = 0
        preTeardownEntries = []
        preTeardownLifecycle = []
        active = true
        operation = "setup"
        boardEvents = []
    }

    func record(_ event: String, operation next: String? = nil) {
        lock.lock()
        defer { lock.unlock() }
        guard active else { return }
        if let next { operation = next }
        let line = "\(ProcessInfo.processInfo.systemUptime) operation=\(operation) \(event)"
        entries[cursor % entries.count] = line
        cursor += 1
    }

    func recordLifecycle(_ event: String, operation next: String? = nil) {
        lock.lock()
        defer { lock.unlock() }
        guard active else { return }
        if let next { operation = next }
        let line = "\(ProcessInfo.processInfo.systemUptime) operation=\(operation) \(event)"
        entries[cursor % entries.count] = line
        cursor += 1
        lifecycleEntries[lifecycleCursor % lifecycleEntries.count] = line
        lifecycleCursor += 1
    }

    func snapshot() -> [String] {
        lock.lock()
        defer { lock.unlock() }
        return (max(0, cursor - entries.count)..<cursor).map { entries[$0 % entries.count] }
    }

    func lifecycleSnapshot() -> [String] {
        lock.lock()
        defer { lock.unlock() }
        return (max(0, lifecycleCursor - lifecycleEntries.count)..<lifecycleCursor)
            .map { lifecycleEntries[$0 % lifecycleEntries.count] }
    }

    func preservePreTeardownSnapshot() {
        lock.lock()
        defer { lock.unlock() }
        guard active else { return }
        preTeardownEntries = (max(0, cursor - entries.count)..<cursor)
            .map { entries[$0 % entries.count] }
        preTeardownLifecycle = (max(0, lifecycleCursor - lifecycleEntries.count)..<lifecycleCursor)
            .map { lifecycleEntries[$0 % lifecycleEntries.count] }
    }

    func preTeardownSnapshot() -> [String] {
        lock.lock()
        defer { lock.unlock() }
        return preTeardownEntries
    }

    func preTeardownLifecycleSnapshot() -> [String] {
        lock.lock()
        defer { lock.unlock() }
        return preTeardownLifecycle
    }

    func saveBoardEvents(_ events: [String]) {
        lock.lock()
        defer { lock.unlock() }
        boardEvents = events
    }

    func boardSnapshot() -> [String] {
        lock.lock()
        defer { lock.unlock() }
        return boardEvents
    }

    func end() {
        lock.lock()
        defer { lock.unlock() }
        active = false
    }
}

private final class GestureLifetime {
    let identity: String
    init(_ identity: String) { self.identity = identity }
    deinit { BoardGestureJournal.shared.recordLifecycle("deallocated \(identity)") }
}

@MainActor
enum BoardGestureHooks {
    private static var lifetimeKey: UInt8 = 0
    private static var installed = false

    static func install() {
        guard !installed else { return }
        installed = true
        exchange(NSView.self, #selector(NSView.addGestureRecognizer(_:)), #selector(NSView.boardAddGesture(_:)))
        exchange(NSView.self, #selector(NSView.didAddSubview(_:)), #selector(NSView.boardDidAddSubview(_:)))
        exchange(NSView.self, #selector(NSView.willRemoveSubview(_:)), #selector(NSView.boardWillRemoveSubview(_:)))
        exchange(NSGestureRecognizer.self, NSSelectorFromString("setState:"), #selector(NSGestureRecognizer.boardSetState(_:)))
    }

    private static func exchange(_ type: AnyClass, _ original: Selector, _ replacement: Selector) {
        guard let first = class_getInstanceMethod(type, original),
              let second = class_getInstanceMethod(type, replacement) else {
            XCTFail("Board gesture diagnostic hook unavailable: \(original)")
            return
        }
        method_exchangeImplementations(first, second)
    }

    static func identity(_ object: NSObject) -> String {
        "\(type(of: object))@\(Unmanaged.passUnretained(object).toOpaque())"
    }

    static func track(_ object: NSObject) {
        guard objc_getAssociatedObject(object, &lifetimeKey) == nil else { return }
        objc_setAssociatedObject(object, &lifetimeKey, GestureLifetime(identity(object)), .OBJC_ASSOCIATION_RETAIN_NONATOMIC)
    }
}

extension NSView {
    @objc fileprivate func boardDidAddSubview(_ child: NSView) {
        BoardGestureHooks.track(self)
        BoardGestureHooks.track(child)
        BoardGestureJournal.shared.record("view inserted child=\(BoardGestureHooks.identity(child)) owner=\(BoardGestureHooks.identity(self))")
        boardDidAddSubview(child)
    }

    @objc fileprivate func boardWillRemoveSubview(_ child: NSView) {
        BoardGestureJournal.shared.record("view removing child=\(BoardGestureHooks.identity(child)) owner=\(BoardGestureHooks.identity(self))")
        boardWillRemoveSubview(child)
    }

    @objc fileprivate func boardAddGesture(_ recognizer: NSGestureRecognizer) {
        BoardGestureHooks.track(self)
        BoardGestureHooks.track(recognizer)
        BoardGestureJournal.shared.recordLifecycle("attach gesture=\(BoardGestureHooks.identity(recognizer)) owner=\(BoardGestureHooks.identity(self)) phase=\(recognizer.state.rawValue)")
        boardAddGesture(recognizer)
    }
}

extension NSGestureRecognizer {
    @objc fileprivate func boardSetState(_ next: Int) {
        BoardGestureJournal.shared.recordLifecycle("phase gesture=\(BoardGestureHooks.identity(self)) owner=\(view.map(BoardGestureHooks.identity) ?? "nil") \(state.rawValue)->\(next)")
        boardSetState(next)
    }
}

/// Keep the journal alive through XCTest's recording of uncaught async errors
/// and through window teardown. Always forward the original issue unchanged.
@MainActor
class BoardGestureDiagnosticTestCase: XCTestCase {
    var gestureBoardTrace: BoardDiagnostics?

    /// Async XCTest may record the thrown error off-main, after local defers.
    /// Copy the bounded board trace at scope exit, outside the measured stream.
    func saveGestureBoardTrace() {
        guard let gestureBoardTrace else { return }
        BoardGestureJournal.shared.saveBoardEvents(gestureBoardTrace.exportEntries().map {
            "\($0.uptime) \($0.event) \($0.fields)"
        })
    }

    override func setUp() async throws {
        try await super.setUp()
        BoardGestureJournal.shared.begin()
        BoardGestureHooks.install()
    }

    override func tearDown() async throws {
        try await super.tearDown()
        gestureBoardTrace = nil
        BoardGestureJournal.shared.end()
    }

    nonisolated override func record(_ issue: XCTIssue) {
        let text = issue.compactDescription + " " + (issue.detailedDescription ?? "")
        if BoardGestureJournal.matches(issue) {
            print("BOARD_GESTURE_INVALID_TRANSITION \(text)")
            print("BOARD_GESTURE_ERROR \(String(reflecting: issue.associatedError))")
            print("BOARD_GESTURE_PHASES AppKit raw states: possible=0 began=1 changed=2 ended=3 cancelled=4 failed=5; private Gestures phases are not exposed by AppKit")
            BoardGestureJournal.shared.lifecycleSnapshot().forEach { print("BOARD_GESTURE_LIFECYCLE \($0)") }
            BoardGestureJournal.shared.preTeardownSnapshot().forEach { print("BOARD_GESTURE_PRE_TEARDOWN \($0)") }
            BoardGestureJournal.shared.snapshot().forEach { print("BOARD_GESTURE_EVENT \($0)") }
            if Thread.isMainThread {
                MainActor.assumeIsolated { saveGestureBoardTrace() }
            }
            BoardGestureJournal.shared.boardSnapshot().forEach { print("BOARD_GESTURE_BOARD \($0)") }
            // XCTest may preserve the throw stack. Do not mislabel the current
            // recordIssue stack as the throw site when it does not.
            print("BOARD_GESTURE_XCTEST_STACK frames=\(issue.sourceCodeContext.callStack.count)")
            for frame in issue.sourceCodeContext.callStack {
                let symbol = frame.symbolInfo.map { "\($0.imageName) \($0.symbolName)" } ?? "unsymbolicated"
                print("BOARD_GESTURE_FRAME \(frame.address) \(symbol)")
            }
        }
        super.record(issue)
    }
}
