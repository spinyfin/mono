import AppKit
import Foundation
import os

private let mergeClickLog = Logger(subsystem: "dev.spinyfin.bossmacapp", category: "merge-click-journal")

/// One line of the Merge click journal (`merge-clicks-YYYY-MM-DD.jsonl`).
///
/// Every record for one press shares the `click_id` minted when the press
/// happened, before any confirmation dialog or guard. Session records
/// (`session_started`, `recording_gap`, `recording_disabled`,
/// `recording_enabled`) carry an empty `click_id`. The engine reads these
/// files for `boss report merge-clicks` / `bossctl merge-clicks`; the
/// reader is `tools/boss/engine/merge-click-history`. Nothing ever reads
/// the journal back into the app, so a record can never replay a merge.
struct MergeClickRecord: Codable, Equatable, Sendable {
    var schema = 1
    var tsEpochMs: Int64
    var eventID: String
    var clickID: String
    var event: String
    var appSession: String
    var seq: Int64
    var workItemID: String?
    var prURL: String?
    var headSHA: String?
    var surface: String?
    var input: String?
    var requestID: String?
    var reason: String?
    var detail: String?
    var gapStartedEpochMs: Int64?

    enum CodingKeys: String, CodingKey {
        case schema
        case tsEpochMs = "ts_epoch_ms"
        case eventID = "event_id"
        case clickID = "click_id"
        case event
        case appSession = "app_session"
        case seq
        case workItemID = "work_item_id"
        case prURL = "pr_url"
        case headSHA = "head_sha"
        case surface
        case input
        case requestID = "request_id"
        case reason
        case detail
        case gapStartedEpochMs = "gap_started_epoch_ms"
    }
}

/// Durable, append-only writer for the click journal.
///
/// Writes are synchronous (on a private serial queue) so a record is on
/// disk before the press handler returns: clicks are rare and a line is a
/// few hundred bytes, and a quit or crash right after a press must not lose
/// it. A failed write is never silent: it is logged, the record is held in
/// a bounded buffer, and the first successful write afterwards emits a
/// `recording_gap` record naming when failures started and how many
/// records were lost, which the CLI reports as a coverage gap.
final class MergeClickJournal: @unchecked Sendable {
    static let filePrefix = "merge-clicks-"
    static let maxPending = 500

    /// Production journal in the engine's diagnostics directory. In-memory
    /// only under XCTest, which must never touch live Boss state.
    static let shared = MergeClickJournal(directory: defaultDirectory())

    /// The directory the engine reads: `<socket dir>/<socket stem>.diagnostics`
    /// for an isolated instance, `BOSS_ENGINE_DIAGNOSTICS_DIR` when set,
    /// else `<state root>/diagnostics`.
    static func defaultDirectory(
        environment: [String: String] = ProcessInfo.processInfo.environment,
        isTest: Bool = BossEnginePaths.isRunningInTestContext,
        isIsolated: Bool = BossEnginePaths.isIsolatedInstance
    ) -> String? {
        if isTest { return nil }
        if isIsolated, let sock = environment["BOSS_SOCKET_PATH"], !sock.isEmpty {
            let url = URL(fileURLWithPath: sock)
            let stem = url.deletingPathExtension().lastPathComponent
            return url.deletingLastPathComponent().appendingPathComponent("\(stem).diagnostics").path
        }
        if let dir = environment["BOSS_ENGINE_DIAGNOSTICS_DIR"]?.trimmingCharacters(in: .whitespacesAndNewlines), !dir.isEmpty {
            return dir
        }
        return LogViewerPaths.stateRoot().appendingPathComponent("diagnostics", isDirectory: true).path
    }

    let directory: String?
    private let retainDays: Int
    private let queue = DispatchQueue(label: "Boss.MergeClickJournal")
    private var currentDay = ""
    private var handle: FileHandle?
    private var warned = false
    private var ring: [MergeClickRecord] = []
    private var pending: [MergeClickRecord] = []
    private var failingSinceMs: Int64?
    private var lostCount = 0
    private var failureCount = 0
    var failWritesForTesting = false

    private static let encoder: JSONEncoder = {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.sortedKeys]
        return encoder
    }()

    init(directory: String?, retainDays: Int = 90) {
        self.directory = directory
        self.retainDays = retainDays
    }

    /// UTC `YYYY-MM-DD` of an epoch-millisecond instant, matching the engine's
    /// file-day logic.
    static func utcDay(_ ms: Int64) -> String {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = TimeZone(identifier: "UTC")!
        let parts = calendar.dateComponents([.year, .month, .day], from: Date(timeIntervalSince1970: Double(ms) / 1000))
        return String(format: "%04d-%02d-%02d", parts.year ?? 0, parts.month ?? 0, parts.day ?? 0)
    }

    /// Append one record. Returns `false` when it could not be persisted
    /// (it is then buffered, and the loss is reported once writes recover).
    @discardableResult
    func append(_ record: MergeClickRecord) -> Bool {
        queue.sync {
            ring.append(record)
            if ring.count > 2048 { ring.removeFirst(ring.count - 2048) }
            guard directory != nil else { return true }
            if failingSinceMs == nil, checkpoint(record) { return true }
            if failingSinceMs != nil, recover(now: record.tsEpochMs), checkpoint(record) { return true }
            noteFailure(record)
            return false
        }
    }

    /// Every record appended this process, oldest first.
    func snapshot() -> [MergeClickRecord] { queue.sync { ring } }

    /// Writes that could not be persisted so far.
    var failedWrites: Int { queue.sync { failureCount } }

    private func noteFailure(_ record: MergeClickRecord) {
        failureCount += 1
        if failingSinceMs == nil {
            failingSinceMs = record.tsEpochMs
            // Independent sibling destination: preserve failure evidence even
            // when the journal directory itself has become unwritable.
            if let directory {
                let failures = directory + ".merge-click-failures"
                let gap = MergeClickRecord(tsEpochMs: record.tsEpochMs, eventID: UUID().uuidString,
                    clickID: "", event: "recording_gap", appSession: record.appSession, seq: record.seq,
                    detail: "Journal write failed; records may have been lost across restart.",
                    gapStartedEpochMs: record.tsEpochMs)
                do {
                    try FileManager.default.createDirectory(atPath: failures, withIntermediateDirectories: true)
                    let path = (failures as NSString).appendingPathComponent("merge-click-failure-\(Self.utcDay(record.tsEpochMs)).jsonl")
                    let data = try Self.encoder.encode(gap) + Data([0x0A])
                    if let handle = DiagnosticWrite.openForAppending(atPath: path) {
                        var warned = false
                        _ = DiagnosticWrite.append(data, to: handle, site: "MergeClickFailure", warned: &warned)
                        DiagnosticWrite.closeQuietly(handle)
                    }
                } catch {
                    mergeClickLog.error("Could not preserve independent click failure evidence; session tail remains unverified")
                }
            }
            mergeClickLog.error("merge click journal write failed; holding records until the journal is writable (dir=\(self.directory ?? "", privacy: .public))")
        }
        pending.append(record)
        if pending.count > Self.maxPending {
            pending.removeFirst(pending.count - Self.maxPending)
            lostCount += 1
        }
    }

    /// Writes the gap marker, then the held records. Leaves the failure
    /// state in place if the journal is still not writable.
    private func recover(now: Int64) -> Bool {
        guard let since = failingSinceMs else { return true }
        let held = pending.count
        var detail = "The app could not write \(held + lostCount) click record(s) to its journal"
        detail += lostCount > 0 ? "; \(lostCount) were lost and \(held) were written late." : "; all were written late."
        let gap = MergeClickRecord(
            tsEpochMs: now, eventID: UUID().uuidString, clickID: "", event: "recording_gap",
            appSession: pending.first?.appSession ?? "", seq: 0, detail: detail, gapStartedEpochMs: since
        )
        guard write(gap) else { return false }
        mergeClickLog.notice("merge click journal writable again; \(held, privacy: .public) held record(s) written, \(self.lostCount, privacy: .public) lost")
        for record in pending where !write(record) { return false }
        pending.removeAll()
        failingSinceMs = nil
        lostCount = 0
        return true
    }

    private func checkpoint(_ record: MergeClickRecord) -> Bool {
        guard write(record) else { return false }
        let checkpoint = MergeClickRecord(tsEpochMs: record.tsEpochMs, eventID: UUID().uuidString,
            clickID: "", event: "session_checkpoint", appSession: record.appSession, seq: record.seq)
        return write(checkpoint)
    }

    private func write(_ record: MergeClickRecord) -> Bool {
        if failWritesForTesting { return false }
        guard let directory, let json = try? Self.encoder.encode(record) else { return false }
        let day = Self.utcDay(record.tsEpochMs)
        if day != currentDay || handle == nil {
            DiagnosticWrite.closeQuietly(handle)
            handle = nil
            do {
                try FileManager.default.createDirectory(atPath: directory, withIntermediateDirectories: true)
            } catch {
                return false
            }
            let path = (directory as NSString).appendingPathComponent("\(Self.filePrefix)\(day).jsonl")
            guard let opened = DiagnosticWrite.openForAppending(atPath: path) else { return false }
            if day != currentDay { prune(directory: directory, today: record.tsEpochMs) }
            handle = opened
            currentDay = day
            warned = false
        }
        guard let handle, DiagnosticWrite.append(json + Data([0x0A]), to: handle, site: "MergeClickJournal", warned: &warned) else {
            DiagnosticWrite.closeQuietly(self.handle)
            self.handle = nil
            return false
        }
        return true
    }

    private func prune(directory: String, today: Int64) {
        let cutoff = Self.utcDay(today - Int64(retainDays) * 86_400_000)
        guard let names = try? FileManager.default.contentsOfDirectory(atPath: directory) else { return }
        for name in names where name.hasPrefix(Self.filePrefix) && name.hasSuffix(".jsonl") {
            let day = String(name.dropFirst(Self.filePrefix.count).dropLast(".jsonl".count))
            if day < cutoff {
                try? FileManager.default.removeItem(atPath: (directory as NSString).appendingPathComponent(name))
            }
        }
    }
}

/// PR and last reviewed head of the pressed item, as the app knew them.
struct MergeClickItemContext: Sendable, Equatable {
    var prURL: String?
    var headSHA: String?
}

/// Turns the app's merge diagnostics into click-scoped journal records.
///
/// Every merge event already flows through `MergeRequestDiagnostics.record`
/// (presses, confirmation dialogs, local drops, request scheduling and
/// socket writes, replies, settlement). The ledger observes that single
/// choke point, mints a click id at each press, and links later events and
/// request ids to the press that caused them:
///
/// - a press opens a click for its work item; the following confirmation,
///   guard drop or request belongs to it;
/// - a request id maps back to its click, so replies, timeouts and settlement
///   that arrive later (even after more presses) attach to the right click;
/// - the open-revisions resend belongs to the press whose request the
///   engine answered with `merge_confirmation_required`;
/// - a request that starts without a press (a programmatic caller) opens an
///   implicit click marked `programmatic`, so no request goes uncounted.
///
/// Presses on disabled controls are recorded as `blocked_press` and never
/// open a request. The ledger only records; merge behaviour is unchanged.
/// The `merge_click_history` engine flag switches recording off.
final class MergeClickLedger: @unchecked Sendable {
    static let flagName = "merge_click_history"
    static let shared = MergeClickLedger(journal: .shared)

    /// Work item → (PR URL, last reviewed head) for a press, resolved on the
    /// main thread from the bound view model.
    var itemContext: (@MainActor @Sendable (String) -> MergeClickItemContext?)?
    /// Test hook replacing input detection.
    var inputOverride: String?
    var recordingFailure: (@MainActor @Sendable () -> Void)?
    static let failureMessage = "Merge click history could not be saved. Click totals may be incomplete until recording recovers."
    private var failureReported = false

    private let lock = NSLock()
    private(set) var journal: MergeClickJournal
    private var appSession = UUID().uuidString
    private var seq: Int64 = 0
    private var sessionStarted = false
    private var enabled = true
    private var pendingPress: [String: String] = [:]
    private var owner: [String: String] = [:]
    private var dialogClicks: [String: String] = [:]
    private var revisionClick: [String: String] = [:]
    private var clickByRequest: [String: String] = [:]
    private var inFlight: [String: (click: String, item: String)] = [:]
    private var clickItem: [String: String] = [:]

    init(journal: MergeClickJournal) {
        self.journal = journal
    }

    /// Start over with a new journal and session (tests; also models an app
    /// restart, since nothing but the journal survives one).
    func reset(journal: MergeClickJournal) {
        lock.lock()
        defer { lock.unlock() }
        self.journal = journal
        appSession = UUID().uuidString
        seq = 0
        sessionStarted = false
        failureReported = false
        enabled = true
        pendingPress = [:]
        owner = [:]
        dialogClicks = [:]
        revisionClick = [:]
        clickByRequest = [:]
        inFlight = [:]
        clickItem = [:]
    }

    var isRecording: Bool {
        lock.lock()
        defer { lock.unlock() }
        return enabled
    }

    /// Apply the `merge_click_history` flag. Each transition is journaled so
    /// the off period is reported as a coverage gap.
    func setRecordingEnabled(_ on: Bool) {
        lock.lock()
        defer { lock.unlock() }
        guard on != enabled else { return }
        enabled = on
        writeLocked(event: on ? "recording_enabled" : "recording_disabled", click: "")
        if !on {
            pendingPress = [:]
            owner = [:]
            dialogClicks = [:]
            revisionClick = [:]
            clickByRequest = [:]
            inFlight = [:]
        }
    }

    /// Input that activated the current press: pointer, keyboard, or (no
    /// fresh mouse/key event) accessibility or programmatic activation.
    /// Each activation runs the button action once, so a keyboard or VoiceOver
    /// press is one click, never two.
    @MainActor
    static func currentInput() -> String {
        guard let event = NSApp?.currentEvent,
              ProcessInfo.processInfo.systemUptime - event.timestamp < 1 else {
            return "accessibility_or_programmatic"
        }
        switch event.type {
        case .leftMouseDown, .leftMouseUp, .rightMouseDown, .rightMouseUp, .otherMouseDown, .otherMouseUp:
            return "pointer"
        case .keyDown, .keyUp:
            return "keyboard"
        default:
            return "accessibility_or_programmatic"
        }
    }

    /// A press that a disabled control swallowed. Never activates anything.
    @MainActor
    func recordBlockedPress(workItemID: String, surface: String, reason: String) {
        let context = itemContext?(workItemID) ?? nil
        let input = inputOverride ?? Self.currentInput()
        lock.lock()
        defer { lock.unlock() }
        guard enabled else { return }
        writeLocked(event: "blocked_press", click: UUID().uuidString, item: workItemID, pr: context?.prURL,
                    head: context?.headSHA, surface: surface, input: input, reason: reason)
    }

    /// Every merge diagnostic passes through here (see `MergeRequestDiagnostics`).
    func observe(_ event: String, requestID: String, body: [String: Any]) {
        let item = body["work_item_id"] as? String ?? ""
        var context: MergeClickItemContext?
        var input: String?
        if event == "button_clicked" || event == "request_started" {
            input = body["input"] as? String ?? inputOverride
            if Thread.isMainThread {
                let lookup = itemContext
                let resolved = MainActor.assumeIsolated { (lookup?(item), Self.currentInput()) }
                context = resolved.0
                input = input ?? resolved.1
            }
        }
        let explicitClick = (body["click_id"] as? String).flatMap { $0.isEmpty ? nil : $0 }
        let request = requestID.isEmpty ? nil : requestID
        let dialogKey = item + "/" + (body["surface"] as? String ?? "")
        lock.lock()
        defer { lock.unlock() }
        guard enabled else { return }
        switch event {
        case "button_clicked":
            let click = explicitClick ?? UUID().uuidString
            pendingPress[item] = click
            owner[item] = click
            dialogClicks[dialogKey] = click
            writeLocked(event: "press", click: click, item: item, pr: context?.prURL, head: context?.headSHA,
                        surface: body["surface"] as? String, input: input)
        case "confirmation_accepted":
            guard let request, let click = clickByRequest[request] else { return }
            revisionClick[item] = click
            writeLocked(event: "confirmation_shown", click: click, item: item, request: request, reason: "open_revisions")
        case "confirmation_shown", "confirmation_dismissed":
            let dialog = body["dialog"] as? String
            guard let click = dialog == "open_revisions" ? revisionClick[item] : explicitClick ?? dialogClicks[dialogKey] ?? owner[item] else { return }
            writeLocked(event: event, click: click, item: item, reason: dialog)
            if event == "confirmation_dismissed" {
                if pendingPress[item] == click { pendingPress.removeValue(forKey: item) }
                if dialogClicks[dialogKey] == click { dialogClicks.removeValue(forKey: dialogKey) }
                if owner[item] == click { owner.removeValue(forKey: item) }
            }
        case "confirmation_answer":
            let dialog = body["dialog"] as? String
            let confirmed = body["answer"] as? String == "confirm"
            let stale = body["matches_pending"] as? Bool == false
            let click: String?
            if dialog == "open_revisions" {
                click = request.flatMap { clickByRequest[$0] } ?? revisionClick[item]
                if !stale {
                    revisionClick.removeValue(forKey: item)
                    if confirmed, let click { owner[item] = click }
                }
            } else {
                click = explicitClick ?? dialogClicks[dialogKey] ?? owner[item]
                if confirmed, let click {
                    owner[item] = click
                    pendingPress[item] = click
                } else if pendingPress[item] == click {
                    pendingPress.removeValue(forKey: item)
                }
            }
            guard let click else { return }
            writeLocked(event: stale ? "confirmation_stale" : confirmed ? "confirmation_confirmed" : "confirmation_cancelled", click: click,
                        item: item, reason: dialog, detail: stale ? "answer for a dialog that is no longer pending" : nil)
        case "request_started":
            let origin = body["origin"] as? String
            let click: String
            if let pressed = pendingPress.removeValue(forKey: item) {
                click = pressed
            } else {
                click = UUID().uuidString
                writeLocked(event: "programmatic_request", click: click, item: item, pr: context?.prURL, head: context?.headSHA,
                            surface: "programmatic", input: "programmatic", detail: "request started without a recorded press")
            }
            owner[item] = click
            writeLocked(event: "requested", click: click, item: item, pr: body["pr_url"] as? String,
                        head: body["head_sha"] as? String, reason: origin)
        case "click_dropped":
            pendingPress.removeValue(forKey: item)
            guard let click = owner[item] else { return }
            writeLocked(event: "dropped", click: click, item: item, reason: body["reason"] as? String)
        case "request_scheduled":
            guard let request else { return }
            let click = owner[item] ?? {
                let implicit = UUID().uuidString
                writeLocked(event: "programmatic_request", click: implicit, item: item, surface: "programmatic",
                            detail: "merge request sent without a recorded press")
                return implicit
            }()
            clickByRequest[request] = click
            inFlight[request] = (click, item)
            clickItem[click] = item
            let revisions = (body["confirmed_revisions"] as? [Any])?.count ?? 0
            writeLocked(event: "scheduled", click: click, item: item, request: request,
                        detail: revisions > 0 ? "resend confirming \(revisions) open revision(s)" : nil)
        case "request_sent":
            guard let request, let click = clickByRequest[request] else { return }
            writeLocked(event: "sent", click: click, item: item, request: request)
        case "send_failed":
            guard let click = owner[item] else { return }
            inFlight = inFlight.filter { $0.value.click != click }
            writeLocked(event: "send_failed", click: click, item: item, reason: "not_connected")
        case "reply":
            guard let request, let click = clickByRequest[request] else { return }
            inFlight.removeValue(forKey: request)
            let type = body["type"] as? String ?? ""
            let reason: String
            switch type {
            case "merge_when_ready_accepted": reason = "accepted"
            case "merge_confirmation_required":
                reason = "confirmation_required"
            case "work_error", "error": reason = "error"
            default: reason = type
            }
            let detail = (body["action"] as? String) ?? (body["message"] as? String).map { String($0.prefix(300)) }
            writeLocked(event: "reply", click: click, item: item, request: request, reason: reason, detail: detail)
        case "timed_out":
            guard let request, let click = clickByRequest[request] else { return }
            inFlight.removeValue(forKey: request)
            writeLocked(event: "timed_out", click: click, item: item, request: request)
        case "settled_from_intent":
            guard let click = request.flatMap({ clickByRequest[$0] }) else { return }
            if let request { inFlight.removeValue(forKey: request) }
            writeLocked(event: "settled", click: click, item: item, request: request, detail: body["intent_id"] as? String)
        default:
            return
        }
    }

    /// The connection dropped or changed: every request still awaiting a
    /// reply and every open-revisions decision is abandoned by the app. Not
    /// a merge outcome; the engine may still have acted on a sent request.
    func connectionLost(message: String) {
        lock.lock()
        defer { lock.unlock() }
        guard enabled else { return }
        var seen = Set<String>()
        for (request, entry) in inFlight.sorted(by: { $0.key < $1.key }) where seen.insert(entry.click).inserted {
            writeLocked(event: "connection_lost", click: entry.click, item: entry.item, request: request, detail: message)
        }
        for (item, click) in revisionClick.sorted(by: { $0.key < $1.key }) where seen.insert(click).inserted {
            writeLocked(event: "connection_lost", click: click, item: item, reason: "open_revisions", detail: message)
        }
        inFlight = [:]
        revisionClick = [:]
        pendingPress = [:]
        dialogClicks = [:]
    }

    private func writeLocked(
        event: String, click: String, item: String? = nil, pr: String? = nil, head: String? = nil,
        surface: String? = nil, input: String? = nil, request: String? = nil, reason: String? = nil,
        detail: String? = nil
    ) {
        let now = Int64(Date().timeIntervalSince1970 * 1000)
        if !sessionStarted {
            sessionStarted = true
            seq += 1
            let version = Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String ?? "unknown"
            journal.append(MergeClickRecord(tsEpochMs: now, eventID: UUID().uuidString, clickID: "",
                                            event: "session_started", appSession: appSession, seq: seq,
                                            detail: "app \(version)"))
        }
        seq += 1
        let record = MergeClickRecord(
            tsEpochMs: now, eventID: UUID().uuidString, clickID: click, event: event, appSession: appSession,
            seq: seq, workItemID: item.flatMap { $0.isEmpty ? nil : $0 }, prURL: pr.flatMap { $0.isEmpty ? nil : $0 },
            headSHA: head.flatMap { $0.isEmpty ? nil : $0 }, surface: surface, input: input, requestID: request,
            reason: reason, detail: detail
        )
        let saved = journal.append(record)
        if !saved && !failureReported, let report = recordingFailure {
            if Thread.isMainThread {
                MainActor.assumeIsolated { report() }
            } else {
                Task { @MainActor in report() }
            }
        }
        failureReported = !saved
    }
}
