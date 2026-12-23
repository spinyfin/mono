import BossClientProtocol
import GRPCCore
import Synchronization
import XCTest

@testable import BossClientKit

/// Stands in for `Task.sleep`, so backoff is observed rather than waited out.
private final class Pauses: Sendable {
    private let recorded = Mutex<[Duration]>([])

    var all: [Duration] { recorded.withLock { $0 } }

    func retrier(_ policy: BackoffPolicy = .untilCancelled, random: Double = 0.5) -> Retrier {
        Retrier(policy: policy, random: { random }, sleep: { delay in self.recorded.withLock { $0.append(delay) } })
    }
}

private func rpcError(_ code: RPCError.Code) -> RPCError {
    RPCError(code: code, message: "test")
}

final class BackoffPolicyTests: XCTestCase {
    func testRetriesDisconnectsAndThrottlingWithGrowingDelays() async throws {
        let pauses = Pauses()
        let calls = Mutex(0)

        let value = try await pauses.retrier().run {
            let call = calls.withLock { count in
                count += 1
                return count
            }
            if call == 1 { throw rpcError(.unavailable) }
            if call == 2 { throw rpcError(.resourceExhausted) }
            return "done"
        }

        XCTAssertEqual(value, "done")
        XCTAssertEqual(pauses.all, [.milliseconds(250), .milliseconds(500)])
    }

    func testOtherFailuresAreNotRetried() async {
        let pauses = Pauses()
        do {
            _ = try await pauses.retrier().run { () -> Int in throw rpcError(.invalidArgument) }
            XCTFail("expected a failure")
        } catch {
            XCTAssertEqual((error as? RPCError)?.code, .invalidArgument)
        }
        XCTAssertEqual(pauses.all, [])
    }

    func testABoundedPolicyGivesUp() async {
        let pauses = Pauses()
        do {
            _ = try await pauses.retrier(.interactive).run { () -> Int in throw rpcError(.unavailable) }
            XCTFail("expected a failure")
        } catch {
            XCTAssertEqual((error as? RPCError)?.code, .unavailable)
        }
        XCTAssertEqual(pauses.all.count, 4)
    }

    func testDelaysAreJitteredAndCapped() {
        let policy = BackoffPolicy.untilCancelled

        XCTAssertEqual(policy.delay(beforeRetry: 1, random: 0), .zero)
        XCTAssertEqual(policy.delay(beforeRetry: 3, random: 1), .seconds(2))
        XCTAssertEqual(policy.delay(beforeRetry: 1000, random: 1), .seconds(30))
    }
}

/// Plays one step per subscription and records the cursor each one asked for.
private actor Script {
    enum End: Sendable {
        case finish
        case fail(any Error)
        case hang
    }

    typealias Step = (frames: [Boss_Client_V1_ConversationFrame], end: End)

    private var steps: [Step]
    /// The resume `seq` of each subscription; `nil` for a cold start.
    private(set) var resumedFrom: [UInt64?] = []

    init(_ steps: [Step]) {
        self.steps = steps
    }

    func next(_ cursor: Boss_Client_V1_Cursor?) -> Step {
        resumedFrom.append(cursor?.seq)
        return steps.isEmpty ? ([], .hang) : steps.removeFirst()
    }
}

@MainActor
final class StreamStoreTests: XCTestCase {
    private let pauses = Pauses()

    private func store(_ script: Script) -> CoordinatorStreamStore {
        StreamStore(projection: ConversationProjection(), retrier: pauses.retrier()) { cursor, deliver in
            let step = await script.next(cursor)
            for frame in step.frames {
                guard await deliver(frame) else { return }
            }
            switch step.end {
            case .finish: return
            case .fail(let error): throw error
            case .hang: try await Task.sleep(for: .seconds(3600))
            }
        }
    }

    private func wait(for script: Script, subscriptions: Int) async throws {
        let deadline = ContinuousClock.now + .seconds(10)
        while await script.resumedFrom.count < subscriptions {
            guard ContinuousClock.now < deadline else { return XCTFail("timed out") }
            try await Task.sleep(for: .milliseconds(5))
        }
        // Let the frames of the last subscription land.
        try await Task.sleep(for: .milliseconds(50))
    }

    func testADisconnectResumesFromTheCursorWithoutSurfacingAnError() async throws {
        let script = Script([
            (
                [Frames.snapshot(5), Frames.caughtUp(5), Frames.upsert(6, Frames.item("a", seq: 6))],
                .fail(rpcError(.unavailable))
            ),
            ([], .fail(rpcError(.resourceExhausted))),
            ([], .fail(rpcError(.unavailable))),
            ([Frames.upsert(7, Frames.item("b", seq: 7)), Frames.caughtUp(7)], .hang),
        ])
        let store = store(script)
        let run = Task { await store.run() }

        try await wait(for: script, subscriptions: 4)

        XCTAssertEqual(store.status, .live)
        XCTAssertEqual(store.projection.items.map(\.id), ["a", "b"])
        let resumedFrom = await script.resumedFrom
        XCTAssertEqual(resumedFrom, [nil, 6, 6, 6])
        XCTAssertEqual(pauses.all, [.milliseconds(250), .milliseconds(500), .seconds(1)])

        run.cancel()
        await run.value
        XCTAssertEqual(store.status, .idle)
    }

    func testAGapInTheTextReopensAtOnce() async throws {
        let script = Script([
            (
                [
                    Frames.snapshot(5), Frames.caughtUp(5), Frames.delta(6, "m", offset: 0, "ab"),
                    Frames.delta(9, "m", offset: 4, "ef"),
                ],
                .hang
            ),
            ([Frames.delta(9, "m", offset: 0, "abcdef"), Frames.caughtUp(9)], .hang),
        ])
        let store = store(script)
        let run = Task { await store.run() }

        try await wait(for: script, subscriptions: 2)

        XCTAssertEqual(store.projection.inProgress?.text, "abcdef")
        let resumedFrom = await script.resumedFrom
        XCTAssertEqual(resumedFrom, [nil, 5])
        XCTAssertEqual(pauses.all, [])
        run.cancel()
        await run.value
    }

    func testRestartResubscribesWithoutBackoff() async throws {
        let script = Script([([Frames.snapshot(5), Frames.caughtUp(5)], .hang)])
        let store = store(script)
        let run = Task { await store.run() }
        try await wait(for: script, subscriptions: 1)

        store.restart()
        try await wait(for: script, subscriptions: 2)

        let resumedFrom = await script.resumedFrom
        XCTAssertEqual(resumedFrom, [nil, 5])
        XCTAssertEqual(pauses.all, [])
        run.cancel()
        await run.value
    }

    func testARunStartedRightAfterCancellingAnotherSubscribes() async throws {
        let script = Script([
            ([Frames.snapshot(5), Frames.caughtUp(5)], .hang),
            ([Frames.caughtUp(5)], .hang),
        ])
        let store = store(script)
        let first = Task { await store.run() }
        try await wait(for: script, subscriptions: 1)

        first.cancel()
        let second = Task { await store.run() }
        try await wait(for: script, subscriptions: 2)
        await first.value

        XCTAssertEqual(store.status, .live)
        let resumedFrom = await script.resumedFrom
        XCTAssertEqual(resumedFrom, [nil, 5])
        second.cancel()
        await second.value
        XCTAssertEqual(store.status, .idle)
    }

    func testANewRunSupersedesOneThatIsStillSubscribed() async throws {
        let script = Script([([Frames.snapshot(5), Frames.caughtUp(5)], .hang)])
        let store = store(script)
        let first = Task { await store.run() }
        try await wait(for: script, subscriptions: 1)

        let second = Task { await store.run() }
        try await wait(for: script, subscriptions: 2)
        await first.value

        XCTAssertEqual(store.status, .connecting)
        XCTAssertEqual(pauses.all, [])
        second.cancel()
        await second.value
        XCTAssertEqual(store.status, .idle)
    }

    func testARefusedTokenStopsTheStream() async {
        let store = store(Script([([], .fail(rpcError(.unauthenticated)))]))

        await store.run()

        XCTAssertEqual(store.status, .unauthorized)
    }

    func testARejectedHandshakeAsksForAnUpgrade() async {
        let store = store(Script([([], .fail(HandshakeError.upgradeRequired(message: "update")))]))

        await store.run()

        XCTAssertEqual(store.status, .upgradeRequired(message: "update"))
    }
}
