import Foundation

/// Execution history, attachments, transcripts, and live-status toggles.
extension ChatViewModel {
    /// Fetch the execution history for `taskId` from the engine.
    /// Clears any cached rows first so the viewer shows a loading state.
    /// The engine replies with an `executions_list` event that populates
    /// [[executionsByTaskID]].
    func loadExecutions(taskId: String) {
        executionsByTaskID[taskId] = nil
        executionsLoadFailureByTaskID.removeValue(forKey: taskId)
        executionsStaleTaskIDs.remove(taskId)
        executionsInFlightTaskIDs.insert(taskId)
        engine.sendListExecutions(taskId: taskId)
    }

    /// Fetch the screenshot evidence for `taskId`'s revision chain from the
    /// engine. Clears any cached rows first so the viewer shows a loading
    /// state. The engine replies with an `attachments_list` event that
    /// populates [[attachmentsByTaskID]].
    func loadAttachments(taskId: String) {
        attachmentsByTaskID[taskId] = nil
        attachmentsLoadFailureByTaskID.removeValue(forKey: taskId)
        attachmentsInFlightTaskIDs.insert(taskId)
        engine.sendListAttachmentsForWorkItem(taskId: taskId)
    }

    /// Cache key for `transcriptsByExecutionID`. Execution-level requests use
    /// `executionId` verbatim; per-run requests scope by `runId` so multiple
    /// runs of one requeued execution never overwrite each other.
    static func transcriptCacheKey(executionId: String, runId: String? = nil) -> String {
        if let runId, !runId.isEmpty {
            return "\(executionId)#\(runId)"
        }
        return executionId
    }

    func transcriptState(executionId: String, runId: String? = nil) -> TranscriptLoadState? {
        transcriptsByExecutionID[Self.transcriptCacheKey(executionId: executionId, runId: runId)]
    }

    func requestTranscriptSelection(taskId: String, executionId: String, runId: String? = nil) {
        pendingTranscriptSelectionByTaskID[taskId] = TranscriptSelectionRequest(
            executionId: executionId,
            runId: runId
        )
    }

    @discardableResult
    func consumePendingTranscriptSelection(taskId: String) -> TranscriptSelectionRequest? {
        pendingTranscriptSelectionByTaskID.removeValue(forKey: taskId)
    }

    /// Fetch the rendered transcript for `executionId` (or a specific `runId`
    /// within it) the first time it is requested. Selecting an execution in
    /// the viewer calls this; an already-loaded, in-flight, or unavailable
    /// transcript is left untouched so re-selecting a row doesn't re-hit the
    /// engine. Use [[refreshTranscript(executionId:runId:)]] to force a
    /// re-fetch.
    func loadTranscript(executionId: String, runId: String? = nil) {
        let key = Self.transcriptCacheKey(executionId: executionId, runId: runId)
        if transcriptsByExecutionID[key] != nil { return }
        transcriptsByExecutionID[key] = .loading
        engine.sendExecutionTranscript(executionId: executionId, runId: runId)
    }

    /// Force a re-fetch of `executionId`'s transcript — the "Refresh"
    /// affordance on a still-running (live) execution, and the periodic
    /// poll while a live transcript's view is open. Deliberately leaves an
    /// already-`.loaded` doc in place while the fetch is in flight instead
    /// of flipping to `.loading`: swapping to the loading placeholder and
    /// back tears down and remounts `TranscriptView`, which resets its
    /// scroll position and per-segment expansion state on every refresh.
    /// Only [[loadTranscript(executionId:runId:)]]'s first fetch (nothing
    /// loaded yet) needs the loading placeholder.
    func refreshTranscript(executionId: String, runId: String? = nil) {
        let key = Self.transcriptCacheKey(executionId: executionId, runId: runId)
        if transcriptsByExecutionID[key] == nil {
            transcriptsByExecutionID[key] = .loading
        }
        engine.sendExecutionTranscript(executionId: executionId, runId: runId)
    }
}
