import Foundation
import ProcessExitGuard
import UpdateCore
#if canImport(AppKit)
import AppKit
#endif

/// What the old app leaves for the relaunched one, so a status request after
/// the restart can say how the install it was asked for ended.
struct OperatorUpdateRecord: Codable, Equatable {
    var attempt: String?
    var from: String
    var to: String
    /// Seconds since the epoch.
    var savedAt: TimeInterval

    /// Older records belong to an install nobody is still waiting on.
    static let lifetime: TimeInterval = 3600

    static func load(from url: URL, now: Date = Date()) -> OperatorUpdateRecord? {
        guard let data = try? Data(contentsOf: url),
              let record = try? JSONDecoder().decode(OperatorUpdateRecord.self, from: data),
              now.timeIntervalSince1970 - record.savedAt < lifetime
        else { return nil }
        return record
    }

    func save(to url: URL) throws {
        try FileManager.default.createDirectory(
            at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
        try JSONEncoder().encode(self).write(to: url, options: .atomic)
    }
}

/// Small driver over `UpdateModel` / `UpdateLifecycle` for `bossctl update`.
///
/// Replies to the engine immediately, then checks, stages, saves drafts, swaps,
/// arms the relaunch helper, and `exit(0)`s. Never calls
/// `NSApplication.terminate`, so an attached sheet cannot cancel the exit.
@MainActor
final class OperatorAppUpdateDriver {
    static let shared = OperatorAppUpdateDriver()

    private(set) weak var updateModel: UpdateModel?
    private(set) weak var chat: ChatViewModel?

    /// Injectable for tests: skip the real bundle swap.
    var applySwapOverride: ((VersionTuple) -> UpdateLifecycle.OperatorSwapOutcome)?
    /// Injectable for tests: stand in for download + verify, returning the state it ends in.
    var stageOverride: (() async -> UpdateDownloadState)?
    /// Injectable for tests: where the app is installed and whether it can be replaced.
    var installLocation: @MainActor () -> (path: String, writable: Bool) = OperatorAppUpdateDriver.liveInstallLocation
    /// Injectable for tests: the persisted rollback record for a version.
    var rollbackLookupOverride: ((VersionTuple) -> RollbackRecord?)?
    /// Injectable for tests: hold the check until the test releases it.
    var beforeCheckForTesting: (() async -> Void)?
    var exitProcess: () -> Void = OperatorAppUpdateDriver.liveExitProcess
    var draftFileURL: URL?
    var flushIdeaDraftsOverride: (() -> Void)?
    var composerDraftForTesting: CoordinatorChatDraft?
    /// Skip the live checker in tests.
    var checkResultOverride: UpdateCheckResult?

    private var inFlight: Task<Void, Never>?
    /// Set when the in-flight work must install, including when a start joins a check.
    private var installRequested = false
    private(set) var latest = EngineAppUpdateSnapshot.idle("")

    /// Called from `applicationDidFinishLaunching`, which runs on every launch.
    func attach(updateModel: UpdateModel) {
        self.updateModel = updateModel
        latest = EngineAppUpdateSnapshot.idle(updateModel.runningVersion.description)
    }

    /// Called once from `ChatViewModel.startIfNeeded()`. Restores, and consumes,
    /// the composer text saved before a `bossctl update` restart.
    func attach(chat: ChatViewModel) {
        self.chat = chat
        CoordinatorChatDraftStore.restore(into: chat.coordinatorChat.composerDraft, from: draftFileURL)
    }

    func attachForTesting(updateModel: UpdateModel, composerDraft: CoordinatorChatDraft) {
        self.updateModel = updateModel
        self.chat = nil
        self.composerDraftForTesting = composerDraft
        installLocation = { ("/Applications/Boss.app", true) }
        draftFileURL = URL(
            fileURLWithPath: ProcessInfo.processInfo.environment["TEST_TMPDIR"] ?? NSTemporaryDirectory(),
            isDirectory: true
        )
        .appendingPathComponent("operator-update-\(UUID().uuidString)")
        .appendingPathComponent("coordinator-chat-draft.json")
        latest = EngineAppUpdateSnapshot.idle(updateModel.runningVersion.description)
    }

    func waitForWorkForTesting() async {
        await inFlight?.value
    }

    func resetForTesting() {
        inFlight = nil
        installRequested = false
        stageOverride = nil
        installLocation = OperatorAppUpdateDriver.liveInstallLocation
        rollbackLookupOverride = nil
        beforeCheckForTesting = nil
        latest = EngineAppUpdateSnapshot.idle("")
        updateModel = nil
        chat = nil
        applySwapOverride = nil
        exitProcess = OperatorAppUpdateDriver.liveExitProcess
        draftFileURL = nil
        flushIdeaDraftsOverride = nil
        composerDraftForTesting = nil
        checkResultOverride = nil
    }

    func handle(op: EngineAppUpdateOp, requestId: String, engine: EngineClient) {
        handle(op: op) { snapshot in
            engine.sendAppUpdateResponse(requestId: requestId, snapshot: snapshot)
        }
    }

    func handle(op: EngineAppUpdateOp, reply: (EngineAppUpdateSnapshot) -> Void) {
        switch op {
        case .status:
            reply(currentSnapshot())
        case .check:
            if inFlight != nil {
                reply(currentSnapshot())
                return
            }
            reply(checkingSnapshot())
            startWork(install: false)
        case .start:
            if inFlight != nil {
                installRequested = true
                reply(currentSnapshot())
                return
            }
            reply(checkingSnapshot())
            startWork(install: true)
        }
    }

    private func startWork(install: Bool) {
        if inFlight != nil { return }
        installRequested = install
        inFlight = Task { [weak self] in
            await self?.run()
            self?.inFlight = nil
        }
    }

    private func run() async {
        guard let model = updateModel else {
            publish(failed("update model is not attached"))
            return
        }
        if model.isDevBuild {
            publish(refused(model, reason: "development build; updates are not installed into a dev binary"))
            return
        }

        latest = checkingSnapshot(from: model)
        await beforeCheckForTesting?()
        let result = if let checkResultOverride {
            checkResultOverride
        } else {
            await model.checkNow(autoStage: false)
        }
        let update: AvailableUpdate
        switch result {
        case .upToDate:
            publish(upToDate(model, reason: nil))
            return
        case .rateLimited(let retryAfter):
            publish(failed("rate-limited; retry after \(retryAfter)", model: model))
            return
        case .networkError(let message):
            publish(failed(message, model: model))
            return
        case .available(let available):
            update = available
        }
        if model.isBlocked(update.version) {
            let rollback = model.rollbackRecord(for: update.version)
            let reason = rollback.map {
                "version \($0.version) was rolled back (\($0.reason.rawValue)); not retrying silently"
            } ?? "version \(update.version) is blocklisted after a failed launch; not retrying silently"
            publish(EngineAppUpdateSnapshot(
                status: rollback == nil ? .refused : .rolledBack,
                from: model.runningVersion.description,
                to: update.version.description,
                attempt: update.attemptID,
                reason: reason,
                appVersion: model.runningVersion.description
            ))
            return
        }
        latest = EngineAppUpdateSnapshot(
            status: .available,
            from: model.runningVersion.description,
            to: update.version.description,
            attempt: update.attemptID,
            reason: nil,
            appVersion: model.runningVersion.description
        )
        guard installRequested else { return }
        await install(update, model: model)
    }

    private func install(_ update: AvailableUpdate, model: UpdateModel) async {
        let target = update.version
        func fail(_ reason: String) {
            publish(failed(reason, model: model, to: target.description, attempt: update.attemptID))
        }

        let location = installLocation()
        guard location.writable else {
            var snapshot = refused(
                model,
                reason: "\(location.path) cannot be replaced: its parent directory is not writable"
            )
            snapshot.to = target.description
            snapshot.attempt = update.attemptID
            publish(snapshot)
            return
        }

        latest.status = .downloading
        let staged: UpdateDownloadState
        if let stageOverride {
            staged = await stageOverride()
        } else {
            await model.stageAvailableUpdateAndWait()
            staged = model.downloadState
        }
        switch staged {
        case .readyToInstall(let version) where version == target:
            break
        case .installedPendingRelaunch(let version, _) where version == target:
            break
        case .failed(_, let reason), .installFailed(_, let reason):
            fail(reason)
            return
        case .idle:
            fail("the download of \(target) was cancelled; nothing was installed")
            return
        case .downloading(let version, _):
            fail("the download of \(target) was superseded by \(version), which is still downloading; run the update again")
            return
        case .readyToInstall(let version), .installedPendingRelaunch(let version, _):
            fail("version \(version) is staged instead of the checked version \(target); run the update again")
            return
        }

        latest.status = .installing
        flushIdeaDrafts()

        // Everything the relaunched app needs is saved before the bundle is
        // touched or the helper armed, so a failed write leaves nothing waiting.
        let draftURL = draftFileURL ?? CoordinatorChatDraftStore.fileURL()
        let composerText = chat?.coordinatorChat.composerDraft.text ?? composerDraftForTesting?.text ?? ""
        guard CoordinatorChatDraftStore.save(text: composerText, to: draftURL) else {
            fail("could not save the unsent composer text to \(draftURL.path); the app was left running")
            return
        }
        var record = OperatorUpdateRecord(
            attempt: update.attemptID,
            from: model.runningVersion.description,
            to: target.description,
            savedAt: Date().timeIntervalSince1970
        )
        do {
            try record.save(to: recordURL)
        } catch {
            discardHandoff(draftURL: draftURL)
            fail("could not save the update record to \(recordURL.path): \(error.localizedDescription)")
            return
        }

        let swap = applySwapOverride?(target)
            ?? UpdateLifecycle.applyOperatorSwap(target: target)
        switch swap {
        case .notApplied(let reason):
            discardHandoff(draftURL: draftURL)
            fail(reason)
        case .helperNotArmed:
            discardHandoff(draftURL: draftURL)
            fail(
                "version \(target) is installed on disk but Boss could not be relaunched; "
                    + "version \(model.runningVersion) is still running and \(target) takes effect "
                    + "when Boss is next quit and reopened"
            )
        case .armed(let attempt):
            record.attempt = attempt
            // The first write succeeded; if this rewrite fails that record stands.
            try? record.save(to: recordURL)
            latest = EngineAppUpdateSnapshot(
                status: .restarting,
                from: record.from,
                to: record.to,
                attempt: attempt,
                reason: nil,
                appVersion: record.from
            )
            exitProcess()
        }
    }

    private func flushIdeaDrafts() {
        if let override = flushIdeaDraftsOverride {
            override()
        } else {
            chat?.flushIdeaDraft()
        }
    }

    private var recordURL: URL {
        (draftFileURL ?? CoordinatorChatDraftStore.fileURL())
            .deletingLastPathComponent()
            .appendingPathComponent("operator-update.json")
    }

    /// The app is staying up: drop what was saved for a relaunch, so a later
    /// launch neither restores stale composer text nor reports this install.
    private func discardHandoff(draftURL: URL) {
        CoordinatorChatDraftStore.save(text: "", to: draftURL)
        try? FileManager.default.removeItem(at: recordURL)
    }

    private func currentSnapshot() -> EngineAppUpdateSnapshot {
        guard let model = updateModel else { return latest }
        if latest.status == .idle {
            return relaunchOutcome(model) ?? EngineAppUpdateSnapshot.idle(model.runningVersion.description)
        }
        return latest
    }

    /// How the install that restarted the app ended. Read on each request and
    /// not consumed: the relaunch watchdog may still replace this process.
    private func relaunchOutcome(_ model: UpdateModel) -> EngineAppUpdateSnapshot? {
        guard let record = OperatorUpdateRecord.load(from: recordURL),
              let target = VersionTuple.parse(record.to)
        else { return nil }
        let running = model.runningVersion
        var snapshot = EngineAppUpdateSnapshot(
            status: .upToDate,
            from: record.from,
            to: record.to,
            attempt: record.attempt,
            reason: nil,
            appVersion: running.description
        )
        if running == target { return snapshot }
        let rollback = rollbackLookupOverride.map { $0(target) } ?? model.rollbackRecord(for: target)
        if let rollback, rollback.attemptID == nil || record.attempt == nil || rollback.attemptID == record.attempt {
            snapshot.status = .rolledBack
            snapshot.reason = rollback.noticeText
        } else {
            snapshot.status = .failed
            snapshot.reason = "Boss relaunched as \(running), not \(record.to); see the update log"
        }
        return snapshot
    }

    /// Marks the exit as deliberate so `ProcessExitGuard` does not record it.
    private static let liveExitProcess: () -> Void = {
        boss_exit_guard_expect_current_thread()
        exit(0)
    }

    private static func liveInstallLocation() -> (path: String, writable: Bool) {
        (Bundle.main.bundleURL.path, UpdateLifecycle.installer().isInstallLocationWritable())
    }

    private func checkingSnapshot(from model: UpdateModel? = nil) -> EngineAppUpdateSnapshot {
        let version = (model ?? updateModel)?.runningVersion.description ?? latest.appVersion
        latest = EngineAppUpdateSnapshot(
            status: .checking,
            from: version,
            to: nil,
            attempt: nil,
            reason: nil,
            appVersion: version
        )
        return latest
    }

    private func upToDate(_ model: UpdateModel, reason: String?) -> EngineAppUpdateSnapshot {
        EngineAppUpdateSnapshot(
            status: .upToDate,
            from: model.runningVersion.description,
            to: nil,
            attempt: nil,
            reason: reason,
            appVersion: model.runningVersion.description
        )
    }

    private func refused(_ model: UpdateModel, reason: String) -> EngineAppUpdateSnapshot {
        EngineAppUpdateSnapshot(
            status: .refused,
            from: model.runningVersion.description,
            to: nil,
            attempt: nil,
            reason: reason,
            appVersion: model.runningVersion.description
        )
    }

    private func failed(
        _ reason: String,
        model: UpdateModel? = nil,
        to: String? = nil,
        attempt: String? = nil
    ) -> EngineAppUpdateSnapshot {
        let version = (model ?? updateModel)?.runningVersion.description ?? latest.appVersion
        return EngineAppUpdateSnapshot(
            status: .failed,
            from: version,
            to: to ?? latest.to,
            attempt: attempt ?? latest.attempt,
            reason: reason,
            appVersion: version
        )
    }

    private func publish(_ snapshot: EngineAppUpdateSnapshot) {
        latest = snapshot
    }
}
