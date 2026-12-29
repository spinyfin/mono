import Foundation
import UpdateCore
#if canImport(AppKit)
import AppKit
#endif

/// Small driver over `UpdateModel` / `UpdateLifecycle` for `bossctl update`.
///
/// Replies to the engine immediately, then checks, stages, swaps, arms the
/// relaunch helper, saves drafts, and `exit(0)`s. Never calls
/// `NSApplication.terminate`, so an attached sheet cannot cancel the exit.
@MainActor
final class OperatorAppUpdateDriver {
    static let shared = OperatorAppUpdateDriver()

    private(set) weak var updateModel: UpdateModel?
    private(set) weak var chat: ChatViewModel?

    /// Injectable for tests: return `false` to simulate a helper that cannot arm.
    var armHelper: (() -> Bool)?
    /// Injectable for tests: skip the real bundle swap.
    var applySwapOverride: (() -> UpdateLifecycle.OperatorSwapOutcome)?
    var exitProcess: () -> Void = {
        exit(0)
    }
    var draftFileURL: URL?
    var flushIdeaDraftsOverride: (() -> Void)?
    var composerDraftForTesting: CoordinatorChatDraft?
    /// Skip the live checker in tests.
    var checkResultOverride: UpdateCheckResult?

    private var inFlight: Task<Void, Never>?
    private(set) var latest = EngineAppUpdateSnapshot.idle("")

    func attach(updateModel: UpdateModel, chat: ChatViewModel) {
        self.updateModel = updateModel
        self.chat = chat
        CoordinatorChatDraftStore.restore(into: chat.coordinatorChat.composerDraft, from: draftFileURL)
        latest = EngineAppUpdateSnapshot.idle(updateModel.runningVersion.description)
    }

    func attachForTesting(updateModel: UpdateModel, composerDraft: CoordinatorChatDraft) {
        self.updateModel = updateModel
        self.chat = nil
        self.composerDraftForTesting = composerDraft
        latest = EngineAppUpdateSnapshot.idle(updateModel.runningVersion.description)
    }

    func waitForWorkForTesting() async {
        await inFlight?.value
    }

    func resetForTesting() {
        inFlight = nil
        latest = EngineAppUpdateSnapshot.idle("")
        updateModel = nil
        chat = nil
        armHelper = nil
        applySwapOverride = nil
        exitProcess = { exit(0) }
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
            startWork(checkOnly: true)
        case .start:
            if inFlight != nil {
                reply(currentSnapshot())
                return
            }
            reply(checkingSnapshot())
            startWork(checkOnly: false)
        }
    }

    private func startWork(checkOnly: Bool) {
        if inFlight != nil { return }
        inFlight = Task { [weak self] in
            await self?.run(checkOnly: checkOnly)
            self?.inFlight = nil
        }
    }

    private func run(checkOnly: Bool) async {
        guard let model = updateModel else {
            publish(failed("update model is not attached"))
            return
        }
        if model.isDevBuild {
            publish(refused(model, reason: "development build; updates are not installed into a dev binary"))
            return
        }

        latest = checkingSnapshot(from: model)
        let result = if let checkResultOverride {
            checkResultOverride
        } else {
            await model.checkNow(autoStage: false)
        }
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
        case .available(let update):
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
            if checkOnly { return }
        }

        guard case .available(let update) = result else { return }

        latest.status = .downloading
        if applySwapOverride == nil {
            await model.stageAvailableUpdateAndWait()
        }
        switch model.downloadState {
        case .failed(_, let reason), .installFailed(_, let reason):
            publish(failed(reason, model: model, to: update.version.description, attempt: update.attemptID))
            return
        case .readyToInstall, .installedPendingRelaunch, .downloading, .idle:
            break
        }

        latest.status = .installing
        flushDrafts(persistComposer: false)

        let swap = applySwapOverride?() ?? UpdateLifecycle.applyOperatorSwap(armHelper: armHelper)
        switch swap {
        case .notApplied:
            publish(failed(
                "could not replace the installed app (not writable, or the swap rolled back)",
                model: model,
                to: update.version.description,
                attempt: update.attemptID
            ))
        case .helperNotArmed:
            publish(failed(
                "relaunch helper could not be armed; the app was left running",
                model: model,
                to: update.version.description,
                attempt: update.attemptID
            ))
        case .armed:
            flushDrafts(persistComposer: true)
            latest = EngineAppUpdateSnapshot(
                status: .restarting,
                from: model.runningVersion.description,
                to: update.version.description,
                attempt: update.attemptID,
                reason: nil,
                appVersion: model.runningVersion.description
            )
            exitProcess()
        }
    }

    private func flushDrafts(persistComposer: Bool) {
        if let override = flushIdeaDraftsOverride {
            override()
        } else {
            chat?.flushIdeaDraft()
        }
        guard persistComposer else { return }
        let text = chat?.coordinatorChat.composerDraft.text ?? composerDraftForTesting?.text ?? ""
        CoordinatorChatDraftStore.save(text: text, to: draftFileURL)
    }

    private func currentSnapshot() -> EngineAppUpdateSnapshot {
        if let model = updateModel, latest.appVersion.isEmpty {
            return EngineAppUpdateSnapshot.idle(model.runningVersion.description)
        }
        return latest
    }

    private func checkingSnapshot(from model: UpdateModel? = nil) -> EngineAppUpdateSnapshot {
        let version = (model ?? updateModel)?.runningVersion.description ?? latest.appVersion
        latest = EngineAppUpdateSnapshot(
            status: .checking,
            from: version,
            to: latest.to,
            attempt: latest.attempt,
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
