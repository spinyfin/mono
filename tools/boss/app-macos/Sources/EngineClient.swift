import Foundation
import Network
import os

final class EngineClient: @unchecked Sendable {
    var onEvent: (@MainActor @Sendable (EngineEvent) -> Void)?
    /// Optional stage-timing probe installed by diagnostics/tests; nil in production.
    var applyStageProbe: BoardApplyStageProbe? {
        get { applyStageProbeLock.withLock { $0 } }
        set { applyStageProbeLock.withLock { $0 = newValue } }
    }
    private let applyStageProbeLock = OSAllocatedUnfairLock<BoardApplyStageProbe?>(initialState: nil)

    private let socketPaths: [String]
    private var socketIndex = 0
    private let queue = DispatchQueue(label: "Boss.EngineClient")
    private var connection: NWConnection?
    /// Retained user mutations and delivery tracking. Lock-guarded (not
    /// `queue`) so the main actor can read/clear it without blocking on
    /// the socket I/O queue; payloads are held as sorted-key JSON so the
    /// state stays value-typed.
    private struct ActionLedger {
        /// Never reached the wire; safe to resend on explicit Retry.
        var unsent: [(id: String, data: Data)] = []
        /// Accepted by the caller, but still waiting on the socket queue.
        /// Reserve retry capacity before a form is allowed to close.
        var scheduled: [String: Data] = [:]
        /// Written to the socket, awaiting an engine reply echoing the
        /// envelope id, keyed by that id. If the connection ends first the
        /// outcome is uncertain and the action is NOT replayed (the engine
        /// has no dedupe), only reported.
        var awaiting: [String: (data: Data, generation: Int)] = [:]
        /// Subset of `awaiting`/in-flight ids sent via Retry; drives the
        /// "Sending pending actions…" banner.
        var retried: Set<String> = []
        var uncertain: [String: String] = [:]
        var retryAdmissionTasks: Set<String> = []
    }
    private let ledger = OSAllocatedUnfairLock(initialState: ActionLedger())
    static let maxUnsentActions = 64
    static func isRetainable(_ payload: [String: Any]) -> Bool {
        isUserMutation(payload)
    }

    /// Read-only evaluations are tracked for reply correlation but can never
    /// have completed an action, so a drop before their reply is not an
    /// uncertain delivery.
    static func isSideEffectFree(kind: String) -> Bool {
        kind == "evaluate_dispatch_admission"
            || kind == "evaluate_editorial_rules"
            || kind == "preview_driver_traffic_level"
    }

    /// "update_work_item" -> "update work item" for user-facing text.
    static func describeAction(kind: String) -> String {
        kind.replacingOccurrences(of: "_", with: " ")
    }

    /// Request kinds a person initiates and can lose to a dropped connection.
    /// An explicit allowlist: automatic traffic (reads, session housekeeping,
    /// the comment layer's `comments_resolve` re-anchor on every reload) must
    /// never be retained for Retry or reported as an uncertain action.
    static let userMutationKinds: Set<String> = [
        "create_task", "create_chore", "create_idea", "create_project", "create_product",
        "create_automation", "delete_work_item", "update_idea", "update_automation",
        "enable_automation", "disable_automation", "delete_automation", "set_automation_paused",
        "reorder_project_tasks", "merge_when_ready", "request_execution", "release_project",
        "unpopulate_project", "answer_attention", "dismiss_attention",
        "comments_create", "comments_set_status", "comments_set_intent",
        "comments_dismiss", "comments_post_followup", "comments_update_anchor",
        "comments_approve_edit", "comments_dismiss_edit",
        "set_setting", "set_feature_flag", "set_experiment_state", "set_dispatch_paused",
        "set_driver_traffic_split", "set_driver_traffic_level", "set_bedrock_max_workers", "set_bedrock_monthly_budget", "set_open_router_max_workers", "set_open_router_weekly_budget", "set_review_drivers", "set_offsite_backup", "set_product_editorial_rules",
        "set_product_external_tracker", "set_product_merge_mechanism", "set_host_enabled",
        "add_host", "remove_host", "add_host_tag", "remove_host_tag",
        "update_work_item", "move_work_item_on_board", "evaluate_dispatch_admission",
        "set_description_checklist_item",
        "evaluate_editorial_rules", "create_revision",
        "accept_deferred_scope_attention", "action_attention_group", "answer_operator_question", "dismiss_operator_question",
        "create_task_from_deferred_scope_attention", "comments_revise_doc", "retry_review_guide",
        "recreate_coordinator", "generate_review_guide", "open_live_workspace_terminal",
        "open_review_terminal", "git_hub_auth_start", "git_hub_auth_cancel",
        "git_hub_auth_disconnect", "trunk_set_token", "shutdown",
    ]

    static func isUserMutation(_ payload: [String: Any]) -> Bool {
        guard let kind = payload["type"] as? String else { return false }
        return userMutationKinds.contains(kind)
    }

    /// Decode an optional JSON bool that an older engine may omit.
    /// Missing, null, or any non-boolean value (including JSON numbers
    /// such as `1`) yields `nil` ("unknown"). `JSONSerialization` hands
    /// back booleans as `NSNumber`, so a plain `as? Bool` is not enough:
    /// it accepts `NSNumber(1)` as `true`. The CFBoolean type check is
    /// what keeps numbers out.
    static func optionalBool(from report: [String: Any], key: String) -> Bool? {
        guard let number = report[key] as? NSNumber,
              CFGetTypeID(number) == CFBooleanGetTypeID()
        else {
            return nil
        }
        return number.boolValue
    }
    private var buffer = Data()
    /// Connection whose read loop is suspended by decode backpressure.
    private var readPause = ReadLoopPauseGate<NWConnection>()
    /// Byte count at the front of `buffer` already scanned for a newline
    /// with none found. `frameLines()` resumes scanning from here instead
    /// of `buffer`'s start, so a large multi-chunk message (e.g. a ~6 MB
    /// `work_tree` reply arriving as ~94 64 KiB reads) doesn't re-scan
    /// already-scanned bytes on every chunk — that repeated full-buffer
    /// scan was O(n²) in the message size. Reset to 0 whenever a line is
    /// consumed, since the unscanned region starts over from the new front.
    private var unscannedPrefixLength = 0
    /// Turns framed lines into frames. Socket queue only.
    private var frameReader = InterleavedFrameReader()
    /// Whether the engine was asked to hold the ordered lane. Socket queue only.
    private var bulkHeld = false
    private var shouldReconnect = false
    /// Consecutive reconnect attempts since the last *stable* session, used
    /// to index `reconnectDelays`. Reset to 0 on `start()`/`stop()`, and on
    /// disconnect only when the dropped connection had completed the
    /// `RegisterAppSession` handshake at least `stableSessionInterval`
    /// earlier (see `attemptAfterDisconnect`). Deliberately NOT reset on the
    /// raw socket `.ready` state, nor the moment `app_session_registered`
    /// arrives: a session that registers and is then dropped straight away
    /// (an undecodable frame, an evicted session) would otherwise restart at
    /// the shortest delay every cycle and reconnect twice a second forever,
    /// re-running the full start-up reads each time.
    private var reconnectAttempt = 0
    /// When the current connection completed `RegisterAppSession`; `nil`
    /// until it does. Socket queue only.
    private var sessionRegisteredAt: Date?
    /// How long a registered session must stay up before its loss counts as
    /// a fresh failure (backoff restarts at the shortest delay) rather than
    /// the next step of an ongoing reconnect loop.
    static let stableSessionInterval: TimeInterval = 10
    /// Upward-only jitter applied to each `reconnectDelays` step: the delay
    /// is drawn from `[base, base * (1 + reconnectJitterFraction)]`. Spreads
    /// reconnects from clients that dropped together without ever retrying
    /// sooner than the schedule, and keeps each step strictly longer than
    /// the previous one's maximum.
    static let reconnectJitterFraction: Double = 0.25
    /// Backoff schedule for `scheduleReconnect()`, indexed by
    /// `reconnectAttempt` and clamped to the last entry once exhausted —
    /// mirrors the escalating-schedule shape `boss-event`'s
    /// `DEFAULT_RETRY_DELAYS_MS` uses for the same "reconnect to the
    /// engine" problem, tuned for a long-lived session instead of a
    /// short-lived CLI invocation. Without backoff a wedged/restarting
    /// engine gets hammered with a fresh connect attempt every second.
    static let reconnectDelays: [TimeInterval] = [0.5, 1, 2, 4, 8, 15, 30]

    /// The jittered delay before reconnect attempt `attempt` (0-based).
    /// `unitRandom` is a uniform draw in `[0, 1]`, injected so tests can pin
    /// the bounds. Bounded above by the last step plus its jitter.
    static func reconnectDelay(attempt: Int, unitRandom: Double) -> TimeInterval {
        let base = reconnectDelays[min(max(attempt, 0), reconnectDelays.count - 1)]
        let draw = min(max(unitRandom, 0), 1)
        return base * (1 + reconnectJitterFraction * draw)
    }

    /// The backoff step to use after a disconnect. Only a session that was
    /// registered for at least `stableSessionInterval` resets the backoff;
    /// anything shorter — never registered, or dropped right after
    /// registering — keeps escalating.
    static func attemptAfterDisconnect(current: Int, registeredFor: TimeInterval?) -> Int {
        guard let registeredFor, registeredFor >= stableSessionInterval else { return current }
        return 0
    }
    /// Guards against double-scheduling: a single dropped connection can
    /// reach `scheduleReconnect()` twice (once from the state handler's
    /// terminal state, once from the receive loop's EOF/error path), and
    /// without this guard each call would consume its own `reconnectAttempt`
    /// slot and leave a stray timer at the wrong (usually shorter) delay
    /// still armed underneath the one that actually reconnects — corrupting
    /// the backoff sequence with extra, unwanted connect attempts.
    private var reconnectScheduled = false
    /// Explicit stop/start invalidates timers from the previous lifecycle.
    private var reconnectGeneration: UInt64 = 0
    /// Whether the current connection attempt has ever reached `.ready`.
    /// Reset per connection attempt; used to decide whether a lost
    /// connection should advance `socketIndex` (never got through, so the
    /// next candidate is worth trying) or stay put (it worked before, so
    /// don't wander off a healthy endpoint just because it dropped).
    private var reachedReady = false
    /// Dedupes termination reports; see [[terminate]]. Socket queue only.
    private var terminationLatch = ConnectionTerminationLatch()
    /// Generation of the live connection attempt, from `terminationLatch`.
    private var connectionGeneration = 0
    private let decodeHook = OSAllocatedUnfairLock<(@Sendable (Data) -> Void)?>(initialState: nil)
    private let beforeWriteHook = OSAllocatedUnfairLock<(@Sendable (String, Int) -> Void)?>(initialState: nil)
    private let failedWriteCompletions = OSAllocatedUnfairLock(initialState: 0)

    /// Thread-safe liveness signal for `EngineProcessController`'s
    /// supervision tick: true only while this connection is `.ready`. Lets
    /// supervision reuse this long-lived connection instead of opening a
    /// fresh probe socket to the engine every tick.
    private let reachableState = OSAllocatedUnfairLock(initialState: false)
    var isReachable: Bool { reachableState.withLock { $0 } }

    /// Pending engine→UI deliveries and whether a main-actor drain is
    /// already scheduled. See [[emit]] / [[drainPendingEvents]].
    private struct EventDrainState {
        var pending = EngineEventQueue()
        var drainScheduled = false
        /// Completed queue drains. A large drain yields between bounded
        /// main-actor turns; small bursts still share one scheduled hop.
        var completedDrainTurns: UInt64 = 0
    }
    private let eventDrain = OSAllocatedUnfairLock(initialState: EventDrainState())

    /// Undecoded-bytes bound for the socket→decoder handoff. Sized well
    /// above the largest observed single reply (~25 MB `work_tree`) so
    /// backpressure only engages under a genuine decode backlog.
    static let maxPendingDecodeBytes = 128 * 1024 * 1024
    private var pendingDecodeByteLimit = EngineClient.maxPendingDecodeBytes

    /// Which connection a decode queue is working on, and whether that
    /// connection sent it something undecodable. Each instance is accessed
    /// only on its own lane's decode queue.
    private final class DecodeLane: @unchecked Sendable {
        struct DecodeContext {
            let type: String
            let recvNanos: UInt64
            let decodeStartNanos: UInt64
            let byteCount: Int
            var deltaApplyMs: Double = 0
            var decodePendingBytes: Int = 0
        }
        let lane: InterleavedFrameReader.Lane
        var generation = 0
        var rejectedGeneration: Int?
        var activeDecodeContext: DecodeContext?
        init(_ lane: InterleavedFrameReader.Lane) { self.lane = lane }
    }
    private let orderedLane = DecodeLane(.ordered)
    private let overtakingLane = DecodeLane(.overtaking)
    /// Identifies the active decode lane on its own serial queue so `emit`
    /// reads only that lane's context without cross-thread access.
    private static let decodeLaneKey = DispatchSpecificKey<DecodeLane>()
    /// Marks the overtaking decode queue, so `emit` knows which lane the
    /// event it is given was decoded on.
    private static let overtakingQueueKey = DispatchSpecificKey<Void>()
    private lazy var orderedDecodeQueue: DispatchQueue = {
        let queue = DispatchQueue(label: "Boss.EngineClient.decode")
        queue.setSpecific(key: EngineClient.decodeLaneKey, value: orderedLane)
        return queue
    }()
    private lazy var overtakingDecodeQueue: DispatchQueue = {
        let queue = DispatchQueue(label: "Boss.EngineClient.decode-overtaking", qos: .userInitiated)
        queue.setSpecific(key: EngineClient.overtakingQueueKey, value: ())
        queue.setSpecific(key: EngineClient.decodeLaneKey, value: overtakingLane)
        return queue
    }()
    /// Replies that update state confined to the ordered decode queue.
    private static let orderedOnlyTypes: Set<String> = [
        "work_tree", "work_tree_update", "worker_live_states_list", "worker_live_states_delta",
        "app_session_registered",
    ]
    // Accessed only on the ordered decode queue.
    private var parsedWorkTreeCache = ParsedWorkTreeDeltaCache()
    private var workerLiveCache = WorkerLiveDeltaCache()
    let doneRequests = WorkDoneRequests()

    private lazy var handoff = LineDecodeHandoff(
        maxPendingBytes: pendingDecodeByteLimit,
        decodeQueue: orderedDecodeQueue,
        decode: { [weak self] data, recvNanos in
            guard let self else { return }
            self.decodeHook.withLock { $0 }?(data)
            self.decodeLine(data, lineRecvNanos: recvNanos, on: self.orderedLane)
        },
        onResume: { [weak self] in
            guard let self else { return }
            self.queue.async {
                self.releaseBulk()
                self.resumeReads()
            }
        }
    )

    /// Decodes overtaking frames beside `handoff`, so that a small reply does
    /// not wait for a board to decode.
    private lazy var overtakingHandoff = LineDecodeHandoff(
        maxPendingBytes: pendingDecodeByteLimit,
        decodeQueue: overtakingDecodeQueue,
        decode: { [weak self] data, recvNanos in
            guard let self else { return }
            self.decodeHook.withLock { $0 }?(data)
            self.decodeLine(data, lineRecvNanos: recvNanos, on: self.overtakingLane)
        },
        onResume: { [weak self] in
            guard let self else { return }
            self.queue.async { self.resumeReads() }
        }
    )

    /// Only resumes the connection that paused; a reconnect in the meantime
    /// already started its own read loop.
    private func resumeReads() {
        guard readPause.resume(current: connection) else { return }
        receiveNext()
    }

    /// Hand complete lines to the decoders. Returns `false` if the reader must
    /// stop until a decoder catches up.
    private func handOff(_ lines: [Data], recvNanos: UInt64) -> Bool {
        var ordered: [(data: Data, recvNanos: UInt64)] = []
        var overtaking: [(data: Data, recvNanos: UInt64)] = []
        for line in lines {
            if let probe = applyStageProbe {
                probe.noteFragmentedFrame(firstByte: line.first, recvNanos: recvNanos, generation: connectionGeneration)
            }
            guard let frame = frameReader.frame(from: line) else { continue }
            switch frame.lane {
            case .ordered: ordered.append((frame.json, recvNanos))
            case .overtaking: overtaking.append((frame.json, recvNanos))
            }
        }
        var keepReading = true
        if !overtaking.isEmpty, !overtakingHandoff.enqueue(overtaking) { keepReading = false }
        if !ordered.isEmpty, !handoff.enqueue(ordered) {
            // Not reading the socket would also stop overtaking frames, so ask
            // the engine to hold only the ordered lane. The engine gives up on
            // a hold eventually; the second bound still limits memory then.
            if frameReader.isInterleaving, handoff.pendingBytes <= 2 * pendingDecodeByteLimit {
                holdBulk()
            } else {
                keepReading = false
            }
        }
        return keepReading
    }

    private func holdBulk() {
        guard !bulkHeld else { return }
        bulkHeld = true
        Self.log.notice("decode backlog over its bound; asking the engine to hold bulk frames")
        connection?.send(content: BulkFlow.hold.line, completion: .idempotent)
    }

    private func releaseBulk() {
        guard bulkHeld else { return }
        bulkHeld = false
        Self.log.notice("decode backlog drained; releasing bulk frames")
        connection?.send(content: BulkFlow.release.line, completion: .idempotent)
    }

    /// The capabilities last reported, to repeat them when a socket opens.
    let reportedCapabilities = OSAllocatedUnfairLock<[String]>(initialState: [])

    private func registerCapabilitiesBeforeQueuedReads() {
        write(
            Self.registerCapabilitiesPayload(reportedCapabilities.withLock { $0 }),
            envelopeRequestId: UUID().uuidString)
    }

    /// Run `block` on the ordered decode queue once every frame handed to
    /// either decoder so far has been decoded.
    private func afterPendingFrames(_ block: @escaping @Sendable () -> Void) {
        handoff.afterPendingLines { [overtakingDecodeQueue] in
            overtakingDecodeQueue.sync {}
            block()
        }
    }

    /// Board-fetch timing diagnostics; injected by tests.
    let populationTiming: PopulationTiming

    init(
        socketPath: String, pendingDecodeByteLimit: Int = EngineClient.maxPendingDecodeBytes,
        populationTiming: PopulationTiming = .shared
    ) {
        self.socketPaths = [socketPath]
        self.populationTiming = populationTiming
        self.pendingDecodeByteLimit = pendingDecodeByteLimit
    }

    init(socketPaths: [String]) {
        precondition(!socketPaths.isEmpty)
        self.socketPaths = socketPaths
        self.populationTiming = .shared
    }

    func start() {
        queue.async {
            self.shouldReconnect = true
            self.reconnectAttempt = 0
            self.reconnectScheduled = false
            self.reconnectGeneration &+= 1
            self.socketIndex = 0
            self.connect()
        }
    }

    func stop() {
        queue.async {
            self.shouldReconnect = false
            self.reconnectAttempt = 0
            self.reconnectScheduled = false
            self.reconnectGeneration &+= 1
            self.closeConnection(reason: "client stopped")
        }
    }

    /// A byte stream and its scan cursor belong to exactly one connection.
    /// `reason` says why the connection is going away; it is logged at
    /// `notice` (persisted in the unified log) so a reconnect loop can be
    /// diagnosed after the fact.
    private func closeConnection(reason: String) {
        guard let oldConnection = connection, terminate(oldConnection, generation: connectionGeneration) else { return }
        let registeredFor = sessionRegisteredAt.map { Date().timeIntervalSince($0) }
        sessionRegisteredAt = nil
        reconnectAttempt = Self.attemptAfterDisconnect(current: reconnectAttempt, registeredFor: registeredFor)
        let registeredForText = registeredFor.map { String(format: "%.1f", $0) } ?? "never"
        let reachedReady = reachedReady
        let attempt = reconnectAttempt
        Self.log.notice(
            "engine connection closed: reason=\(reason, privacy: .public) reached_ready=\(reachedReady, privacy: .public) registered_for_s=\(registeredForText, privacy: .public) reconnect_attempt=\(attempt, privacy: .public)"
        )
        oldConnection.cancel()
        reachableState.withLock { $0 = false }
        if !buffer.isEmpty {
            Self.logInvalidFrame(buffer, error: "connection closed with buffered bytes")
        }
        buffer.removeAll(keepingCapacity: false)
        unscannedPrefixLength = 0
        frameReader = InterleavedFrameReader()
        bulkHeld = false
        advanceSocketCandidateIfNeverReady()
        emitDisconnectedAfterPendingLines()
        scheduleReconnect()
    }

    private func connect() {
        guard connection == nil else {
            return
        }

        let parameters = NWParameters(tls: nil, tcp: NWProtocolTCP.Options())
        let endpoint = NWEndpoint.unix(path: socketPaths[socketIndex])
        let connection = NWConnection(to: endpoint, using: parameters)
        self.connection = connection
        let generation = terminationLatch.beginConnection()
        connectionGeneration = generation

        connection.stateUpdateHandler = { [weak self, weak connection] (state: NWConnection.State) in
            guard let self, let connection, self.connection === connection else { return }
            switch state {
            case .ready:
                self.reachableState.withLock { $0 = true }
                self.reachedReady = true
                self.socketIndex = 0
                self.connectTreeClaims.withLock { $0.removeAll() }
                // Capabilities are registered before `.connected`, so replies
                // can overtake from here on, and they must still reach the
                // main actor after `.connected`. Queued behind the old
                // connection's overtaking frames and ahead of this one's, and
                // before the `.connected` block below, which waits for it.
                self.overtakingDecodeQueue.async { [weak self] in
                    guard let self else { return }
                    self.overtakingLane.generation = generation
                    self.eventDrain.withLock { $0.pending.holdOvertaking() }
                }
                // Ordered behind any previous connection's pending lines
                // and `.disconnected`, so a fast reconnect cannot land
                // `.connected` before the old connection's teardown.
                self.afterPendingFrames { [weak self] in
                    guard let self else { return }
                    self.parsedWorkTreeCache.startConnection(generation)
                    self.workerLiveCache.startConnection(generation)
                    self.orderedLane.generation = generation
                    self.emit(.connected)
                }
                self.receiveNext()
                // Before the queued reads: the engine writes a board picked
                // before this registration whole, with everything behind it.
                self.registerCapabilitiesBeforeQueuedReads()
                self.flushQueuedReads()
            case .waiting(let error), .failed(let error):
                self.emit(.transportError(message: "socket failed: \(error.localizedDescription)"))
                self.closeConnection(reason: "socket failed: \(error.localizedDescription)")
            case .cancelled:
                self.closeConnection(reason: "connection cancelled")
            default:
                break
            }
        }

        connection.start(queue: queue)
    }

    /// Only wanders to the next socket candidate when this attempt never
    /// reached `.ready` — a connection that worked before dropping should
    /// retry the same (healthy) endpoint rather than rotate away from it.
    /// See `reachedReady`.
    private func advanceSocketCandidateIfNeverReady() {
        defer { reachedReady = false }
        guard !reachedReady else { return }
        socketIndex = (socketIndex + 1) % socketPaths.count
    }


    /// Test-only spy: invoked on every outbound payload before
    /// JSON-encoding. Tests inject a recorder to assert that the
    /// chore/task create flow puts `repo_remote_url` on the wire as
    /// expected (multi-repo work modeling design Q10). Setting the
    /// hook does not bypass the real send — the socket write still
    /// runs when a connection exists, so production-path callers see
    /// no behaviour change.
    var outboundRecorder: (([String: Any]) -> Void)?

    /// Called with the product id each time a `get_work_tree` is issued, from
    /// whichever thread issued it. `ChatViewModel` uses it to order tree reads
    /// against runtime patches (`BoardReadFence`); it is set once at start-up.
    var onWorkTreeRequested: ((String, String) -> Void)?
    var onQueuedWorkTreeRetired: ((String, String) -> Void)?

    /// Test-only: report sends as accepted without a socket, so view-model
    /// tests can exercise the connected path.
    var simulateConnectedForTesting = false

    // Not `private`: called from the `EngineClient+PaneResponses.swift`
    // extension, which needs file-scoped-`private` loosened to `internal`
    // to reach it.
    /// Returns the envelope id for a socket write or queued read.
    /// Retained mutations also return their id when `returnRetainedRequestId` is enabled.
    /// Only self-retrying background polls may opt out of disconnected reports; user actions must either queue or report a visible failure.
    @discardableResult
    func sendLine(_ payload: [String: Any], queueIfDisconnected: Bool = false, reportIfDisconnected: Bool = true, envelopeRequestId: String = UUID().uuidString, returnRetainedRequestId: Bool = false) -> String? {
        outboundRecorder?(payload)
        if let probe = applyStageProbe {
            probe.recordOutbound(type: payload["type"] as? String ?? "", payload: payload)
        }
        if payload["type"] as? String == "list_executions" {
            ExecutionHistoryTiming.record("requested", taskID: payload["work_item_id"] as? String ?? "", requestID: envelopeRequestId)
        }
        if payload["type"] as? String == "merge_when_ready" {
            MergeRequestDiagnostics.record("request_scheduled", requestID: envelopeRequestId, body: payload)
        }

        // Log outbound engine_response messages so both sides of every
        // IPC round-trip have a disk record.
        if let type = payload["type"] as? String, type == "engine_response",
           let requestId = payload["request_id"] as? String,
           let response = payload["response"] as? [String: Any],
           let kind = response["kind"] as? String {
            IpcLog.shared.log(
                requestId: requestId,
                direction: "app→engine",
                kind: kind,
                body: response
            )
        }

        if simulateConnectedForTesting { return envelopeRequestId }
        guard reachableState.withLock({ $0 }) else {
            let result = handleDisconnectedSend(
                payload, envelopeRequestId: envelopeRequestId,
                queueIfDisconnected: queueIfDisconnected, reportIfDisconnected: reportIfDisconnected)
            return result.requestId(includingRetained: returnRetainedRequestId)
        }
        guard let encoded = try? JSONSerialization.data(withJSONObject: payload, options: [.sortedKeys]) else {
            emit(.error(message: "failed to encode outbound request"))
            return nil
        }
        if Self.isUserMutation(payload) {
            let reserved = ledger.withLock { state in
                guard state.unsent.count + state.scheduled.count < Self.maxUnsentActions else { return false }
                state.scheduled[envelopeRequestId] = encoded
                return true
            }
            guard reserved else {
                emit(.actionNotSaved(requestKind: payload["type"] as? String ?? "action"))
                return nil
            }
        }
        // The write runs on the socket queue (FIFO with other writes);
        // the caller never blocks on it. If the socket died after the
        // reachability check, `write` re-applies the disconnected policy.
        queue.async {
            guard let payload = (try? JSONSerialization.jsonObject(with: encoded)) as? [String: Any] else { return }
            self.write(
                payload, envelopeRequestId: envelopeRequestId,
                queueIfDisconnected: queueIfDisconnected, reportIfDisconnected: reportIfDisconnected)
        }
        return envelopeRequestId
    }

    private enum DisconnectedSendOutcome {
        case sent(String), retained(String), rejected

        func requestId(includingRetained: Bool = false) -> String? {
            switch self {
            case .sent(let id): return id
            case .retained(let id): return includingRetained ? id : nil
            case .rejected: return nil
            }
        }
    }

    /// A send while the socket is down is a transport condition, not an
    /// engine-reported error. Idempotent reads are held and delivered on
    /// reconnect when the caller opts in with `queueIfDisconnected`;
    /// retainable user mutations are kept for explicit Retry; everything
    /// else reported as typed `.notConnected` and dropped. Thread-safe.
    private func handleDisconnectedSend(
        _ payload: [String: Any], envelopeRequestId: String,
        queueIfDisconnected: Bool, reportIfDisconnected: Bool
    ) -> DisconnectedSendOutcome {
        let kind = (payload["type"] as? String) ?? "unknown"
        // An unqueued board fetch is never sent, so it has no reply to time.
        if !queueIfDisconnected { populationTiming.discardSend(requestId: envelopeRequestId) }
        if queueIfDisconnected {
            Self.log.info("queued \(kind, privacy: .public) while disconnected; will send on reconnect")
            // Tree reads supersede by product even when fetch_seq changes;
            // other reads preserve their existing exact-payload identity.
            if let data = try? JSONSerialization.data(withJSONObject: payload, options: [.sortedKeys]) {
                let treeProductID = kind == "get_work_tree" ? payload["product_id"] as? String : nil
                let retired = queuedReads.withLock { state in
                    let previous = state
                    state.removeAll { treeProductID != nil ? $0.treeProductID == treeProductID : $0.data == data }
                    state.append((envelopeRequestId, data, treeProductID))
                    if state.count > Self.maxQueuedReads { state.removeFirst(state.count - Self.maxQueuedReads) }
                    return previous.filter { old in !state.contains { $0.id == old.id } }
                }
                for item in retired {
                    populationTiming.discardSend(requestId: item.id)
                    if let productID = item.treeProductID {
                        onQueuedWorkTreeRetired?(productID, item.id)
                    }
                }
            } else {
                emit(.notConnected(requestKind: kind))
                return .rejected
            }
            return .sent(envelopeRequestId)
        }
        if !reportIfDisconnected {
            Self.log.info("skipped \(kind, privacy: .public) while disconnected; caller retries on reconnect")
            return .rejected
        }
        let retention = retainUnsent(payload, envelopeRequestId: envelopeRequestId)
        if retention == .full {
            emit(.actionNotSaved(requestKind: kind))
            return .rejected
        }
        emit(.notConnected(requestKind: kind))
        return retention == .retained ? .retained(envelopeRequestId) : .rejected
    }

    func isAwaitingRetry(_ requestId: String) -> Bool {
        ledger.withLock { $0.unsent.contains { $0.id == requestId } }
    }

    private enum RetentionOutcome { case retained, ineligible, full }

    /// Explicit outcome prevents a rejected action being described as saved.
    private func retainUnsent(_ payload: [String: Any], envelopeRequestId: String) -> RetentionOutcome {
        let kind = (payload["type"] as? String) ?? "unknown"
        guard Self.isRetainable(payload),
              let data = try? JSONSerialization.data(withJSONObject: payload, options: [.sortedKeys])
        else {
            Self.log.info("not retaining \(kind, privacy: .public); not an eligible user mutation")
            return .ineligible
        }
        return retainUnsent(data, id: envelopeRequestId, kind: kind)
    }

    private func retainUnsent(_ data: Data, id: String, kind: String) -> RetentionOutcome {
        let retained = ledger.withLock { state -> Bool in
            guard state.unsent.count + state.scheduled.count < Self.maxUnsentActions else { return false }
            state.unsent.append((id: id, data: data))
            return true
        }
        Self.log.info("\(retained ? "retained" : "dropped (buffer full)", privacy: .public) \(kind, privacy: .public); awaiting explicit retry")
        return retained ? .retained : .full
    }

    /// Only actions never handed to Network.framework are eligible. Once a
    /// write is attempted its delivery is uncertain, so it must not be replayed.
    func retryUnsentActions() -> Bool {
        guard reachableState.withLock({ $0 }) else { return false }
        let actions = ledger.withLock { state -> [(id: String, data: Data)] in
            // Reuse each action's original envelope id so a reply to the retried
            // send still correlates with the caller's pending state.
            let drained = state.unsent
            state.unsent.removeAll()
            for action in drained { state.scheduled[action.id] = action.data }
            // Registered before the write so a fast reply cannot race it.
            state.retried.formUnion(drained.map(\.id))
            return drained
        }
        queue.async {
            for action in actions {
                guard let payload = (try? JSONSerialization.jsonObject(with: action.data)) as? [String: Any] else {
                    self.ledger.withLock { _ = $0.retried.remove(action.id) }
                    continue
                }
                self.write(payload, envelopeRequestId: action.id)
            }
        }
        return true
    }

    @discardableResult
    func discardUnsentActions() -> [String] {
        ledger.withLock { state in
            let discardedIds = state.unsent.map(\.id)
            for action in state.unsent {
                if let payload = (try? JSONSerialization.jsonObject(with: action.data)) as? [String: Any],
                   payload["type"] as? String == "move_work_item_on_board",
                   let taskID = payload["id"] as? String {
                    state.retryAdmissionTasks.remove(taskID)
                }
            }
            state.unsent.removeAll()
            return discardedIds
        }
    }

    func finishAdmissionRetry(taskID: String) {
        let finished = ledger.withLock { state in
            state.retryAdmissionTasks.remove(taskID) != nil && state.retried.isEmpty && state.retryAdmissionTasks.isEmpty
        }
        if finished { emit(.retriedActionsStatus(message: nil)) }
    }

    /// The user has checked the outcome of every action reported uncertain.
    func acknowledgeUncertainActions() {
        ledger.withLock { $0.uncertain.removeAll() }
    }

    var hasUnsentActions: Bool { ledger.withLock { !$0.unsent.isEmpty } }
    var hasRetriedActions: Bool { ledger.withLock { !$0.retried.isEmpty || !$0.retryAdmissionTasks.isEmpty } }

    func hasRoomForDisconnectedActions(_ count: Int = 1) -> Bool {
        ledger.withLock { $0.unsent.count + $0.scheduled.count + count <= Self.maxUnsentActions }
    }

    func hasUnsentAction(kind: String) -> Bool {
        ledger.withLock { state in
            state.unsent.contains {
                ((try? JSONSerialization.jsonObject(with: $0.data)) as? [String: Any])?["type"] as? String == kind
            }
        }
    }

    /// Task ids whose drag (admission check or board move) is parked in the
    /// unsent queue awaiting Retry, as opposed to in flight or settled.
    func unsentDragTaskIDs() -> Set<String> {
        ledger.withLock { state in
            var ids = Set<String>()
            for action in state.unsent {
                guard let payload = (try? JSONSerialization.jsonObject(with: action.data)) as? [String: Any] else { continue }
                switch payload["type"] as? String {
                case "evaluate_dispatch_admission": if let id = payload["work_item_id"] as? String { ids.insert(id) }
                case "move_work_item_on_board": if let id = payload["id"] as? String { ids.insert(id) }
                default: break
                }
            }
            return ids
        }
    }

    /// Test hooks.
    var unsentActionCountForTesting: Int { ledger.withLock { $0.unsent.count } }
    var unsentPayloadsForTesting: [[String: Any]] {
        let blobs = ledger.withLock { state in state.unsent.map(\.data) }
        return blobs.compactMap { (try? JSONSerialization.jsonObject(with: $0)) as? [String: Any] }
    }
    var awaitingReplyCountForTesting: Int { ledger.withLock { $0.awaiting.count } }
    var uncertainActionsForTesting: [String: String] { ledger.withLock { $0.uncertain } }
    var failedWriteCompletionsForTesting: Int { failedWriteCompletions.withLock { $0 } }

    private static let log = Logger(subsystem: "Boss", category: "EngineClient")
    private static let maxQueuedReads = 64
    private let queuedReads = OSAllocatedUnfairLock(
        initialState: [(id: String, data: Data, treeProductID: String?)]()
    )

    /// Number of reads waiting for a connection. Test hook.
    var queuedReadCountForTesting: Int { queuedReads.withLock { $0.count } }

    func isReadQueued(requestId: String) -> Bool {
        queuedReads.withLock { $0.contains { $0.id == requestId } }
    }

    /// Products whose post-connect tree has been issued on the current
    /// connection, by either the queue flush or the connect handler, so
    /// whichever runs second does not send a duplicate.
    private let connectTreeClaims = OSAllocatedUnfairLock(initialState: Set<String>())

    /// True when the caller may send the connect-time tree for `productId`
    /// (the queue flush has not already sent one on this connection).
    func claimConnectTree(productId: String) -> Bool {
        connectTreeClaims.withLock { $0.insert(productId).inserted }
    }

    func resetConnectTreeClaims() {
        connectTreeClaims.withLock { $0.removeAll() }
    }

    func flushQueuedReads() {
        let drained = queuedReads.withLock { state -> [(id: String, data: Data, treeProductID: String?)] in
            let copy = state.map { (id: $0.id, data: $0.data, treeProductID: $0.treeProductID) }
            state.removeAll()
            return copy
        }
        for item in drained {
            if let productID = item.treeProductID, !claimConnectTree(productId: productID) {
                populationTiming.discardSend(requestId: item.id)
                continue
            }
            guard let payload = (try? JSONSerialization.jsonObject(with: item.data)) as? [String: Any] else { continue }
            if let productID = item.treeProductID {
                onWorkTreeRequested?(productID, item.id)
            }
            if simulateConnectedForTesting { continue }
            write(payload, envelopeRequestId: item.id)
        }
    }

    @discardableResult
    private func write(
        _ payload: [String: Any], envelopeRequestId: String,
        queueIfDisconnected: Bool = false, reportIfDisconnected: Bool = true
    ) -> String? {
        guard let connection else {
            let (retained, finished) = ledger.withLock { state in
                let reserved = state.scheduled.removeValue(forKey: envelopeRequestId)
                if let reserved { state.unsent.append((id: envelopeRequestId, data: reserved)) }
                let finished = state.retried.remove(envelopeRequestId) != nil && state.retried.isEmpty && state.retryAdmissionTasks.isEmpty
                return (reserved != nil, finished)
            }
            if finished { emit(.retriedActionsStatus(message: nil)) }
            if retained {
                emit(.notConnected(requestKind: payload["type"] as? String ?? "action"))
                return nil
            }
            return handleDisconnectedSend(
                payload, envelopeRequestId: envelopeRequestId,
                queueIfDisconnected: queueIfDisconnected, reportIfDisconnected: reportIfDisconnected).requestId()
        }
        do {
            let envelope: [String: Any] = [
                "request_id": envelopeRequestId,
                "payload": payload,
            ]
            var data = try JSONSerialization.data(withJSONObject: envelope, options: [])
            data.append(0x0A)

            if payload["type"] as? String == "merge_when_ready" {
                MergeRequestDiagnostics.record("request_sent", requestID: envelopeRequestId, direction: "app→engine", body: payload)
            }

            if payload["type"] as? String == "recreate_coordinator" {
                IpcLog.shared.log(requestId: envelopeRequestId, direction: "app→engine",
                                  kind: "coordinator_reset_rpc_send", body: payload)
            }

            // Track every user mutation independently of replay eligibility.
            if Self.isUserMutation(payload),
               let saved = try? JSONSerialization.data(withJSONObject: payload, options: [.sortedKeys]) {
                let generation = connectionGeneration
                let moveTaskID = payload["type"] as? String == "move_work_item_on_board" ? payload["id"] as? String : nil
                ledger.withLock { state in
                    state.scheduled.removeValue(forKey: envelopeRequestId)
                    state.awaiting[envelopeRequestId] = (saved, generation)
                    if let moveTaskID, state.retryAdmissionTasks.remove(moveTaskID) != nil {
                        state.retried.insert(envelopeRequestId)
                    }
                }
            }

            populationTiming.sendWritten(
                requestId: envelopeRequestId, on: populationConnectionKey(connectionGeneration))
            beforeWriteHook.withLock { $0 }?(envelopeRequestId, connectionGeneration)
            if payload["type"] as? String == "list_executions" {
                ExecutionHistoryTiming.record("socket_write", taskID: payload["work_item_id"] as? String ?? "", requestID: envelopeRequestId)
            }
            connection.send(content: data, completion: .contentProcessed { [weak self] error in
                guard let self else { return }
                if let error {
                    self.failedWriteCompletions.withLock { $0 += 1 }
                    // Failed completion does not prove that the peer received no bytes.
                    // Teardown reports unanswered writes as uncertain, never replayable.
                    guard self.connection === connection else { return }
                    self.emit(.transportError(message: "socket send failed: \(error.localizedDescription)"))
                    self.closeConnection(reason: "send failed: \(error.localizedDescription)")
                }
            })
            return envelopeRequestId
        } catch {
            ledger.withLock { _ = $0.scheduled.removeValue(forKey: envelopeRequestId) }
            populationTiming.discardSend(requestId: envelopeRequestId)
            emit(.error(message:"failed to encode payload: \(error.localizedDescription)"))
            return nil
        }
    }

    /// Records that `connection` has terminated. Returns `false` if it was
    /// already reported (the receive path and the state handler can both
    /// observe one drop), in which case the caller must do nothing more.
    /// Clears `self.connection` only if it is still the terminated one, so a
    /// late callback never clobbers its replacement.
    private func terminate(_ connection: NWConnection, generation: Int) -> Bool {
        guard terminationLatch.markTerminated(generation) else { return false }
        if self.connection === connection || self.connection == nil {
            self.connection = nil
            reachableState.withLock { $0 = false }
        }
        return true
    }

    private func receiveNext() {
        guard let connection else { return }
        connection.receive(minimumIncompleteLength: 1, maximumLength: 64 * 1024) {
            [weak self] data, _, isComplete, error in
            guard let self, self.connection === connection else { return }

            if let error {
                self.emit(.transportError(message: "socket receive failed: \(error.localizedDescription)"))
                self.closeConnection(reason: "receive failed: \(error.localizedDescription)")
                return
            }

            if let data, !data.isEmpty {
                self.buffer.append(data)
                // Framing only; JSON decode happens on the decode queue so
                // this queue keeps reading the socket.
                let recvNanos = PopulationTiming.now()
                if !self.handOff(self.frameLines(), recvNanos: recvNanos), !isComplete {
                    // Backlog over bound: stop reading until `onResume`.
                    self.readPause.pause(self.connection)
                    return
                }
            }

            if isComplete {
                self.closeConnection(reason: "engine closed the connection")
                return
            }

            self.receiveNext()
        }
    }

    /// Emit `.disconnected` only after lines already handed to the decoder
    /// have been decoded and emitted, so stale replies from the dropped
    /// connection never arrive after the disconnect.
    private func emitDisconnectedAfterPendingLines() {
        let generation = connectionGeneration
        afterPendingFrames { [weak self] in
            guard let self else { return }
            // After the pending lines, so replies already received still match.
            self.populationTiming.discardSends(writtenOn: self.populationConnectionKey(generation))
            // Only ids that became uncertain on THIS drop are reported; earlier
            // ones were already surfaced and stay until acknowledged.
            let (fresh, hadPending) = self.ledger.withLock { state -> ([(id: String, kind: String)], Bool) in
                let pending = state.awaiting.filter { $0.value.generation == generation }
                var fresh = [(id: String, kind: String)]()
                for id in pending.keys.sorted() {
                    if let data = state.awaiting.removeValue(forKey: id)?.data,
                       let payload = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any] {
                        let kind = payload["type"] as? String ?? "action"
                        if !Self.isSideEffectFree(kind: kind) {
                            state.uncertain[id] = kind
                            fresh.append((id, kind))
                        }
                    }
                    state.retried.remove(id)
                }
                return (fresh, !pending.isEmpty)
            }
            if !fresh.isEmpty {
                let actions = fresh.map { Self.describeAction(kind: $0.kind) }.joined(separator: ", ")
                self.emit(.retriedActionsStatus(message: "Connection lost before confirmation: \(actions). Check whether these actions completed before trying again."))
            } else if hadPending {
                // Only read-only evaluations were in flight: settle the retry state.
                self.emit(.retriedActionsStatus(message: nil))
            }
            self.emit(.disconnected)
        }
    }

    private func populationConnectionKey(_ generation: Int) -> PopulationTiming.ConnectionKey {
        PopulationTiming.ConnectionKey(client: ObjectIdentifier(self), generation: generation)
    }

    /// Pull every complete line out of `buffer`. Framing only — no JSON
    /// work — so the socket-reading queue stays cheap per chunk.
    private func frameLines() -> [Data] {
        var lines: [Data] = []
        while true {
            let searchStart = buffer.index(buffer.startIndex, offsetBy: unscannedPrefixLength)
            guard let newline = buffer[searchStart...].firstIndex(of: 0x0A) else {
                // No delimiter in the unscanned tail; remember how much of
                // `buffer` we've already ruled out so the next chunk's
                // arrival only scans what's new.
                unscannedPrefixLength = buffer.count
                return lines
            }
            let lineData = Data(buffer[..<newline])
            buffer.removeSubrange(...newline)
            unscannedPrefixLength = 0
            if !lineData.isEmpty {
                lines.append(lineData)
            }
        }
    }

    /// Parse one complete engine frame and emit its event(s). Runs on the
    /// lane's decode queue (never the socket-reading queue) in production.
    private func decodeLine(_ lineData: Data, lineRecvNanos: UInt64, on lane: DecodeLane) {
        let generation = lane.generation
        guard lane.rejectedGeneration != generation else { return }
        let lineByteCount = lineData.count
        let stageDecodeStartNanos = applyStageProbe != nil ? PopulationTiming.now() : 0
        defer { lane.activeDecodeContext = nil }

        let envelope: [String: Any]
        var payload: [String: Any]
        var type: String
        do {
            (envelope, payload, type) = try Self.decodeEnvelope(lineData)
        } catch {
            Self.logInvalidFrame(lineData, error: String(describing: error))
            lane.rejectedGeneration = generation
            queue.async { [weak self] in
                guard let self, self.connectionGeneration == generation else { return }
                self.closeConnection(reason: "invalid frame from engine")
            }
            return
        }
        if lane.lane == .overtaking, Self.orderedOnlyTypes.contains(type) {
            _ = handoff.enqueue([(lineData, lineRecvNanos)])
            return
        }
        let originalWireType = type
        var deltaApplyMs: Double = 0
        if applyStageProbe != nil {
            let pending = lane.lane == .overtaking ? overtakingHandoff.pendingBytes : handoff.pendingBytes
            lane.activeDecodeContext = DecodeLane.DecodeContext(
                type: originalWireType,
                recvNanos: lineRecvNanos,
                decodeStartNanos: stageDecodeStartNanos,
                byteCount: lineByteCount,
                decodePendingBytes: pending
            )
        }
        // A full board consumes its pending timing entry below; any other
        // reply to a board fetch ends it here.
        defer {
            if let id = envelope["request_id"] as? String { populationTiming.discardSend(requestId: id) }
        }
        var doneCountsOnly = false
        var deltaSequence: UInt64?
        var deltaBaseSequence: UInt64?
        var predecodedSnapshot: ParsedWorkTreeDeltaCache.Snapshot?
        if type == "work_tree_update" {
            if let update = payload["update"] as? [String: Any] {
                deltaSequence = update["sequence"] as? UInt64
                if let base = update["base_sequence"] as? UInt64,
                   let changes = update["changes"] as? [String: Any] {
                    deltaBaseSequence = base
                    doneCountsOnly = Set(changes.keys).isSubset(of: ["done_sections", "dependency_refs"])
                }
            }
            let parsers = workTreeParsers
            let deltaStart = applyStageProbe != nil ? PopulationTiming.now() : 0
            let appliedSnapshot: ParsedWorkTreeDeltaCache.Snapshot? = (payload["update"] as? [String: Any])
                .flatMap { parsedWorkTreeCache.apply($0, parsers: parsers) }
            if let probe = applyStageProbe {
                deltaApplyMs = BoardApplyStageProbe.ms(PopulationTiming.now() &- deltaStart)
                lane.activeDecodeContext?.deltaApplyMs = deltaApplyMs
                probe.recordWorkTreeDeltaOutcome(baseNil: deltaBaseSequence == nil, cacheMiss: appliedSnapshot == nil)
            }
            guard let snapshot = appliedSnapshot else {
                emit(.boardReadFailed(requestId: envelope["request_id"] as? String))
                if let update = payload["update"] as? [String: Any],
                   let productID = update["product_id"] as? String {
                    sendGetWorkTree(productId: productID, flow: .itemRefetch, delta: false)
                }
                return
            }
            predecodedSnapshot = snapshot
            type = "work_tree"
        } else if type == "work_tree" {
            parsedWorkTreeCache.resetBase()
            applyStageProbe?.recordWorkTreeResetBase()
        }
        let envelopeRequestId = envelope["request_id"] as? String
        if type == "executions_list" {
            ExecutionHistoryTiming.record("received", taskID: payload["work_item_id"] as? String ?? "",
                                          requestID: envelopeRequestId ?? "", nanos: lineRecvNanos)
        }
        let isAdmissionReply = type == "dispatch_admission_evaluated"
        // The request this reply answers, as the ledger recorded it when it was
        // written (under the id it actually carried, so a Retry's fresh id
        // still resolves). Used to attribute a failed reply to its own card.
        var answeredRequest: [String: Any]?
        if let id = envelopeRequestId, type != "review_terminal_progress" {
            let (finished, sentData) = ledger.withLock { state -> (Bool, Data?) in
                let sent = state.awaiting.removeValue(forKey: id)
                guard state.retried.remove(id) != nil else { return (false, sent?.data) }
                if isAdmissionReply, let sent,
                   let request = (try? JSONSerialization.jsonObject(with: sent.data)) as? [String: Any],
                   let taskID = request["work_item_id"] as? String {
                    state.retryAdmissionTasks.insert(taskID)
                }
                return (state.retried.isEmpty && state.retryAdmissionTasks.isEmpty, sent?.data)
            }
            answeredRequest = sentData.flatMap { (try? JSONSerialization.jsonObject(with: $0)) as? [String: Any] }
            if finished { emit(.retriedActionsStatus(message: nil)) }
        }

        if answeredRequest?["type"] as? String == "merge_when_ready"
            || type == "merge_confirmation_required" || type == "merge_when_ready_accepted" {
            var detail = payload
            if detail["work_item_id"] == nil { detail["work_item_id"] = answeredRequest?["work_item_id"] }
            MergeRequestDiagnostics.record("reply", requestID: envelopeRequestId ?? "", direction: "engine→app", body: detail)
        }
        if decodeBoardReply(type: type, payload: payload, envelope: envelope, answeredRequest: answeredRequest, lineRecvNanos: lineRecvNanos, lineByteCount: lineByteCount, doneCountsOnly: doneCountsOnly, deltaSequence: deltaSequence, deltaBaseSequence: deltaBaseSequence, predecodedSnapshot: predecodedSnapshot) { return }
        if decodeReviewReply(type: type, payload: payload, requestId: envelopeRequestId, answeredRequest: answeredRequest) { return }
        if decodeReportReply(type: type, payload: payload, requestId: envelopeRequestId) { return }
        if decodeSettingsReply(type: type, payload: payload, requestId: envelopeRequestId) { return }
        _ = decodeActionReply(type: type, payload: payload, requestId: envelopeRequestId)
    }

    // Keep reply families in separate stack frames: the large event values in a
    // single unoptimized switch can exhaust a Dispatch worker thread stack.
    @inline(never)
    private func decodeBoardReply(
        type: String, payload: [String: Any], envelope: [String: Any],
        answeredRequest: [String: Any]?, lineRecvNanos: UInt64, lineByteCount: Int,
        doneCountsOnly: Bool, deltaSequence: UInt64?, deltaBaseSequence: UInt64?,
        predecodedSnapshot: ParsedWorkTreeDeltaCache.Snapshot? = nil
    ) -> Bool {
        let envelopeRequestId = envelope["request_id"] as? String
        switch type {
        case "topic_event":
            let topic = payload["topic"] as? String ?? ""
            guard let eventPayload = payload["event"] as? [String: Any],
                  let eventType = eventPayload["type"] as? String
            else {
                break
            }
            if eventType == "work_invalidated" {
                let productId = eventPayload["product_id"] as? String
                let itemIds = eventPayload["item_ids"] as? [String] ?? []
                let reason = eventPayload["reason"] as? String
                emit(.workInvalidated(
                    topic: topic,
                    productId: productId,
                    itemIds: itemIds,
                    invalidationClass: InvalidationClass(wire: eventPayload["class"] as? String),
                    reason: reason
                ))
            } else if eventType == "resync_required" {
                emit(.resyncRequired)
            } else if eventType == "worker_pane_capture",
                      let capture = RemotePaneCapture(wire: eventPayload) {
                emit(.workerPaneCapture(capture))
            } else if eventType == "coordinator_chat",
                      let chatEvent = parseCoordinatorChatTopicEvent(eventPayload) {
                emit(.coordinatorChatTopicEvent(chatEvent))
            } else if eventType == "worker_conversation",
                      let conversation = parseWorkerConversationTopicEvent(eventPayload) {
                emit(.workerConversation(conversation))
            }
        case "worker_conversation", "probe_delivered", "probe_queued", "probe_refused", "worker_pane_interrupted":
            if let event = parseWorkerConversationReply(type: type, payload: payload, requestId: envelopeRequestId) {
                emit(.workerConversation(event))
            }
        case "products_list":
            let products = (payload["products"] as? [[String: Any]] ?? []).compactMap(parseProduct)
            emit(.productsList(products: products))
        case "projects_list":
            let productId = payload["product_id"] as? String ?? ""
            let projects = (payload["projects"] as? [[String: Any]] ?? []).compactMap(parseProject)
            emit(.projectsList(productId: productId, projects: projects))
        case "work_tree":
            let selection = doneRequests.take(requestID: envelopeRequestId)
            let revision = envelope["revision"] as? UInt64
            let snapshot: ParsedWorkTreeDeltaCache.Snapshot
            if let predecodedSnapshot {
                snapshot = predecodedSnapshot
            } else {
                guard let productPayload = payload["product"] as? [String: Any],
                      let product = parseProduct(productPayload)
                else {
                    emit(.boardReadFailed(requestId: envelopeRequestId))
                    break
                }
                let doneSummaries = (payload["done_sections"] as? [[String: Any]] ?? []).compactMap(WorkDoneSummary.init)
                let doneReferences = (payload["dependency_refs"] as? [[String: Any]] ?? []).compactMap {
                    parseTask(ParsedWorkTreeDeltaCache.enrichReference($0, productID: product.id))
                }
                if doneCountsOnly {
                    snapshot = ParsedWorkTreeDeltaCache.Snapshot(
                        product: product, projects: [], tasks: [], chores: [], taskRuntimes: [],
                        dependencies: [], ideas: [], attentionItems: [], attentionGroups: [],
                        attentionMembers: [], plannerRuns: [], doneSummaries: doneSummaries,
                        doneReferences: doneReferences, parsedTaskCount: 0, parsedChoreCount: 0
                    )
                } else {
                    let projects = (payload["projects"] as? [[String: Any]] ?? []).compactMap(parseProject)
                    let tasks = (payload["tasks"] as? [[String: Any]] ?? []).compactMap(parseTask)
                    let chores = (payload["chores"] as? [[String: Any]] ?? []).compactMap(parseTask)
                    let taskRuntimes = (payload["task_runtimes"] as? [[String: Any]] ?? [])
                        .compactMap(parseTaskRuntime)
                    let dependencies = parseWorkItemDependencies(payload)
                    let ideas = (payload["ideas"] as? [[String: Any]] ?? [])
                        .compactMap { decodeWire(WorkIdea.self, from: $0) }
                    snapshot = ParsedWorkTreeDeltaCache.Snapshot(
                        product: product,
                        projects: projects,
                        tasks: tasks,
                        chores: chores,
                        taskRuntimes: taskRuntimes,
                        dependencies: dependencies,
                        ideas: ideas,
                        attentionItems: (payload["attention_items"] as? [[String: Any]] ?? []).compactMap(parseAttentionItem),
                        attentionGroups: (payload["attention_groups"] as? [[String: Any]] ?? []).compactMap(parseAttentionGroup),
                        attentionMembers: (payload["attention_members"] as? [[String: Any]] ?? []).compactMap(parseAttention),
                        plannerRuns: (payload["planner_runs"] as? [[String: Any]] ?? [])
                            .compactMap { decodeWire(PlannerRunSummary.self, from: $0) },
                        doneSummaries: doneSummaries,
                        doneReferences: doneReferences,
                        parsedTaskCount: tasks.count,
                        parsedChoreCount: chores.count
                    )
                }
            }
            let doneMetadata = WorkDoneMetadata(
                selection: selection,
                summaries: snapshot.doneSummaries,
                references: snapshot.doneReferences,
                countsOnly: doneCountsOnly,
                deltaSequence: deltaSequence,
                deltaBaseSequence: deltaBaseSequence,
                changedItemIDs: snapshot.changedItemIDs
            )
            if doneCountsOnly {
                emit(.workTree(product: snapshot.product, projects: [], tasks: [], chores: [], taskRuntimes: [],
                               dependencies: [], ideas: [], requestId: envelopeRequestId,
                               revision: revision, doneMetadata: doneMetadata))
                return true
            }
            // Population-timing: this decode runs on the decode queue
            // (off main). `lineRecvNanos` is taken at framing time, so the
            // decode segment includes time the line waited behind earlier
            // decodes. Record request→reply + decode duration, payload
            // size, and item cardinalities so timing correlates with the
            // ~1,908-item real population. The decoded context is
            // stashed FIFO per product for the upcoming @MainActor apply.
            let decodeEndNanos = PopulationTiming.now()
            populationTiming.workTreeDecoded(
                productId: snapshot.product.id,
                requestId: envelopeRequestId,
                lineRecvNanos: lineRecvNanos,
                decodeEndNanos: decodeEndNanos,
                payloadBytes: lineByteCount,
                projects: snapshot.projects.count,
                tasks: snapshot.tasks.count,
                revisions: snapshot.tasks.filter { $0.kind == "revision" }.count,
                chores: snapshot.chores.count,
                taskRuntimes: snapshot.taskRuntimes.count,
                dependencies: snapshot.dependencies.count
            )
            PopulationSignpost.signposter.emitEvent(
                PopulationSignpost.Name.decode,
                "product=\(snapshot.product.id) items=\(snapshot.tasks.count + snapshot.chores.count) bytes=\(lineByteCount)"
            )
            emit(.workTree(
                product: snapshot.product,
                projects: snapshot.projects,
                tasks: snapshot.tasks,
                chores: snapshot.chores,
                taskRuntimes: snapshot.taskRuntimes,
                dependencies: snapshot.dependencies,
                ideas: snapshot.ideas,
                attentionItems: snapshot.attentionItems,
                attentionGroups: snapshot.attentionGroups,
                attentionMembers: snapshot.attentionMembers,
                plannerRuns: snapshot.plannerRuns,
                requestId: envelopeRequestId, revision: revision, doneMetadata: doneMetadata
            ))
        case "done_history_page":
            if let raw = payload["page"] as? [String: Any], let page = parseDoneHistoryPage(raw) {
                emit(.doneHistoryPage(page, requestID: envelopeRequestId))
            } else {
                emit(.workError(message: "The completed tasks response could not be read.", requestId: envelopeRequestId))
            }
        case "work_repository_urls":
            if let product = payload["product_id"] as? String, let urls = payload["urls"] as? [String] {
                emit(.workRepositoryURLs(productID: product, urls: urls))
            }
        case "work_runtime_patch":
            guard let productId = payload["product_id"] as? String else {
                emit(.boardReadFailed(requestId: envelopeRequestId))
                break
            }
            var cards: [WorkRuntimePatchCard] = []
            var isComplete = true
            for entry in payload["items"] as? [[String: Any]] ?? [] {
                if let card = parseWorkRuntimePatchCard(entry) {
                    cards.append(card)
                } else {
                    isComplete = false
                }
            }
            emit(.workRuntimePatch(
                productId: productId,
                cards: cards,
                absent: payload["absent"] as? [String] ?? [],
                isComplete: isComplete,
                requestId: envelopeRequestId, revision: envelope["revision"] as? UInt64
            ))
        case "work_item_created":
            guard let itemPayload = payload["item"] as? [String: Any],
                  let item = parseWorkItem(itemPayload)
            else {
                emit(.error(message: "received invalid work item payload from engine"))
                break
            }
            emit(.workItemCreated(item: item))
        case "work_items_created":
            let rawItems = payload["items"] as? [[String: Any]] ?? []
            let items = rawItems.compactMap(parseWorkItem)
            if !items.isEmpty {
                emit(.workItemsCreated(items: items))
            }
        case "critical_priority_requests":
            let requests = (payload["requests"] as? [[String: Any]] ?? []).compactMap(CriticalPriorityRequest.init)
            emit(.criticalPriorityRequests(requests))
        case "critical_priority_resolved":
            if let id = payload["id"] as? String { emit(.criticalPriorityResolved(id)) }
        case "work_item_updated":
            guard let itemPayload = payload["item"] as? [String: Any],
                  let item = parseWorkItem(itemPayload)
            else {
                emit(.workItemUpdateDecodeFailed(
                    message: "received invalid work item payload from engine",
                    requestId: envelopeRequestId
                ))
                break
            }
            emit(.workItemUpdated(item: item, revision: envelope["revision"] as? UInt64))
        case "project_tasks_reordered":
            let projectId = payload["project_id"] as? String ?? ""
            let taskIds = payload["task_ids"] as? [String] ?? []
            emit(.projectTasksReordered(projectId: projectId, taskIds: taskIds, requestId: envelopeRequestId))
        case "work_item_deleted":
            let id = payload["id"] as? String ?? ""
            guard !id.isEmpty else {
                break
            }
            emit(.workItemDeleted(id: id))
        case "pr_review_triggered":
            let workItemId = payload["work_item_id"] as? String ?? ""
            let prUrl = payload["pr_url"] as? String ?? ""
            let alreadyActive = payload["already_active"] as? Bool ?? false
            emit(.prReviewTriggered(
                workItemId: workItemId,
                prUrl: prUrl,
                alreadyActive: alreadyActive,
                requestId: envelopeRequestId
            ))
        case "work_error":
            let message = payload["message"] as? String ?? "unknown work error"
            // A refused "Add revision…" belongs to the parent card it was filed
            // against; the request itself (not the id it first carried) says
            // which, so this holds for a request retained and resent on Retry.
            if answeredRequest?["type"] as? String == "create_revision",
               let parentTaskID = answeredRequest?["parent_task_id"] as? String {
                emit(.revisionRefused(message: message, parentTaskID: parentTaskID))
                break
            }
            emit(.workError(message: message, requestId: envelopeRequestId))
        case "operator_decision_snapshot":
            if let raw = payload["questions"],
               let data = try? JSONSerialization.data(withJSONObject: raw),
               let questions = try? JSONDecoder().decode([DecisionNotification].self, from: data) {
                emit(.operatorDecisionSnapshot(questions: questions))
            }
        case "work_item_refused":
            let id = payload["id"] as? String ?? ""
            let message = payload["message"] as? String ?? "The engine refused that move."
            emit(.workItemRefused(
                id: id,
                code: payload["code"] as? String ?? "unknown",
                message: message,
                suggestedAction: payload["suggested_action"] as? String,
                requestId: envelopeRequestId
            ))
        case "operator_question_error":
            emit(.operatorQuestionError(
                message: OperatorQuestionFailure.message(from: payload["error"]),
                requestId: envelopeRequestId
            ))
        case "error":
            let message = payload["message"] as? String ?? "unknown engine error"
            emit(.error(message: message, requestId: envelopeRequestId))
        case "app_session_registered":
            // Only a completed handshake that then stays up counts as
            // "recovered": record when it happened, and let the disconnect
            // path decide (`attemptAfterDisconnect`) whether the session was
            // stable long enough to restart the backoff. Resetting here would
            // let a session that registers and is immediately dropped again
            // hot-loop reconnects at the shortest delay forever.
            // Socket state is confined to `queue`; decode runs elsewhere.
            let registeredGeneration = orderedLane.generation
            queue.async { [weak self] in
                guard let self, self.connectionGeneration == registeredGeneration, self.connection != nil else { return }
                self.sessionRegisteredAt = Date()
            }
            emit(.appSessionRegistered)
        case "engine_pool_config":
            let workerSlots = (payload["worker_slots"] as? NSNumber)?.intValue ?? 8
            let automationSlots = (payload["automation_slots"] as? NSNumber)?.intValue ?? 3
            let reviewSlots = (payload["review_slots"] as? NSNumber)?.intValue ?? 8
            let coordinatorModel = payload["coordinator_model"] as? String ?? "opus"
            let coordinatorEffort = payload["coordinator_effort"] as? String
            let coordinators = (payload["coordinators"] as? [String: Any]).flatMap(parseCoordinatorsConfigSnapshot)
            emit(.enginePoolConfig(
                workerSlots: workerSlots,
                automationSlots: automationSlots,
                reviewSlots: reviewSlots,
                coordinatorModel: coordinatorModel,
                coordinatorEffort: coordinatorEffort,
                coordinators: coordinators
            ))
        case "engine_request":
            guard
                let requestId = payload["request_id"] as? String,
                let request = payload["request"] as? [String: Any],
                let kind = request["kind"] as? String
            else {
                emit(.error(message:"engine_request missing required fields"))
                break
            }
            IpcLog.shared.log(
                requestId: requestId,
                direction: "engine→app",
                kind: kind,
                body: request
            )
            switch kind {
            case "attach_worker_pane":
                let runId = request["run_id"] as? String ?? ""
                let slotId = (request["slot_id"] as? NSNumber)?.intValue ?? 0
                let sessionName = request["session_name"] as? String ?? ""
                let tmuxSocketPath = request["tmux_socket_path"] as? String ?? ""
                let summary = request["summary"] as? String
                let taskTitle = request["task_title"] as? String
                emit(.engineRequest(
                    requestId: requestId,
                    request: .attachWorkerPane(EngineAttachRequest(
                        runId: runId,
                        slotId: slotId,
                        sessionName: sessionName,
                        tmuxSocketPath: tmuxSocketPath,
                        summary: summary,
                        taskTitle: taskTitle
                    ))
                ))
            case "attach_coordinator_pane":
                let backend: CoordinatorBackend
                if let rawBackend = request["backend"] {
                    guard
                        let rawBackendString = rawBackend as? String,
                        let parsedBackend = CoordinatorBackend(rawValue: rawBackendString)
                    else {
                        let message = "attach_coordinator_pane: unknown coordinator backend \(String(describing: rawBackend))"
                        sendAttachCoordinatorPaneResponse(
                            requestId: requestId,
                            result: .failure(.internalFailure(message))
                        )
                        emit(.error(message: message))
                        break
                    }
                    backend = parsedBackend
                } else {
                    backend = .terminal
                }
                let sessionName = request["session_name"] as? String ?? ""
                let spawnToken = request["spawn_token"] as? String ?? ""
                let model = request["model"] as? String ?? ""
                let effort = request["effort"] as? String
                let tmuxProgram = request["tmux_program"] as? String ?? ""
                let tmuxSocketPath = request["tmux_socket_path"] as? String ?? ""
                let newerInstalledClaudeVersion = request["coordinator_update_available_version"] as? String
                let newerInstalledAdapterVersion = request["coordinator_adapter_update_available_version"] as? String
                emit(.engineRequest(
                    requestId: requestId,
                    request: .attachCoordinatorPane(EngineCoordinatorAttachRequest(
                        sessionName: sessionName,
                        spawnToken: spawnToken,
                        model: model,
                        tmuxProgram: tmuxProgram,
                        tmuxSocketPath: tmuxSocketPath,
                        newerInstalledClaudeVersion: newerInstalledClaudeVersion,
                        newerInstalledAdapterVersion: newerInstalledAdapterVersion,
                        backend: backend,
                        effort: effort
                    ))
                ))
            case "detach_worker_pane":
                let runId = request["run_id"] as? String ?? ""
                emit(.engineRequest(requestId: requestId, request: .detachWorkerPane(runId: runId)))
            case "focus_worker_pane":
                let runId = request["run_id"] as? String ?? ""
                emit(.engineRequest(
                    requestId: requestId,
                    request: .focusWorkerPane(runId: runId)
                ))
            case "reveal_work_item":
                let workItemId = request["work_item_id"] as? String ?? ""
                let productId = request["product_id"] as? String ?? ""
                emit(.engineRequest(
                    requestId: requestId,
                    request: .revealWorkItem(workItemId: workItemId, productId: productId)
                ))
            case "open_document":
                let path = request["path"] as? String ?? ""
                emit(.engineRequest(requestId: requestId, request: .openDocument(path: path)))
            case "list_hosted_panes":
                emit(.engineRequest(requestId: requestId, request: .listHostedPanes))
            case "app_update":
                let opRaw = request["op"] as? String ?? ""
                guard let op = EngineAppUpdateOp(rawValue: opRaw) else {
                    emit(.error(message: "app_update: unknown op \(opRaw)"))
                    sendAppUpdateResponse(
                        requestId: requestId,
                        snapshot: EngineAppUpdateSnapshot(
                            status: .failed,
                            from: nil,
                            to: nil,
                            attempt: nil,
                            reason: "unknown app_update op",
                            appVersion: Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String ?? ""
                        )
                    )
                    break
                }
                emit(.engineRequest(requestId: requestId, request: .appUpdate(op)))
            default:
                emit(.error(message:"engine_request unknown kind: \(kind)"))
            }
        case "worker_live_states_delta":
            if let update = payload["update"] as? [String: Any],
               let event = workerLiveCache.apply(update, parse: parseWorkerLiveState) {
                emit(event)
            } else if workerLiveCache.requestResync() {
                sendListWorkerLiveStates()
            }
        case "worker_live_states_list":
            guard let raw = payload["states"] as? [[String: Any]] else {
                emit(.error(message: "worker_live_states_list missing states", requestId: envelopeRequestId))
                return true
            }
            let states = raw.compactMap(parseWorkerLiveState)
            guard states.count == raw.count else {
                emit(.error(message: "worker_live_states_list contains invalid state", requestId: envelopeRequestId))
                return true
            }
            guard WorkerLiveState.hasUniqueIds(states) else {
                emit(.error(message: "worker_live_states_list contains duplicate ids", requestId: envelopeRequestId))
                return true
            }
            let rawSections = payload["doing_sections"] as? [String: String] ?? [:]
            let sections = rawSections.compactMapValues(DoingSection.init(rawValue:))
            let rawDispatch = payload["queued_dispatch"] as? [String: [String: Any]] ?? [:]
            let queuedDispatch = rawDispatch.compactMapValues(QueuedDispatch.init(payload:))
            workerLiveCache.snapshot(sequence: payload["sequence"] as? UInt64, states: states,
                                     sections: sections, dispatch: queuedDispatch)
            emit(.workerLiveStatesList(states: states, doingSections: sections, queuedDispatch: queuedDispatch, requestID: envelopeRequestId))
        default:
            return false
        }
        return true
    }

    @inline(never)
    private func decodeReviewReply(
        type: String, payload: [String: Any], requestId envelopeRequestId: String?,
        answeredRequest: [String: Any]?
    ) -> Bool {
        switch type {
        case "pr_diff_result":
            do {
                let diff = try PRDiffSnapshot.decode(payload["diff"] ?? [:])
                emit(.prDiffResult(diff: diff, requestID: envelopeRequestId))
            } catch {
                emit(.workError(message: "The engine returned an invalid diff. Refresh to try again.", requestId: envelopeRequestId))
            }
        case "pr_file_contents_result":
            do {
                let contents = try PRFileContents.decode(payload["contents"] ?? payload)
                emit(.prFileContentsResult(contents: contents, requestID: envelopeRequestId))
            } catch {
                emit(.workError(message: "The engine returned invalid file contents.", requestId: envelopeRequestId))
            }
        case "project_design_doc_resolved":
            guard let outputPayload = payload["output"] as? [String: Any],
                  let outputData = try? JSONSerialization.data(withJSONObject: outputPayload),
                  let output = try? JSONDecoder().decode(
                    ResolveProjectDesignDocOutput.self,
                    from: outputData
                  )
            else {
                emit(.error(message: "received invalid project_design_doc_resolved payload"))
                break
            }
            emit(.projectDesignDocResolved(output: output))
        case "execution_labels_resolved":
            guard let labelPayloads = payload["labels"] as? [[String: Any]],
                  let labelData = try? JSONSerialization.data(withJSONObject: labelPayloads),
                  let labels = try? JSONDecoder().decode([ExecutionWorkLabel].self, from: labelData)
            else {
                emit(.error(message: "received invalid execution_labels_resolved payload"))
                break
            }
            emit(.executionLabelsResolved(labels: labels))
        case "review_guide_summary":
            if let summary = payload["summary"] as? [String: Any],
               let rootTaskId = summary["root_task_id"] as? String,
               let seriesId = summary["series_id"] as? String {
                emit(.reviewGuideFindings(
                    rootTaskId: rootTaskId,
                    seriesId: seriesId,
                    findings: ReviewGuideFindings.parse(summary["findings"])
                ))
            }
        case "review_guide_content":
            guard let versionId = payload["version_id"] as? String else {
                emit(.error(message: "received invalid review_guide_content payload"))
                break
            }
            let content: ReviewGuideVersionContent? = {
                guard let contentPayload = payload["content"] as? [String: Any],
                      let contentData = try? JSONSerialization.data(withJSONObject: contentPayload)
                else { return nil }
                return try? JSONDecoder().decode(ReviewGuideVersionContent.self, from: contentData)
            }()
            emit(.reviewGuideContent(versionId: versionId, content: content, requestId: envelopeRequestId))
        case "review_guide_retry_queued":
            guard let rootTaskId = payload["root_task_id"] as? String,
                  let attemptPayload = payload["attempt"] as? [String: Any],
                  let attemptData = try? JSONSerialization.data(withJSONObject: attemptPayload),
                  let attempt = try? JSONDecoder().decode(ReviewGuideAttempt.self, from: attemptData)
            else {
                emit(.error(message: "received invalid review_guide_retry_queued payload"))
                break
            }
            let alreadyRequested = (payload["already_requested"] as? NSNumber)?.boolValue ?? false
            emit(.reviewGuideRetryQueued(rootTaskId: rootTaskId, attempt: attempt, alreadyRequested: alreadyRequested, requestId: envelopeRequestId))
        case "review_guide_generation_refused":
            guard let rootTaskId = payload["root_task_id"] as? String,
                  let reason = payload["reason"] as? String,
                  let message = payload["message"] as? String
            else {
                emit(.error(message: "received invalid review_guide_generation_refused payload"))
                break
            }
            emit(.reviewGuideGenerationRefused(
                rootTaskId: rootTaskId,
                reason: reason,
                message: message,
                requestId: envelopeRequestId
            ))
        case "dispatch_admission_evaluated":
            guard let admissionPayload = payload["admission"] as? [String: Any],
                  let admissionData = try? JSONSerialization.data(withJSONObject: admissionPayload),
                  let admission = try? JSONDecoder().decode(DispatchAdmission.self, from: admissionData)
            else {
                // The reply never decoded, so only the request it answered can
                // say which card was waiting on it.
                emit(.dispatchAdmissionDecodeFailed(
                    message: "received invalid dispatch_admission_evaluated payload",
                    taskID: answeredRequest?["work_item_id"] as? String
                ))
                break
            }
            emit(.dispatchAdmissionEvaluated(admission: admission))
        case "product_design_docs_list":
            guard let statePayload = payload["state"] as? [String: Any],
                  let stateData = try? JSONSerialization.data(withJSONObject: statePayload),
                  let state = try? JSONDecoder().decode(DesignDocTreeState.self, from: stateData)
            else {
                emit(.error(message: "received invalid product_design_docs_list payload"))
                break
            }
            emit(.productDesignDocsList(
                productID: payload["product_id"] as? String ?? "",
                state: state
            ))
        case "product_design_doc_content":
            guard let contentPayload = payload["content"] as? [String: Any],
                  let contentData = try? JSONSerialization.data(withJSONObject: contentPayload),
                  let content = try? JSONDecoder().decode(DesignDocContent.self, from: contentData)
            else {
                emit(.error(message: "received invalid product_design_doc_content payload"))
                break
            }
            emit(.productDesignDocContent(
                ref: DesignDocRef(
                    repoRemoteURL: payload["repo_remote_url"] as? String ?? "",
                    path: payload["path"] as? String ?? "",
                    gitRef: payload["git_ref"] as? String ?? ""
                ),
                content: content
            ))
        case "conflict_resolutions_list":
            let raw = payload["attempts"] as? [[String: Any]] ?? []
            let attempts = raw.compactMap(parseConflictResolution)
            emit(.conflictResolutionsList(attempts: attempts))
        case "ci_remediations_list":
            let raw = payload["attempts"] as? [[String: Any]] ?? []
            let attempts = raw.compactMap(parseCiRemediation)
            emit(.ciRemediationsList(attempts: attempts))
        case "engine_attempts_list":
            let rawAttempts = payload["attempts"] as? [[String: Any]] ?? []
            let rawBackgroundWork = payload["background_work"] as? [[String: Any]] ?? []
            emit(.engineAttemptsList(
                attempts: rawAttempts.compactMap(parseEngineAttemptListEntry),
                backgroundWork: rawBackgroundWork.compactMap(parseBackgroundWorkItem),
                requestId: envelopeRequestId
            ))
        case "conflict_resolution":
            guard let raw = payload["attempt"] as? [String: Any],
                  let attempt = parseConflictResolution(raw)
            else {
                emit(.error(message: "received invalid conflict_resolution payload"))
                break
            }
            emit(.conflictResolution(attempt: attempt))
        case "ci_remediation":
            guard let raw = payload["attempt"] as? [String: Any],
                  let attempt = parseCiRemediation(raw)
            else {
                emit(.error(message: "received invalid ci_remediation payload"))
                break
            }
            emit(.ciRemediation(attempt: attempt))
        case "conflict_resolution_started":
            emit(.conflictResolutionStarted(
                productID: payload["product_id"] as? String ?? "",
                workItemID: payload["work_item_id"] as? String ?? "",
                attemptID: payload["attempt_id"] as? String ?? "",
                prURL: payload["pr_url"] as? String ?? "",
                attempt: (payload["attempt"] as? [String: Any]).flatMap(parseEngineAttemptListEntry)
            ))
        case "conflict_resolution_succeeded":
            emit(.conflictResolutionSucceeded(
                productID: payload["product_id"] as? String ?? "",
                workItemID: payload["work_item_id"] as? String ?? "",
                attemptID: payload["attempt_id"] as? String ?? "",
                prURL: payload["pr_url"] as? String ?? "",
                attempt: (payload["attempt"] as? [String: Any]).flatMap(parseEngineAttemptListEntry)
            ))
        case "conflict_resolution_failed":
            emit(.conflictResolutionFailed(
                productID: payload["product_id"] as? String ?? "",
                workItemID: payload["work_item_id"] as? String ?? "",
                attemptID: payload["attempt_id"] as? String ?? "",
                prURL: payload["pr_url"] as? String ?? "",
                failureReason: payload["failure_reason"] as? String ?? "",
                attempt: (payload["attempt"] as? [String: Any]).flatMap(parseEngineAttemptListEntry)
            ))
        case "conflict_resolution_abandoned":
            emit(.conflictResolutionAbandoned(
                productID: payload["product_id"] as? String ?? "",
                workItemID: payload["work_item_id"] as? String ?? "",
                attemptID: payload["attempt_id"] as? String ?? "",
                prURL: payload["pr_url"] as? String ?? "",
                failureReason: payload["failure_reason"] as? String ?? "",
                attempt: (payload["attempt"] as? [String: Any]).flatMap(parseEngineAttemptListEntry)
            ))
        case "ci_remediation_started":
            emit(.ciRemediationStarted(
                productID: payload["product_id"] as? String ?? "",
                workItemID: payload["work_item_id"] as? String ?? "",
                attemptID: payload["attempt_id"] as? String ?? "",
                prURL: payload["pr_url"] as? String ?? "",
                attemptKind: payload["attempt_kind"] as? String ?? "",
                attempt: (payload["attempt"] as? [String: Any]).flatMap(parseEngineAttemptListEntry)
            ))
        case "ci_remediation_succeeded":
            emit(.ciRemediationSucceeded(
                productID: payload["product_id"] as? String ?? "",
                workItemID: payload["work_item_id"] as? String ?? "",
                attemptID: payload["attempt_id"] as? String ?? "",
                prURL: payload["pr_url"] as? String ?? "",
                attempt: (payload["attempt"] as? [String: Any]).flatMap(parseEngineAttemptListEntry)
            ))
        case "ci_failure_cleared":
            emit(.ciFailureCleared(
                productID: payload["product_id"] as? String ?? "",
                workItemID: payload["work_item_id"] as? String ?? "",
                prURL: payload["pr_url"] as? String ?? "",
                attempt: (payload["attempt"] as? [String: Any]).flatMap(parseEngineAttemptListEntry)
            ))
        case "ci_remediation_failed":
            emit(.ciRemediationFailed(
                productID: payload["product_id"] as? String ?? "",
                workItemID: payload["work_item_id"] as? String ?? "",
                attemptID: payload["attempt_id"] as? String ?? "",
                prURL: payload["pr_url"] as? String ?? "",
                failureReason: payload["failure_reason"] as? String ?? "",
                attempt: (payload["attempt"] as? [String: Any]).flatMap(parseEngineAttemptListEntry)
            ))
        case "ci_remediation_abandoned":
            emit(.ciRemediationAbandoned(
                productID: payload["product_id"] as? String ?? "",
                workItemID: payload["work_item_id"] as? String ?? "",
                attemptID: payload["attempt_id"] as? String ?? "",
                prURL: payload["pr_url"] as? String ?? "",
                failureReason: payload["failure_reason"] as? String ?? "",
                attempt: (payload["attempt"] as? [String: Any]).flatMap(parseEngineAttemptListEntry)
            ))
        case "ci_remediation_exhausted":
            emit(.ciRemediationExhausted(
                productID: payload["product_id"] as? String ?? "",
                workItemID: payload["work_item_id"] as? String ?? "",
                prURL: payload["pr_url"] as? String ?? "",
                attemptsUsed: (payload["attempts_used"] as? NSNumber)?.intValue ?? 0,
                budget: (payload["budget"] as? NSNumber)?.intValue ?? 0
            ))
        default:
            return false
        }
        return true
    }

    // Report replies decode deeply nested `Decodable` trees, so they need
    // their own small frame: unoptimized frames for the other reply families
    // run to hundreds of KB of a ~512 KB Dispatch worker stack.
    @inline(never)
    private func decodeReportReply(
        type: String, payload: [String: Any], requestId envelopeRequestId: String?
    ) -> Bool {
        switch type {
        case "token_usage_rows":
            if let reportRaw = payload["report"],
               let report = TokenUsageRowsReport.parse(reportRaw) {
                emit(.tokenUsageRows(report: report, requestId: envelopeRequestId))
            } else {
                emit(.error(message: "received invalid token_usage_rows payload", requestId: envelopeRequestId))
            }
        case "token_usage_series":
            if let reportRaw = payload["report"],
               let report = TokenUsageSeriesReport.parse(reportRaw) {
                emit(.tokenUsageSeries(report: report, requestId: envelopeRequestId))
            } else {
                emit(.error(message: "received invalid token_usage_series payload", requestId: envelopeRequestId))
            }
        case "token_usage_stage_breakdown":
            decodeTokenUsageStageBreakdown(payload: payload, requestId: envelopeRequestId)
        case "experiment_outcomes_report":
            if let reportRaw = payload["report"],
               let report = ExperimentOutcomesReport.parse(reportRaw) {
                emit(.experimentOutcomesReport(report: report, requestId: envelopeRequestId))
            } else {
                emit(.error(message: "received invalid experiment_outcomes_report payload", requestId: envelopeRequestId))
            }
        case "review_yield_report":
            if let raw = payload["report"], let report = ReviewYieldReport.parse(raw) {
                emit(.reviewYieldReport(report: report, requestId: envelopeRequestId))
            } else {
                emit(.error(message: "Received invalid review_yield_report payload", requestId: envelopeRequestId))
            }
        case "finding_disposition_report":
            if let raw = payload["report"], let report = FindingDispositionReport.parse(raw) {
                emit(.findingDispositionReport(report: report, requestId: envelopeRequestId))
            } else {
                emit(.error(message: "Received invalid finding_disposition_report payload", requestId: envelopeRequestId))
            }
        case "sol_comparison_report":
            if let reportRaw = payload["report"],
               let report = SolComparisonReport.parse(reportRaw) {
                emit(.solComparisonReport(report: report, requestId: envelopeRequestId))
            } else {
                emit(.error(message: "received invalid sol_comparison_report payload", requestId: envelopeRequestId))
            }
        case "top_cost_consumers":
            if let reportRaw = payload["report"],
               let report = TopCostReport.parse(reportRaw) {
                emit(.topCostConsumers(report: report, requestId: envelopeRequestId))
            } else {
                emit(.error(message: "received invalid top_cost_consumers payload", requestId: envelopeRequestId))
            }
        case "work_item_cost_report":
            if let reportRaw = payload["report"],
               let report = TaskCostReport.parse(reportRaw) {
                emit(.workItemCostReport(report: report, requestId: envelopeRequestId))
            } else {
                emit(.error(message: "received invalid work_item_cost_report payload", requestId: envelopeRequestId))
            }
        case "work_item_history":
            if let raw = payload["history"], let history = WorkItemHistory.parse(raw) {
                emit(.workItemHistory(history: history, requestId: envelopeRequestId))
            } else {
                emit(.error(message: "Could not read the history response.", requestId: envelopeRequestId))
            }
        default:
            return false
        }
        return true
    }

    @inline(never)
    private func decodeSettingsReply(
        type: String, payload: [String: Any], requestId envelopeRequestId: String?
    ) -> Bool {
        switch type {
        case "feature_flag_cleanup":
            if let preview = FlagCleanupPreview.parse(payload) {
                emit(.featureFlagCleanup(preview, requestId: envelopeRequestId))
            }
        case "feature_flags_list":
            let raw = payload["flags"] as? [[String: Any]] ?? []
            let flags = raw.compactMap(parseFeatureFlag)
            let experiments = (payload["experiments"] as? [[String: Any]] ?? [])
                .compactMap(ExperimentListEntry.parse)
            emit(.featureFlagsList(flags: flags, experiments: experiments))
        case "feature_flag_set":
            let name = payload["name"] as? String ?? ""
            let enabled = (payload["enabled"] as? NSNumber)?.boolValue ?? false
            if !name.isEmpty {
                emit(.featureFlagSet(name: name, enabled: enabled))
            }
        case "board_population_progress":
            guard let productId = payload["product_id"] as? String,
                  let phase = payload["phase"] as? String
            else {
                break
            }
            emit(.boardPopulationProgress(
                productId: productId,
                phase: phase,
                stage: payload["stage"] as? String,
                elapsedMs: (payload["elapsed_ms"] as? NSNumber)?.intValue ?? 0,
                items: (payload["items"] as? NSNumber)?.intValue,
                bytes: (payload["bytes"] as? NSNumber)?.intValue
            ))
        case "engine_health_result":
            let report = payload["report"] as? [String: Any] ?? [:]
            let apiKeyPresent = (report["anthropic_api_key_present"] as? NSNumber)?.boolValue ?? false
            let rawIssues = report["issues"] as? [[String: Any]] ?? []
            let issues = rawIssues.compactMap(parseEngineHealthIssue)
            let rawConditions = report["conditions"] as? [[String: Any]] ?? []
            let conditions = rawConditions.compactMap(EngineCondition.decode)
            emit(.engineHealthResult(
                apiKeyPresent: apiKeyPresent,
                issues: issues,
                conditions: conditions
            ))
        case "driver_traffic_split_result":
            let raw = payload["split"] as? [String: Any] ?? [:]
            // Require the complete atomic value, including zero shares.
            // A missing share must not look like a valid zero allocation.
            // Flattened routing fields are additive and default empty.
            let routing = DriverEffectiveRouting.decode(from: payload)
            let split = DriverTrafficSplit.decode(raw) ?? .engineDefault
            let levels = DriverTrafficLevelsStatus.decode(from: payload)
            emit(.driverTrafficSplitResult(
                split: split, routing: routing, levels: levels, requestId: envelopeRequestId
            ))
        case "codex_sol_percentage":
            guard let percentage = (payload["percentage"] as? NSNumber)?.intValue,
                  (0...100).contains(percentage) else { return true }
            emit(.codexSolPercentage(percentage: percentage))
        case "review_drivers_result":
            guard let rawCurrent = payload["current"] as? [String: Any],
                  let current = ReviewDrivers.decode(rawCurrent) else {
                return true
            }
            let eligible = (payload["eligible"] as? [String] ?? [])
                .filter { !$0.isEmpty }
            emit(.reviewDriversResult(current: current, eligible: eligible))
        case "driver_quota_usage_result":
            let raw = payload["snapshot"] as? [String: Any] ?? [:]
            emit(.driverQuotaUsageResult(snapshot: DriverQuotaSnapshot.decode(raw)))
        case "trunk_status":
            let configured = (payload["configured"] as? NSNumber)?.boolValue ?? false
            let source = payload["source"] as? String
            let queueCheck = (payload["queue_check"] as? [String: Any]).flatMap(parseTrunkQueueCheck)
            let note = payload["note"] as? String
            emit(.trunkStatus(configured: configured, source: source, queueCheck: queueCheck, note: note))
        case "settings_list":
            let raw = payload["settings"] as? [[String: Any]] ?? []
            let settings = raw.compactMap(parseEngineSetting)
            let rawStrings = payload["string_settings"] as? [[String: Any]] ?? []
            let stringSettings = rawStrings.compactMap(parseEngineStringSetting)
            let rawInts = payload["int_settings"] as? [[String: Any]] ?? []
            let intSettings = rawInts.compactMap(parseEngineIntSetting)
            let coordinators = (payload["coordinators"] as? [String: Any]).flatMap(parseCoordinatorsConfigSnapshot)
            emit(.settingsList(
                settings: settings,
                stringSettings: stringSettings,
                intSettings: intSettings,
                coordinators: coordinators
            ))
        case "offsite_backup_settings":
            emit(.offsiteBackupSettings(OffsiteBackupSettings(
                enabled: (payload["enabled"] as? NSNumber)?.boolValue ?? false,
                destination: payload["destination"] as? String,
                keepHourly: (payload["keep_hourly"] as? NSNumber)?.intValue ?? OffsiteBackupSettings.defaultKeepHourly,
                keepDaily: (payload["keep_daily"] as? NSNumber)?.intValue ?? OffsiteBackupSettings.defaultKeepDaily,
                loadError: payload["load_error"] as? String
            ), requestId: envelopeRequestId))
        case "setting_set":
            let key = payload["key"] as? String ?? ""
            let enabled = (payload["enabled"] as? NSNumber)?.boolValue ?? false
            let value = payload["value"] as? String
            let intValue = parseStrictInt64(payload["int_value"])
            let coordinators = (payload["coordinators"] as? [String: Any]).flatMap(parseCoordinatorsConfigSnapshot)
            if !key.isEmpty {
                emit(.settingSet(
                    key: key,
                    enabled: enabled,
                    value: value,
                    intValue: intValue,
                    coordinators: coordinators,
                    requestId: envelopeRequestId
                ))
            }
        case "hosts_list":
            let raw = payload["hosts"] as? [[String: Any]] ?? []
            let hosts = raw.compactMap(parseEngineHost)
            emit(.hostsList(hosts: hosts))
        case "host_result":
            if let raw = payload["host"] as? [String: Any],
               let host = parseEngineHost(raw) {
                emit(.hostResult(host: host))
            }
        case "host_updated":
            if let raw = payload["host"] as? [String: Any],
               let host = parseEngineHost(raw) {
                emit(.hostUpdated(host: host))
            }
        case "host_removed":
            let hostId = payload["id"] as? String ?? ""
            if !hostId.isEmpty {
                emit(.hostRemoved(id: hostId))
            }
        case "metrics_list_live_result":
            let raw = payload["entries"] as? [[String: Any]] ?? []
            let entries = raw.compactMap(parseEngineMetric)
            emit(.metricsListLiveResult(entries: entries))
        case "attention_items_for_work_item_list":
            let workItemID = payload["work_item_id"] as? String ?? ""
            let raw = payload["items"] as? [[String: Any]] ?? []
            let items = raw.compactMap(parseAttentionItem)
            if !workItemID.isEmpty {
                emit(.attentionItemsForWorkItemList(workItemID: workItemID, items: items))
            }
        case "attention_item_created":
            if let raw = payload["item"] as? [String: Any], let item = parseAttentionItem(raw) {
                emit(.attentionItemCreated(item: item))
            }
        case "attention_item_updated":
            if let raw = payload["item"] as? [String: Any], let item = parseAttentionItem(raw) {
                emit(.attentionItemUpdated(item: item))
            }
        case "attention_item_converted":
            if let itemRaw = payload["item"] as? [String: Any],
               let item = parseAttentionItem(itemRaw),
               let taskRaw = payload["task"] as? [String: Any],
               let task = parseTask(taskRaw) {
                emit(.attentionItemConverted(item: item, task: task))
            }
        case "deferred_scope_attentions_list":
            let productID = payload["product_id"] as? String ?? ""
            let raw = payload["items"] as? [[String: Any]] ?? []
            let items = raw.compactMap(parseDeferredScopeAttention)
            if !productID.isEmpty {
                emit(.deferredScopeAttentionsList(productID: productID, items: items))
            }
        case "planner_runs_list":
            let projectID = payload["project_id"] as? String ?? ""
            let raw = payload["runs"] as? [[String: Any]] ?? []
            let runs = raw.compactMap(parsePlannerRun)
            if !projectID.isEmpty {
                emit(.plannerRunsList(projectID: projectID, runs: runs))
            }
        case "release_project_result":
            let projectID = payload["project_id"] as? String ?? ""
            let runID = payload["run_id"] as? String ?? ""
            let released = (payload["released"] as? NSNumber)?.intValue ?? 0
            if !projectID.isEmpty, !runID.isEmpty {
                emit(.releaseProjectResult(projectID: projectID, runID: runID, released: released))
            }
        case "unpopulate_project_result":
            let projectID = payload["project_id"] as? String ?? ""
            let runID = payload["run_id"] as? String ?? ""
            let deleted = payload["deleted"] as? [String] ?? []
            let preservedRaw = payload["preserved"] as? [[String: Any]] ?? []
            let preserved = preservedRaw.compactMap(parseUnpopulatePreservedTask)
            if !projectID.isEmpty, !runID.isEmpty {
                emit(.unpopulateProjectResult(
                    projectID: projectID,
                    runID: runID,
                    deleted: deleted,
                    preserved: preserved
                ))
            }
        case "attention_groups_list":
            let productID = payload["product_id"] as? String ?? ""
            let groups = (payload["groups"] as? [[String: Any]] ?? [])
                .compactMap(parseAttentionGroup)
            let members = (payload["members"] as? [[String: Any]] ?? [])
                .compactMap(parseAttention)
            emit(.attentionGroupsList(productID: productID, groups: groups, members: members))
        case "attention_group_result":
            guard let groupPayload = payload["group"] as? [String: Any],
                  let group = parseAttentionGroup(groupPayload)
            else {
                emit(.error(message: "received invalid attention_group_result payload"))
                break
            }
            let members = (payload["members"] as? [[String: Any]] ?? [])
                .compactMap(parseAttention)
            emit(.attentionGroupResult(group: group, members: members))
        case "attention_created":
            guard let attentionPayload = payload["attention"] as? [String: Any],
                  let attention = parseAttention(attentionPayload),
                  let groupPayload = payload["group"] as? [String: Any],
                  let group = parseAttentionGroup(groupPayload)
            else {
                emit(.error(message: "received invalid attention_created payload"))
                break
            }
            emit(.attentionCreated(attention: attention, group: group))
        case "attention_group_updated":
            guard let groupPayload = payload["group"] as? [String: Any],
                  let group = parseAttentionGroup(groupPayload)
            else {
                emit(.error(message: "received invalid attention_group_updated payload"))
                break
            }
            let members = (payload["members"] as? [[String: Any]] ?? [])
                .compactMap(parseAttention)
            emit(.attentionGroupUpdated(group: group, members: members, requestId: envelopeRequestId))
        case "attention_group_actioned":
            guard let groupPayload = payload["group"] as? [String: Any],
                  let group = parseAttentionGroup(groupPayload)
            else {
                emit(.error(message: "received invalid attention_group_actioned payload"))
                break
            }
            let members = (payload["members"] as? [[String: Any]] ?? [])
                .compactMap(parseAttention)
            emit(.attentionGroupActioned(group: group, members: members, requestId: envelopeRequestId))
        case "attention_merges_list":
            let attentionID = payload["attention_id"] as? String ?? ""
            let merges = (payload["merges"] as? [[String: Any]] ?? [])
                .compactMap(parseAttentionMerge)
            if !attentionID.isEmpty {
                emit(.attentionMergesList(attentionID: attentionID, merges: merges))
            }
        case "review_terminal_progress":
            emit(.reviewTerminalProgress(
                workItemID: payload["work_item_id"] as? String ?? "",
                step: payload["step"] as? String ?? "Preparing workspace",
                status: payload["status"] as? String ?? "started",
                elapsedMS: (payload["elapsed_ms"] as? NSNumber)?.uint64Value ?? 0,
                error: payload["error"] as? String, requestID: envelopeRequestId
            ))
        case "review_terminal_ready":
            let workItemID = payload["work_item_id"] as? String ?? ""
            let workspacePath = payload["workspace_path"] as? String ?? ""
            let leaseID = payload["lease_id"] as? String ?? ""
            if !workItemID.isEmpty && !workspacePath.isEmpty && !leaseID.isEmpty {
                emit(.reviewTerminalReady(
                    workItemID: workItemID,
                    workspacePath: workspacePath,
                    leaseID: leaseID, requestID: envelopeRequestId
                ))
            }
        case "live_workspace_terminal_ready":
            let workItemID = payload["work_item_id"] as? String ?? ""
            let workspacePath = payload["workspace_path"] as? String ?? ""
            if !workItemID.isEmpty && !workspacePath.isEmpty {
                emit(.liveWorkspaceTerminalReady(
                    workItemID: workItemID,
                    workspacePath: workspacePath, requestID: envelopeRequestId
                ))
            }
        case "route_decisions":
            if let raw = payload["decisions"], let decisions = RouteDecision.parseList(raw) {
                emit(.routeDecisions(decisions: decisions, requestId: envelopeRequestId))
            } else {
                emit(.error(message: "received invalid route_decisions payload", requestId: envelopeRequestId))
            }
        case "router_state":
            if let raw = payload["report"], let report = RouterStateReport.parse(raw) {
                emit(.routerState(report: report, requestId: envelopeRequestId))
            } else {
                emit(.error(message: "received invalid router_state payload", requestId: envelopeRequestId))
            }
        case "execution_route_decisions":
            let executionId = payload["execution_id"] as? String ?? ""
            if let raw = payload["decisions"], let decisions = RouteDecision.parseList(raw) {
                emit(.executionRouteDecisions(
                    executionId: executionId, decisions: decisions, requestId: envelopeRequestId
                ))
            } else {
                emit(.error(
                    message: "received invalid execution_route_decisions payload",
                    requestId: envelopeRequestId
                ))
            }
        case "activity_feed":
            if let raw = payload["feed"], let page = ActivityFeedPage.parse(raw) {
                emit(.activityFeed(page: page, requestId: envelopeRequestId))
            } else {
                emit(.error(message: "Could not read the activity response.", requestId: envelopeRequestId))
            }
        default:
            return false
        }
        return true
    }

    // Its own stack frame, for the same reason as the reply families above.
    @inline(never)
    private func decodeTokenUsageStageBreakdown(payload: [String: Any], requestId: String?) {
        if let reportRaw = payload["report"],
           let report = TokenUsageStageBreakdownReport.parse(reportRaw) {
            emit(.tokenUsageStageBreakdown(report: report, requestId: requestId))
        } else {
            emit(.error(message: "received invalid token_usage_stage_breakdown payload", requestId: requestId))
        }
    }

    @inline(never)
    private func decodeActionReply(
        type: String, payload: [String: Any], requestId envelopeRequestId: String?
    ) -> Bool {
        switch type {
        case "merge_confirmation_required":
            guard let workItemID = payload["work_item_id"] as? String,
                  let raw = payload["revisions"],
                  let data = try? JSONSerialization.data(withJSONObject: raw),
                  let revisions = try? JSONDecoder().decode([OpenMergeRevision].self, from: data),
                  !revisions.isEmpty
            else {
                emit(.workError(message: "Invalid merge confirmation response", requestId: envelopeRequestId))
                break
            }
            emit(.mergeConfirmationRequired(workItemID: workItemID, requestID: envelopeRequestId, revisions: revisions))
        case "merge_when_ready_accepted":
            Self.log.info("merge RPC acknowledgement received: request=\(envelopeRequestId ?? "unknown", privacy: .public)")
            let workItemID = payload["work_item_id"] as? String ?? ""
            let prURL = payload["pr_url"] as? String ?? ""
            let action = payload["action"] as? String ?? ""
            if !workItemID.isEmpty {
                emit(.mergeWhenReadyAccepted(
                    workItemID: workItemID,
                    requestID: envelopeRequestId,
                    prURL: prURL,
                    action: action
                ))
            }
        case "git_hub_auth_state":
            guard let statePayload = payload["state"] as? [String: Any],
                  let stateData = try? JSONSerialization.data(withJSONObject: statePayload),
                  let state = try? JSONDecoder().decode(GitHubAuthState.self, from: stateData)
            else {
                emit(.error(message: "received invalid git_hub_auth_state payload"))
                break
            }
            emit(.gitHubAuthState(state: state))
        case "executions_list":
            // Wire field is `work_item_id` (the engine's ExecutionsList
            // reply keys on it); the task id and work-item id are the
            // same value for a task.
            let taskId = payload["work_item_id"] as? String ?? ""
            let raw = payload["executions"] as? [[String: Any]] ?? []
            let executions = raw.compactMap(parseExecutionVM)
            ExecutionHistoryTiming.record("decoded", taskID: taskId, requestID: envelopeRequestId ?? "")
            if !taskId.isEmpty {
                emit(.executionsList(taskId: taskId, executions: executions))
            }
        case "attachments_list":
            // Wire field is `work_item_id`, matching `executions_list`.
            let taskId = payload["work_item_id"] as? String ?? ""
            let raw = payload["attachments"] as? [[String: Any]] ?? []
            let attachments = raw.compactMap(parseAttachmentVM)
            if !taskId.isEmpty {
                emit(.attachmentsList(taskId: taskId, attachments: attachments))
            }
        case "execution_transcript_result":
            let executionId = payload["execution_id"] as? String ?? ""
            let runId = (payload["run_id"] as? String).flatMap { $0.isEmpty ? nil : $0 }
            let raw = payload["segments"] as? [[String: Any]] ?? []
            let segments = raw.compactMap(parseTranscriptSegment)
            let isLive = (payload["is_live"] as? NSNumber)?.boolValue ?? false
            let complete = (payload["complete"] as? NSNumber)?.boolValue ?? !isLive
            if !executionId.isEmpty {
                emit(.executionTranscriptResult(
                    executionId: executionId,
                    runId: runId,
                    segments: segments,
                    isLive: isLive,
                    complete: complete
                ))
            }
        case "execution_transcript_unavailable":
            let executionId = payload["execution_id"] as? String ?? ""
            let runId = (payload["run_id"] as? String).flatMap { $0.isEmpty ? nil : $0 }
            let reason = payload["reason"] as? String ?? "Transcript unavailable."
            if !executionId.isEmpty {
                emit(.executionTranscriptUnavailable(
                    executionId: executionId,
                    runId: runId,
                    reason: reason
                ))
            }
        // MARK: Automation responses
        case "automations_list":
            let productID = payload["product_id"] as? String ?? ""
            let raw = payload["automations"] as? [[String: Any]] ?? []
            let automations = raw.compactMap(parseAutomation)
            var openTaskCounts: [String: Int] = [:]
            if let rawCounts = payload["open_task_counts"] as? [String: Any] {
                for (id, val) in rawCounts {
                    openTaskCounts[id] = (val as? NSNumber)?.intValue ?? 0
                }
            }
            if !productID.isEmpty {
                let lastRuns = (payload["last_runs"] as? [String: [String: Any]] ?? [:])
                    .compactMapValues(parseAutomationRun)
                emit(.automationsList(productID: productID, automations: automations,
                                      openTaskCounts: openTaskCounts, lastRuns: lastRuns))
            }
        case "automation_created":
            if let automationPayload = payload["automation"] as? [String: Any],
               let automation = parseAutomation(automationPayload) {
                emit(.automationCreated(
                    automation: automation,
                    openTaskCount: (payload["open_task_count"] as? NSNumber)?.intValue,
                    lastRun: (payload["last_run"] as? [String: Any]).flatMap(parseAutomationRun)
                ))
            }
        case "automation_result":
            if let automationPayload = payload["automation"] as? [String: Any],
               let automation = parseAutomation(automationPayload) {
                emit(.automationResult(
                    automation: automation,
                    openTaskCount: (payload["open_task_count"] as? NSNumber)?.intValue,
                    lastRun: (payload["last_run"] as? [String: Any]).flatMap(parseAutomationRun)
                ))
            }
        case "automation_updated":
            if let automationPayload = payload["automation"] as? [String: Any],
               let automation = parseAutomation(automationPayload) {
                emit(.automationUpdated(
                    automation: automation,
                    openTaskCount: (payload["open_task_count"] as? NSNumber)?.intValue,
                    lastRun: (payload["last_run"] as? [String: Any]).flatMap(parseAutomationRun)
                ))
            }
        case "automation_deleted":
            let automationID = payload["automation_id"] as? String ?? ""
            if !automationID.isEmpty {
                emit(.automationDeleted(automationID: automationID))
            }
        case "automation_runs_list":
            let automationID = payload["automation_id"] as? String ?? ""
            let rawRuns = payload["runs"] as? [[String: Any]] ?? []
            let runs = rawRuns.compactMap(parseAutomationRun)
            if !automationID.isEmpty {
                emit(.automationRunsList(automationID: automationID, runs: runs))
            }
        // MARK: Idea responses
        case "idea_created":
            guard let ideaPayload = payload["idea"] as? [String: Any],
                  let idea = decodeWire(WorkIdea.self, from: ideaPayload)
            else {
                emit(.error(message: "received invalid idea_created payload"))
                break
            }
            emit(.ideaCreated(idea: idea))
        case "idea_updated":
            guard let ideaPayload = payload["idea"] as? [String: Any],
                  let idea = decodeWire(WorkIdea.self, from: ideaPayload)
            else {
                emit(.error(message: "received invalid idea_updated payload"))
                break
            }
            emit(.ideaUpdated(idea: idea))
        // MARK: Editorial controls responses
        case "editorial_actions_list":
            let productID = payload["product_id"] as? String ?? ""
            let rawActions = payload["actions"] as? [[String: Any]] ?? []
            let actions = rawActions.compactMap(parseEditorialAction)
            if !productID.isEmpty {
                emit(.editorialActionsList(productID: productID, actions: actions))
            }
        case "editorial_rules_evaluated":
            let evalProductID = payload["product_id"] as? String ?? ""
            let decision = payload["decision"] as? String ?? "allow"
            let findings = payload["findings"] as? [String] ?? []
            let rewrittenBody = payload["rewritten_body"] as? String
            if !evalProductID.isEmpty {
                emit(.editorialRulesEvaluated(
                    productID: evalProductID,
                    decision: decision,
                    findings: findings,
                    rewrittenBody: rewrittenBody
                ))
            }
        // MARK: Comments
        case "comment_result":
            guard let commentPayload = payload["comment"] as? [String: Any],
                  let comment = decodeWire(WorkComment.self, from: commentPayload)
            else {
                emit(.error(message: "received invalid comment_result payload"))
                break
            }
            emit(.commentResult(comment: comment, requestId: envelopeRequestId))
        case "comments_list":
            let artifactKind = payload["artifact_kind"] as? String ?? ""
            let artifactId = payload["artifact_id"] as? String ?? ""
            let comments = (payload["comments"] as? [[String: Any]] ?? [])
                .compactMap { decodeWire(CommentWithThread.self, from: $0) }
            emit(.commentsList(artifactKind: artifactKind, artifactId: artifactId, comments: comments))
        case "comments_resolved":
            let artifactKind = payload["artifact_kind"] as? String ?? ""
            let artifactId = payload["artifact_id"] as? String ?? ""
            let comments = (payload["comments"] as? [[String: Any]] ?? [])
                .compactMap { decodeWire(ResolvedComment.self, from: $0) }
            emit(.commentsResolved(artifactKind: artifactKind, artifactId: artifactId, comments: comments))
        case "comments_banner_state":
            let artifactKind = payload["artifact_kind"] as? String ?? ""
            let artifactId = payload["artifact_id"] as? String ?? ""
            guard !artifactKind.isEmpty, !artifactId.isEmpty,
                  let state = decodeWire(CommentsBannerState.self, from: payload)
            else {
                emit(.error(message: "received invalid comments_banner_state payload"))
                break
            }
            emit(.commentsBannerState(artifactKind: artifactKind, artifactId: artifactId, state: state))
        case "comments_revise_doc_result":
            guard let outcomePayload = payload["outcome"] as? [String: Any],
                  let outcome = decodeWire(ReviseDocOutcome.self, from: outcomePayload)
            else {
                emit(.error(message: "received invalid comments_revise_doc_result payload", requestId: envelopeRequestId))
                break
            }
            emit(.commentsReviseDocResult(outcome: outcome, requestId: envelopeRequestId))
        case "coordinator_chat_result":
            guard let outcomePayload = payload["outcome"] as? [String: Any],
                  let outcome = parseCoordinatorChatOutcome(outcomePayload)
            else {
                emit(.error(message: "received invalid coordinator_chat_result payload", requestId: envelopeRequestId))
                break
            }
            emit(.coordinatorChatResult(outcome: outcome, requestId: envelopeRequestId))
        case "work_item_revealed":
            let id = payload["id"] as? String ?? ""
            emit(.workItemRevealed(id: id, requestId: envelopeRequestId))
        case "work_item_reveal_ambiguous":
            let selector = payload["selector"] as? String ?? ""
            let message = payload["message"] as? String ?? ""
            let candidates = (payload["candidates"] as? [[String: Any]] ?? []).compactMap { row -> WorkItemRevealChoice? in
                guard let id = row["id"] as? String else { return nil }
                return WorkItemRevealChoice(
                    id: id,
                    name: row["name"] as? String ?? "",
                    productName: row["product_name"] as? String ?? "",
                    status: row["status"] as? String ?? ""
                )
            }
            emit(.workItemRevealAmbiguous(
                selector: selector,
                message: message,
                candidates: candidates,
                requestId: envelopeRequestId
            ))
        case "gatekeeper_digest":
            guard let digestPayload = payload["digest"] as? [String: Any],
                  let digest = parseGatekeeperDigest(digestPayload)
            else {
                emit(.error(message: "received invalid gatekeeper_digest payload", requestId: envelopeRequestId))
                break
            }
            emit(.gatekeeperDigest(digest: digest, requestId: envelopeRequestId))
        case "gatekeeper_event":
            guard let detailPayload = payload["detail"] as? [String: Any],
                  let detail = parseGatekeeperEventDetail(detailPayload)
            else {
                emit(.error(message: "received invalid gatekeeper_event payload", requestId: envelopeRequestId))
                break
            }
            emit(.gatekeeperEvent(detail: detail, requestId: envelopeRequestId))
        case "gatekeeper_rejected":
            let eventId = payload["event_id"] as? String
            let reason = payload["reason"] as? String ?? "unknown"
            let message = payload["message"] as? String ?? "Gatekeeper request rejected."
            emit(.gatekeeperRejected(eventId: eventId, reason: reason, message: message, requestId: envelopeRequestId))
        default:
            return false
        }
        return true
    }

    /// Decode a `Codable` wire type from a `JSONSerialization` dict, mirroring
    /// the `parseAttentionItem` re-serialise-then-`JSONDecoder` pattern used for
    /// the other snake_cased engine payloads in this file.
    func decodeWire<T: Decodable>(_ type: T.Type, from payload: [String: Any]) -> T? {
        guard let data = try? JSONSerialization.data(withJSONObject: payload),
              let value = try? JSONDecoder().decode(T.self, from: data)
        else {
            return nil
        }
        return value
    }

    /// Enqueue an engine event for main-actor delivery.
    ///
    /// Events accumulate under `eventDrain` and a single main-actor task
    /// drains the queue on the next turn (UI performance design entry 7).
    /// A burst of N events from the socket queue therefore becomes one
    /// main-actor transaction and N sequential `onEvent` callbacks, not N
    /// separate `Task { @MainActor }` hops. Order is FIFO within a lane;
    /// events from overtaking frames go before waiting ordered ones. This is
    /// intentionally not the 150 ms `scheduleWorkTreeRefetch` debounce —
    /// that coalesces *fetch requests* on a different boundary; this only
    /// batches the hop onto the main actor.
    private func emit(_ event: EngineEvent) {
        let overtaking = DispatchQueue.getSpecific(key: Self.overtakingQueueKey) != nil
        let probe = applyStageProbe
        let decodeCtx = probe != nil ? DispatchQueue.getSpecific(key: Self.decodeLaneKey)?.activeDecodeContext : nil
        let emitNanos = decodeCtx != nil ? PopulationTiming.now() : 0
        let shouldSchedule = eventDrain.withLock { state -> Bool in
            let meta: EventStageMeta?
            if let ctx = decodeCtx {
                let invalidationClass: String?
                let invalidatedItemIDs: [String]
                if case .workInvalidated(_, _, let ids, let cls, _) = event {
                    invalidationClass = cls == .runtime ? "runtime" : "structural"
                    invalidatedItemIDs = ids
                } else {
                    invalidationClass = nil
                    invalidatedItemIDs = []
                }
                meta = EventStageMeta(
                    type: ctx.type,
                    lane: overtaking ? "overtaking" : "ordered",
                    bytes: ctx.byteCount,
                    recvNanos: ctx.recvNanos,
                    decodeStartNanos: ctx.decodeStartNanos,
                    emitNanos: emitNanos,
                    deltaApplyMs: ctx.deltaApplyMs,
                    decodePendingBytes: ctx.decodePendingBytes,
                    queueDepthAtEmit: state.pending.count + 1,
                    observations: probe?.observations(in: event) ?? [],
                    invalidationClass: invalidationClass,
                    invalidatedItemIDs: invalidatedItemIDs
                )
            } else {
                meta = nil
            }
            state.pending.append(event, lane: overtaking ? .overtaking : .ordered, meta: meta)
            if state.drainScheduled {
                return false
            }
            state.drainScheduled = true
            return true
        }
        guard shouldSchedule else { return }
        Task { @MainActor in
            self.drainPendingEvents()
        }
    }

    /// Drain every event queued for the main actor, then clear the
    /// schedule flag only when the queue is observed empty under the lock
    /// so a concurrent `emit` either lands in this drain or re-arms a new
    /// one. Counter increments happen on delivery (here), not enqueue —
    /// preserves `UIUpdateCounters.recordEngineEventMainActor` semantics.
    @MainActor
    private func drainPendingEvents() {
        let deadline = ContinuousClock.now + .milliseconds(4)
        let probe = applyStageProbe
        var delivered = 0
        while true {
            let popped: (EngineEvent, EventStageMeta?, Int)? = eventDrain.withLock { state in
                guard let pair = state.pending.popWithMeta() else {
                    state.drainScheduled = false
                    state.completedDrainTurns &+= 1
                    return nil
                }
                return (pair.0, pair.1, state.pending.count)
            }
            guard let (event, meta, remaining) = popped else { return }
            UIUpdateCounters.shared.recordEngineEventMainActor()
            if let probe, let meta {
                let mainStart = PopulationTiming.now()
                probe.beginMainStage("apply:\(meta.type)", bytes: meta.bytes, now: mainStart)
                onEvent?(event)
                let mainEnd = PopulationTiming.now()
                probe.endMainStage(now: mainEnd)
                probe.recordMainEventFinished(
                    meta: meta,
                    mainStartNanos: mainStart,
                    mainEndNanos: mainEnd,
                    queueDepthAtPop: remaining + 1
                )
            } else {
                onEvent?(event)
            }
            delivered += 1
            if delivered >= 256 || ContinuousClock.now >= deadline {
                eventDrain.withLock { $0.pending.dropDelivered() }
                probe?.recordDrainYield()
                // Keep the scheduled flag set: concurrent arrivals join the
                // tail of their lane. Let input/render work run.
                DispatchQueue.main.async { self.drainPendingEvents() }
                return
            }
        }
    }

    // MARK: - Testing hooks

    /// Enqueue through the production accumulate-and-drain path.
    /// Production call sites go through parse/socket code that calls
    /// `emit` privately; tests inject events without a socket.
    func emitForTesting(_ event: EngineEvent) {
        emit(event)
    }

    /// Runs on the decode queue before each line is decoded; lets a test
    /// block a specific decode to exercise lifecycle ordering.
    func setDecodeHookForTesting(_ hook: (@Sendable (Data) -> Void)?) {
        decodeHook.withLock { $0 = hook }
    }

    /// Runs on the socket queue immediately before handing an envelope to Network.
    func setBeforeWriteHookForTesting(_ hook: (@Sendable (String, Int) -> Void)?) {
        beforeWriteHook.withLock { $0 = hook }
    }

    /// The most this client has held at once of each kind of undecoded data.
    func bufferPeaksForTesting() -> (ordered: Int, overtaking: Int, partial: Int) {
        queue.sync {
            (handoff.peakPendingBytes, overtakingHandoff.peakPendingBytes, frameReader.peakPartialBytes)
        }
    }

    /// Feed one complete wire envelope through the production decoder.
    func consumeLineForTesting(_ line: String) {
        buffer.append(contentsOf: line.utf8)
        buffer.append(0x0A)
        for line in frameLines() {
            decodeLine(line, lineRecvNanos: PopulationTiming.now(), on: orderedLane)
        }
    }

    /// Number of completed main-actor drain turns since construction.
    /// A synchronous burst of `emitForTesting` calls must advance this
    /// by exactly one once the drain has run.
    func completedDrainTurnsForTesting() -> UInt64 {
        eventDrain.withLock { $0.completedDrainTurns }
    }

    private func scheduleReconnect() {
        guard shouldReconnect, !reconnectScheduled else {
            return
        }
        reconnectScheduled = true

        let delay = Self.reconnectDelay(attempt: reconnectAttempt, unitRandom: Double.random(in: 0...1))
        let attempt = reconnectAttempt
        let delayText = String(format: "%.2f", delay)
        Self.log.notice(
            "engine reconnect scheduled: attempt=\(attempt, privacy: .public) delay_s=\(delayText, privacy: .public)"
        )
        reconnectAttempt += 1
        let generation = reconnectGeneration

        queue.asyncAfter(deadline: .now() + delay) { [weak self] in
            guard let self, self.reconnectGeneration == generation else { return }
            self.reconnectScheduled = false
            guard self.shouldReconnect, self.connection == nil else {
                return
            }
            self.connect()
        }
    }

}

extension EngineClient {
    /// A work tree's edges, each carrying the engine's description of an end
    /// that belongs to another product.
    func parseWorkItemDependencies(_ tree: [String: Any]) -> [WorkItemDependency] {
        let peers = (tree["external_dependency_refs"] as? [[String: Any]] ?? [])
            .compactMap { decodeWire(ExternalDependencyPeer.self, from: $0) }
        let edges = (tree["dependencies"] as? [[String: Any]] ?? [])
            .compactMap(parseWorkItemDependency)
        return ParsedWorkTreeDeltaCache.attachExternalPeers(to: edges, peers: peers)
    }
}
