import Darwin
import Foundation
import os

/// CPU time consumed by one thread, readable from any other thread.
struct ThreadCPUClock: Sendable {
    let thread: thread_act_t

    static func current() -> ThreadCPUClock {
        ThreadCPUClock(thread: pthread_mach_thread_np(pthread_self()))
    }

    func nanos() -> UInt64 {
        var info = thread_basic_info()
        var count = mach_msg_type_number_t(MemoryLayout<thread_basic_info>.size / MemoryLayout<integer_t>.size)
        let result = withUnsafeMutablePointer(to: &info) { pointer in
            pointer.withMemoryRebound(to: integer_t.self, capacity: Int(count)) {
                thread_info(thread, thread_flavor_t(THREAD_BASIC_INFO), $0, &count)
            }
        }
        guard result == KERN_SUCCESS else { return 0 }
        let seconds = UInt64(info.user_time.seconds) + UInt64(info.system_time.seconds)
        let micros = UInt64(info.user_time.microseconds) + UInt64(info.system_time.microseconds)
        return seconds * 1_000_000_000 + micros * 1_000
    }
}

/// Per-event timing and queue metadata attached on the decode queue and
/// consumed when the event finishes on the main actor. Only allocated when
/// `EngineClient.applyStageProbe` is non-nil (tests / diagnostics).
struct EventStageMeta: Sendable {
    let type: String
    let lane: String
    let bytes: Int
    let recvNanos: UInt64
    let decodeStartNanos: UInt64
    let emitNanos: UInt64
    let deltaApplyMs: Double
    let decodePendingBytes: Int
    let queueDepthAtEmit: Int
    let observations: [Int]
    let invalidationClass: String?
    let invalidatedItemIDs: [String]
}

/// Low-overhead recorder for the socket-read → decode → main-actor-wait → apply
/// pipeline. Inactive in production (`EngineClient.applyStageProbe == nil`);
/// installed by `BoardResponsivenessTests` to emit `BOARD_APPLY_STAGE_DIAG` on
/// both passing and failing runs.
final class BoardApplyStageProbe: @unchecked Sendable {
    struct StageEventSample {
        let type: String
        let lane: String
        let bytes: Int
        let decodeWaitMs: Double
        let decodeMs: Double
        let deltaApplyMs: Double
        let mainWaitMs: Double
        let applyMs: Double
        let decodePendingBytes: Int
        let queueDepthAtEmit: Int
        let queueDepthAtPop: Int
        let endNanos: UInt64
    }

    struct ObservationRecord {
        let tick: Int
        let itemID: String
        let sendNanos: UInt64
        var firstRecvNanos: UInt64?
        var firstShownNanos: UInt64?
        var firstEventType: String?
        var firstLane: String?
        var firstBytes: Int?
        var decodeWaitMs: Double?
        var decodeMs: Double?
        var deltaApplyMs: Double?
        var mainWaitMs: Double?
        var applyMs: Double?
        var decodePendingBytes: Int?
        var queueDepthAtEmit: Int?
        var queueDepthAtPop: Int?
        var invalidatedRuntimeSeen: Bool = false
        var invalidatedStructuralSeen: Bool = false
        var runtimePatchSentSeen: Bool = false
        var runtimePatchSentNanos: UInt64?
        var workTreeSentSeen: Bool = false
        var workTreeSentNanos: UInt64?
        var lastSendToFirstShownMs: Double? {
            guard let firstShownNanos else { return nil }
            return BoardApplyStageProbe.ms(firstShownNanos &- sendNanos)
        }
        var recvToShownMs: Double? {
            guard let firstRecvNanos, let firstShownNanos else { return nil }
            return BoardApplyStageProbe.ms(firstShownNanos &- firstRecvNanos)
        }
    }

    struct MainActivity {
        let startNanos: UInt64
        let endNanos: UInt64
        let label: String
        let bytes: Int
    }

    struct InputProbeRecord {
        let sentNanos: UInt64
        let startNanos: UInt64
        let endNanos: UInt64
        let activeStageDuringWait: String
        let waitBreakdownMs: [String: Double]
        /// Main-thread CPU time spent while the input waited. Close to `waitMs`
        /// means the thread was busy; far below it means the thread was blocked,
        /// idle or not scheduled.
        let waitCPUMs: Double
        var waitMs: Double { BoardApplyStageProbe.ms(startNanos &- sentNanos) }
        var execMs: Double { BoardApplyStageProbe.ms(endNanos &- startNanos) }
        var totalMs: Double { BoardApplyStageProbe.ms(endNanos &- sentNanos) }
    }

    private struct State {
        var recording = false
        var baselineNanos: UInt64 = 0
        var observations: [Int: ObservationRecord] = [:]
        var latestTickByItemID: [String: Int] = [:]
        var samples: [StageEventSample] = []
        var mainHistory: [MainActivity] = []
        var currentMainStage: (label: String, startNanos: UInt64, bytes: Int)?
        var inputs: [InputProbeRecord] = []
        var drainYields: Int = 0
        var maxQueueDepth: Int = 0
        var maxDecodePendingBytes: Int = 0
        var runtimePatchRequests: Int = 0
        var workTreeRequests: Int = 0
        var workTreeReqDeltaTrue: Int = 0
        var workTreeReqDeltaFalse: Int = 0
        var workTreeUpdateBaseNil: Int = 0
        var workTreeUpdateCacheMiss: Int = 0
        var workTreeResetBase: Int = 0
        var workTreeAccepted: Int = 0
        var workTreeRejected: Int = 0
        var invalidationsRuntime: Int = 0
        var invalidationsStructural: Int = 0
        var firstFragmentRecvByGeneration: [Int: UInt64] = [:]
        var fragmentedFrameCount: Int = 0
        var frameFragmentSpanMaxMs: Double = 0
    }

    private let state = OSAllocatedUnfairLock(initialState: State())
    private static let maxMainHistory = 2048

    /// Which updates count as load observations. The caller owns the fixture,
    /// so it supplies both the row ids and how a description names its update.
    private let observedItemIDs: Set<String>
    private let observationTick: @Sendable (String) -> Int?

    init(observedItemIDs: Set<String>, observationTick: @escaping @Sendable (String) -> Int?) {
        self.observedItemIDs = observedItemIDs
        self.observationTick = observationTick
    }

    static func ms(_ nanos: UInt64) -> Double {
        Double(nanos) / 1_000_000.0
    }

    func start() {
        let now = PopulationTiming.now()
        state.withLock { s in
            s = State()
            s.recording = true
            s.baselineNanos = now
        }
    }

    func recordOutbound(type: String, payload: [String: Any], now: UInt64 = PopulationTiming.now()) {
        // Extract Sendable values before locking `state`.
        switch type {
        case "update_work_item":
            guard let id = payload["id"] as? String,
                  let patch = payload["patch"] as? [String: Any],
                  let desc = patch["description"] as? String,
                  let tick = observationTick(desc) else { return }
            state.withLock { s in
                guard s.recording else { return }
                s.observations[tick] = ObservationRecord(tick: tick, itemID: id, sendNanos: now)
                s.latestTickByItemID[id] = tick
            }
        case "get_work_runtime_patch":
            let itemIDs = payload["item_ids"] as? [String] ?? []
            state.withLock { s in
                guard s.recording else { return }
                s.runtimePatchRequests += 1
                for id in itemIDs {
                    if let tick = s.latestTickByItemID[id],
                       var rec = s.observations[tick],
                       rec.firstShownNanos == nil {
                        rec.runtimePatchSentSeen = true
                        if rec.runtimePatchSentNanos == nil { rec.runtimePatchSentNanos = now }
                        s.observations[tick] = rec
                    }
                }
            }
        case "get_work_tree":
            let delta = payload["delta"] as? Bool ?? false
            state.withLock { s in
                guard s.recording else { return }
                s.workTreeRequests += 1
                if delta { s.workTreeReqDeltaTrue += 1 } else { s.workTreeReqDeltaFalse += 1 }
                for (_, tick) in s.latestTickByItemID {
                    if var rec = s.observations[tick], rec.firstShownNanos == nil {
                        rec.workTreeSentSeen = true
                        if rec.workTreeSentNanos == nil { rec.workTreeSentNanos = now }
                        s.observations[tick] = rec
                    }
                }
            }
        default:
            break
        }
    }

    func noteFragmentedFrame(firstByte: UInt8?, recvNanos: UInt64, generation: Int) {
        guard let firstByte else { return }
        if firstByte == UInt8(ascii: "+") {
            state.withLock { s in
                guard s.recording else { return }
                if s.firstFragmentRecvByGeneration[generation] == nil {
                    s.firstFragmentRecvByGeneration[generation] = recvNanos
                }
            }
        } else if firstByte == UInt8(ascii: "=") {
            state.withLock { s in
                guard s.recording else { return }
                if let first = s.firstFragmentRecvByGeneration.removeValue(forKey: generation) {
                    s.fragmentedFrameCount += 1
                    let span = Self.ms(recvNanos >= first ? recvNanos &- first : 0)
                    if span > s.frameFragmentSpanMaxMs { s.frameFragmentSpanMaxMs = span }
                }
            }
        }
    }

    func recordWorkTreeDeltaOutcome(baseNil: Bool, cacheMiss: Bool) {
        state.withLock { s in
            guard s.recording else { return }
            if baseNil { s.workTreeUpdateBaseNil += 1 }
            if cacheMiss { s.workTreeUpdateCacheMiss += 1 }
        }
    }

    func recordWorkTreeResetBase() {
        state.withLock { s in
            guard s.recording else { return }
            s.workTreeResetBase += 1
        }
    }

    func recordWorkTreeAccept(accepted: Bool) {
        state.withLock { s in
            guard s.recording else { return }
            if accepted { s.workTreeAccepted += 1 } else { s.workTreeRejected += 1 }
        }
    }

    func recordDrainYield() {
        state.withLock { s in
            guard s.recording else { return }
            s.drainYields += 1
        }
    }

    func beginMainStage(_ label: String, bytes: Int = 0, now: UInt64 = PopulationTiming.now()) {
        state.withLock { s in
            guard s.recording else { return }
            s.currentMainStage = (label, now, bytes)
        }
    }

    func endMainStage(now: UInt64 = PopulationTiming.now()) {
        state.withLock { s in
            guard s.recording, let cur = s.currentMainStage else { return }
            s.currentMainStage = nil
            s.mainHistory.append(MainActivity(startNanos: cur.startNanos, endNanos: now, label: cur.label, bytes: cur.bytes))
            if s.mainHistory.count > Self.maxMainHistory {
                s.mainHistory.removeFirst(s.mainHistory.count - Self.maxMainHistory)
            }
        }
    }

    func recordMainEventFinished(
        meta: EventStageMeta,
        mainStartNanos: UInt64,
        mainEndNanos: UInt64,
        queueDepthAtPop: Int
    ) {
        let decodeWaitMs = Self.ms(meta.decodeStartNanos >= meta.recvNanos ? meta.decodeStartNanos &- meta.recvNanos : 0)
        let decodeMs = Self.ms(meta.emitNanos >= meta.decodeStartNanos ? meta.emitNanos &- meta.decodeStartNanos : 0)
        let mainWaitMs = Self.ms(mainStartNanos >= meta.emitNanos ? mainStartNanos &- meta.emitNanos : 0)
        let applyMs = Self.ms(mainEndNanos >= mainStartNanos ? mainEndNanos &- mainStartNanos : 0)

        state.withLock { s in
            guard s.recording else { return }
            s.maxQueueDepth = max(s.maxQueueDepth, max(meta.queueDepthAtEmit, queueDepthAtPop))
            s.maxDecodePendingBytes = max(s.maxDecodePendingBytes, meta.decodePendingBytes)
            s.samples.append(StageEventSample(
                type: meta.type,
                lane: meta.lane,
                bytes: meta.bytes,
                decodeWaitMs: decodeWaitMs,
                decodeMs: decodeMs,
                deltaApplyMs: meta.deltaApplyMs,
                mainWaitMs: mainWaitMs,
                applyMs: applyMs,
                decodePendingBytes: meta.decodePendingBytes,
                queueDepthAtEmit: meta.queueDepthAtEmit,
                queueDepthAtPop: queueDepthAtPop,
                endNanos: mainEndNanos
            ))
            if let cls = meta.invalidationClass {
                let isRuntime = cls == "runtime"
                if isRuntime { s.invalidationsRuntime += 1 } else { s.invalidationsStructural += 1 }
                for id in meta.invalidatedItemIDs {
                    if let tick = s.latestTickByItemID[id],
                       var rec = s.observations[tick],
                       rec.firstShownNanos == nil {
                        if isRuntime { rec.invalidatedRuntimeSeen = true }
                        else { rec.invalidatedStructuralSeen = true }
                        s.observations[tick] = rec
                    }
                }
            }
            for tick in meta.observations {
                guard var rec = s.observations[tick], rec.firstShownNanos == nil else { continue }
                rec.firstRecvNanos = meta.recvNanos
                rec.firstShownNanos = mainEndNanos
                rec.firstEventType = meta.type
                rec.firstLane = meta.lane
                rec.firstBytes = meta.bytes
                rec.decodeWaitMs = decodeWaitMs
                rec.decodeMs = decodeMs
                rec.deltaApplyMs = meta.deltaApplyMs
                rec.mainWaitMs = mainWaitMs
                rec.applyMs = applyMs
                rec.decodePendingBytes = meta.decodePendingBytes
                rec.queueDepthAtEmit = meta.queueDepthAtEmit
                rec.queueDepthAtPop = queueDepthAtPop
                s.observations[tick] = rec
            }
        }
    }

    func recordInputProbe(sentNanos: UInt64, startNanos: UInt64, endNanos: UInt64, waitCPUNanos: UInt64) {
        state.withLock { s in
            guard s.recording else { return }
            var breakdown: [String: Double] = [:]
            for act in s.mainHistory {
                let overlapStart = max(act.startNanos, sentNanos)
                let overlapEnd = min(act.endNanos, startNanos)
                if overlapEnd > overlapStart {
                    breakdown[act.label, default: 0] += Self.ms(overlapEnd &- overlapStart)
                }
            }
            if let cur = s.currentMainStage {
                let overlapStart = max(cur.startNanos, sentNanos)
                if startNanos > overlapStart {
                    breakdown[cur.label, default: 0] += Self.ms(startNanos &- overlapStart)
                }
            }
            let waitMs = startNanos > sentNanos ? Self.ms(startNanos &- sentNanos) : 0
            let coveredMs = breakdown.values.reduce(0, +)
            let unattributedMs = waitMs - coveredMs
            if unattributedMs > 0 {
                breakdown["unattributed", default: 0] += unattributedMs
            }
            let dominant = breakdown.max(by: { $0.value < $1.value })?.key ?? "unattributed"
            s.inputs.append(InputProbeRecord(
                sentNanos: sentNanos,
                startNanos: startNanos,
                endNanos: endNanos,
                activeStageDuringWait: dominant,
                waitBreakdownMs: breakdown,
                waitCPUMs: Self.ms(waitCPUNanos)
            ))
        }
    }

    func observations(in event: EngineEvent) -> [Int] {
        let items: [WorkItemPayload]
        switch event {
        case .workItemUpdated(let item, _):
            items = [item]
        case .workRuntimePatch(_, let cards, _, _, _, _):
            items = cards.map(\.item)
        case .workTree(_, _, let tasks, _, _, _, _, _, _, _, _, _, _, _):
            return tasks.compactMap { observedTick(for: $0) }
        default:
            return []
        }
        return items.compactMap { item in
            guard case .task(let task) = item else { return nil }
            return observedTick(for: task)
        }
    }

    private func observedTick(for task: WorkTask) -> Int? {
        observedItemIDs.contains(task.id) ? observationTick(task.description) : nil
    }

    private static func percentile(_ values: [Double], _ p: Int) -> Double {
        guard !values.isEmpty else { return 0 }
        let sorted = values.sorted()
        let idx = min(sorted.count - 1, (sorted.count * p) / 100)
        return sorted[idx]
    }

    private static func fmt(_ value: Double) -> String {
        String(format: "%.1f", value)
    }

    func formatSummaryLine(passed: Bool, failureReason: String? = nil) -> String {
        let cores = ProcessInfo.processInfo.activeProcessorCount
        return state.withLock { s in
            let shown = s.observations.values.filter { $0.firstShownNanos != nil }
            let unshown = s.observations.count - shown.count
            let appTotal = shown.compactMap(\.recvToShownMs)
            let engineTotal = shown.compactMap { rec -> Double? in
                guard let recv = rec.firstRecvNanos else { return nil }
                return Self.ms(recv >= rec.sendNanos ? recv &- rec.sendNanos : 0)
            }
            let decodeWait = shown.compactMap(\.decodeWaitMs)
            let decode = shown.compactMap(\.decodeMs)
            let delta = shown.compactMap(\.deltaApplyMs)
            let mainWait = shown.compactMap(\.mainWaitMs)
            let apply = shown.compactMap(\.applyMs)
            let followup = shown.compactMap { rec -> Double? in
                guard rec.runtimePatchSentSeen || rec.workTreeSentSeen else { return 0 }
                let sent = [rec.runtimePatchSentNanos, rec.workTreeSentNanos].compactMap { $0 }.min()
                guard let sent, let firstShown = rec.firstShownNanos, firstShown >= sent else { return 0 }
                return Self.ms(firstShown &- sent)
            }

            let byTypeCounts = Dictionary(grouping: shown, by: { $0.firstEventType ?? "none" }).mapValues(\.count)
            let eventTypeSummary = byTypeCounts.keys.sorted().map { "\($0):\(byTypeCounts[$0]!)" }.joined(separator: ",")
            let byLaneCounts = Dictionary(grouping: shown, by: { $0.firstLane ?? "none" }).mapValues(\.count)
            let laneSummary = byLaneCounts.keys.sorted().map { "\($0):\(byLaneCounts[$0]!)" }.joined(separator: ",")

            let inputTotals = s.inputs.map(\.totalMs)
            let p95Input = Self.percentile(inputTotals, 95)
            let slowest = s.inputs.max(by: { $0.totalMs < $1.totalMs })
            let slowestStage: String
            let slowestWaitMs: Double
            let slowestExecMs: Double
            let slowestWaitCPUMs: Double
            let slowestTotalMs: Double
            let slowestBreakdown: String
            if let slowest {
                slowestStage = slowest.activeStageDuringWait
                slowestWaitMs = slowest.waitMs
                slowestExecMs = slowest.execMs
                slowestWaitCPUMs = slowest.waitCPUMs
                slowestTotalMs = slowest.totalMs
                slowestBreakdown = slowest.waitBreakdownMs
                    .sorted(by: { $0.value > $1.value })
                    .prefix(5)
                    .map { "\($0.key)=\(Self.fmt($0.value))" }
                    .joined(separator: ",")
            } else {
                slowestStage = "none"
                slowestWaitMs = 0
                slowestExecMs = 0
                slowestWaitCPUMs = 0
                slowestTotalMs = 0
                slowestBreakdown = "none"
            }

            // Per-event-type summary across ALL events (not just first-showing).
            let typeGroups = Dictionary(grouping: s.samples, by: \.type)
            let perTypeDetail = typeGroups.keys.sorted().map { t in
                let list = typeGroups[t]!
                return "\(t)[n=\(list.count),dw=\(Self.fmt(Self.percentile(list.map(\.decodeWaitMs), 50)))/\(Self.fmt(list.map(\.decodeWaitMs).max() ?? 0)),dec=\(Self.fmt(Self.percentile(list.map(\.decodeMs), 50)))/\(Self.fmt(list.map(\.decodeMs).max() ?? 0)),dlt=\(Self.fmt(Self.percentile(list.map(\.deltaApplyMs), 50)))/\(Self.fmt(list.map(\.deltaApplyMs).max() ?? 0)),mw=\(Self.fmt(Self.percentile(list.map(\.mainWaitMs), 50)))/\(Self.fmt(list.map(\.mainWaitMs).max() ?? 0)),app=\(Self.fmt(Self.percentile(list.map(\.applyMs), 50)))/\(Self.fmt(list.map(\.applyMs).max() ?? 0)),bytes=\(list.map(\.bytes).max() ?? 0)]"
            }.joined(separator: ";")

            let rpBeforeShown = shown.filter(\.runtimePatchSentSeen).count
            let wtBeforeShown = shown.filter(\.workTreeSentSeen).count
            let invRtBeforeShown = shown.filter(\.invalidatedRuntimeSeen).count
            let invStBeforeShown = shown.filter(\.invalidatedStructuralSeen).count
            let status = passed ? "pass" : "fail"
            let failSuffix = failureReason.map { " failure=\($0.replacingOccurrences(of: " ", with: "_"))" } ?? ""

            return "BOARD_APPLY_STAGE_DIAG status=\(status) cores=\(cores) obs=\(shown.count)/\(s.observations.count) unshown=\(unshown) "
                + "engine_ms_p50=\(Self.fmt(Self.percentile(engineTotal, 50))) engine_ms_max=\(Self.fmt(engineTotal.max() ?? 0)) "
                + "app_ms_p50=\(Self.fmt(Self.percentile(appTotal, 50))) app_ms_max=\(Self.fmt(appTotal.max() ?? 0)) "
                + "decode_wait_ms_p50=\(Self.fmt(Self.percentile(decodeWait, 50))) decode_wait_ms_max=\(Self.fmt(decodeWait.max() ?? 0)) "
                + "decode_ms_p50=\(Self.fmt(Self.percentile(decode, 50))) decode_ms_max=\(Self.fmt(decode.max() ?? 0)) "
                + "delta_ms_p50=\(Self.fmt(Self.percentile(delta, 50))) delta_ms_max=\(Self.fmt(delta.max() ?? 0)) "
                + "main_wait_ms_p50=\(Self.fmt(Self.percentile(mainWait, 50))) main_wait_ms_max=\(Self.fmt(mainWait.max() ?? 0)) "
                + "apply_ms_p50=\(Self.fmt(Self.percentile(apply, 50))) apply_ms_max=\(Self.fmt(apply.max() ?? 0)) "
                + "followup_ms_p50=\(Self.fmt(Self.percentile(followup, 50))) followup_ms_max=\(Self.fmt(followup.max() ?? 0)) "
                + "p95_input_ms=\(Self.fmt(p95Input)) max_input_ms=\(Self.fmt(slowestTotalMs)) "
                + "slowest_input_wait_ms=\(Self.fmt(slowestWaitMs)) slowest_input_exec_ms=\(Self.fmt(slowestExecMs)) "
                + "slowest_input_wait_cpu_ms=\(Self.fmt(slowestWaitCPUMs)) "
                + "slowest_input_stage=\(slowestStage) slowest_input_breakdown=[\(slowestBreakdown)] "
                + "first_shown_by=[\(eventTypeSummary)] lanes=[\(laneSummary)] "
                + "inv_rt_before_shown=\(invRtBeforeShown) inv_st_before_shown=\(invStBeforeShown) "
                + "rp_before_shown=\(rpBeforeShown) wt_before_shown=\(wtBeforeShown) "
                + "rp_reqs=\(s.runtimePatchRequests) wt_reqs=\(s.workTreeRequests) "
                + "wt_delta=\(s.workTreeReqDeltaTrue)/\(s.workTreeReqDeltaFalse) "
                + "wt_upd_base_nil=\(s.workTreeUpdateBaseNil) wt_upd_miss=\(s.workTreeUpdateCacheMiss) "
                + "wt_reset=\(s.workTreeResetBase) wt_acc=\(s.workTreeAccepted)/\(s.workTreeRejected) "
                + "inv_rt=\(s.invalidationsRuntime) inv_st=\(s.invalidationsStructural) "
                + "drain_yields=\(s.drainYields) max_q_depth=\(s.maxQueueDepth) max_decode_bytes=\(s.maxDecodePendingBytes) "
                + "frag_frames=\(s.fragmentedFrameCount) frag_span_max_ms=\(Self.fmt(s.frameFragmentSpanMaxMs)) "
                + "events=[\(perTypeDetail)]\(failSuffix)"
        }
    }
}
