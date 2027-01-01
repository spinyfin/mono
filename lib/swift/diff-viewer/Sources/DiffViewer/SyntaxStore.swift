import DiffModel
import Foundation
import os

/// Gets the colour, and for a file without a patch the diff itself, for the
/// files of one document that are near the viewport. Work on a file happens in
/// steps, and hunk-only colour is shown while a base file is on its way.
@MainActor
final class SyntaxStore {
    enum Update {
        /// New colour for a file's lines.
        case colored(file: Int)
        /// The diff of a file that had only a message, with the width of its
        /// widest line in character cells.
        case computed(file: Int, document: DiffDocument, columns: Int)
        /// The provided base of a file is not the one its patch was made from.
        case rejected(file: Int)
        /// The old side has been asked for so hidden context can be named.
        case contextLoading(file: Int)
        /// Verified old and new sides, for revealing hidden unchanged lines.
        case context(file: Int, contents: DiffContextContents, windows: DiffContextWindows?)
        /// The old side is missing, so hidden context cannot be named.
        case contextUnavailable(file: Int)
    }

    /// Work that takes a turn on the processor.
    private enum Job: Sendable {
        /// Colour from the patch alone.
        case hunks
        /// Check a base against the patch, then colour both complete sides.
        case base(Data)
        /// Colour a file whose complete sides the document holds.
        case complete
        /// Compute the diff of a file from its contents.
        case diff(DiffFileContents)
        /// Apply a base so hidden context can be named, without colouring.
        case contextBase(Data)
    }

    private enum Outcome: Sendable {
        case colors(DiffSyntaxHighlights, parse: DiffContextContents.Parse?, windows: DiffContextWindows?)
        case computed(DiffDocument, columns: Int)
        case context(DiffContextContents)
        case contextUnusable
        case rejected
        case failed
    }

    /// A job off the main thread, whose outcome the main thread can also wait
    /// for without yielding.
    private final class RunningJob: Sendable {
        let job: Job
        private let done = DispatchSemaphore(value: 0)
        private let result = OSAllocatedUnfairLock<Outcome?>(initialState: nil)

        init(_ job: Job) { self.job = job }

        var outcome: Outcome? { result.withLock { $0 } }

        func complete(_ outcome: Outcome) {
            result.withLock { $0 = outcome }
            done.signal()
        }

        func wait(until deadline: DispatchTime) -> Bool {
            guard done.wait(timeout: deadline) == .success else { return false }
            done.signal()
            return true
        }
    }

    private struct Record {
        /// A snapshot holding only this file.
        var document: DiffDocument
        var colored = false
        /// Waiting for a turn.
        var job: Job?
        /// The request or job in flight.
        var task: Task<Void, Never>?
        /// The job behind `task`, while it is a job rather than a request.
        var running: RunningJob?
        /// A first draw has already been held for this file.
        var awaited = false
        /// Sides a cancelled contents fetch should ask for again if the file
        /// returns to the viewport.
        var fetchingSides: DiffSides?
        /// The old side was asked for so hidden context can be named.
        var askedForContext = false
        /// Hidden context has already been published, so a colour rebuild must
        /// not show the loading row or replace the expansion.
        var publishedContext = false
    }

    /// Jobs running at once. Requests to the host are not limited here.
    private static let jobLimit = 2

    private let contextPolicy: DiffContextPolicy
    private let document: DiffDocument
    private let highlighter: (any SyntaxHighlighting)?
    private let contents: (any DiffContentProvider)?
    private var records: [Int: Record] = [:]
    private let colors = SyntaxSpanCache()
    /// The files wanted now, most urgent first.
    private var wanted: [Int] = []
    private var runningJobs = 0
    var onUpdate: ((Update) -> Void)?

    var spanBytes: Int { colors.spanBytes }

    var isIdle: Bool {
        records.values.allSatisfy { $0.task == nil } && !wanted.contains { records[$0]?.job != nil }
    }

    init(document: DiffDocument, highlighter: (any SyntaxHighlighting)?, contents: (any DiffContentProvider)?,
         contextPolicy: DiffContextPolicy = .patch) {
        self.contextPolicy = contextPolicy
        self.document = document
        self.highlighter = highlighter
        self.contents = contents
    }

    func cancel() {
        onUpdate = nil
        wanted = []
        for record in records.values { record.task?.cancel() }
        records = [:]
        colors.removeAll()
    }

    /// Starts whatever the files need that has not been started. Work for files
    /// no longer listed waits until they are listed again.
    func need(_ files: [Int]) {
        wanted = files
        colors.need(files)
        let keep = Set(files)
        for (index, record) in records where !keep.contains(index) && record.fetchingSides != nil {
            record.task?.cancel()
            records[index]?.task = nil
        }
        for file in files {
            if records[file] == nil {
                plan(file)
            } else if let record = records[file], record.colored, colors[file] == nil,
                      record.task == nil, record.job == nil {
                // Recreate evicted colour from the retained document. Computed
                // diffs keep their geometry and do not request contents again.
                records[file]?.colored = false
                records[file]?.askedForContext = false
                records[file]?.job = record.document.files[0].hasCompleteContents ? .complete : .hunks
            } else if let record = records[file], record.task == nil, record.job == nil,
                      let sides = record.fetchingSides {
                request(sides, forFile: file)
            }
        }
        startJobs()
    }

    func spans(for line: DiffLine, inFile file: Int) -> [SyntaxSpan] {
        guard let record = records[file] else { return [] }
        let side: DiffSide = line.kind == .deletion ? .old : .new
        guard let address = line.address(in: record.document.files[0].id, side: side) else { return [] }
        if let spans = colors[file]?[address], !spans.isEmpty { return spans }
        let highlights = side == .old ? colors.fileHighlights(of: file).old : colors.fileHighlights(of: file).new
        let fileSpans = highlights.map { $0[address.lineNumber] } ?? []
        return fileSpans.isEmpty ? [] : Array(fileSpans)
    }

    func fileHighlights(of file: Int) -> (old: FileSyntaxHighlights?, new: FileSyntaxHighlights?) {
        colors.fileHighlights(of: file)
    }

    // MARK: Steps

    private func plan(_ file: Int) {
        records[file] = Record(document: document.isolating(file: file))
        let planned = document.files[file]
        if planned.error != nil { return }
        if let unavailable = planned.unavailable {
            if unavailable.canCompute { request(.both, forFile: file) }
            return
        }
        if highlighter != nil, !planned.hunks.isEmpty {
            records[file]?.job = planned.hasCompleteContents ? .complete : .hunks
        } else if wantsContext(forFile: file) {
            if planned.hasCompleteContents {
                records[file]?.job = .complete
            } else {
                requestContext(forFile: file)
            }
        }
    }

    private func request(_ sides: DiffSides, forFile file: Int) {
        guard let contents, let id = records[file]?.document.files[0].id else { return }
        records[file]?.fetchingSides = sides
        records[file]?.task = Task { [weak self] in
            let supplied = try? await contents.contents(for: id, needing: sides)
            guard !Task.isCancelled else { return }
            self?.received(supplied, sides: sides, forFile: file)
        }
    }

    private func requestContext(forFile file: Int) {
        guard records[file]?.askedForContext != true else { return }
        guard contents != nil else { return }
        guard wantsBase(forFile: file) || wantsContext(forFile: file) else { return }
        records[file]?.askedForContext = true
        if records[file]?.publishedContext != true,
           wantsContext(forFile: file),
           let planned = records[file]?.document.files[0],
           DiffFileExpansion.loading(file: planned).gaps.contains(where: { $0.count > 0 }) {
            onUpdate?(.contextLoading(file: file))
        }
        request(.old, forFile: file)
    }

    private func received(_ supplied: DiffFileContents?, sides: DiffSides, forFile file: Int) {
        records[file]?.task = nil
        records[file]?.fetchingSides = nil
        var gotBase = false
        if let supplied, let id = records[file]?.document.files[0].id {
            switch sides {
            case .old:
                if let base = supplied.old {
                    records[file]?.job = highlighter == nil ? .contextBase(base) : .base(base)
                    gotBase = true
                }
            case .both:
                // A side the file has but the host did not supply would read
                // as added or deleted, so the message stays instead.
                if id.oldPath == nil || supplied.old != nil, id.newPath == nil || supplied.new != nil {
                    records[file]?.job = .diff(DiffFileContents(old: id.oldPath == nil ? nil : supplied.old,
                                                                new: id.newPath == nil ? nil : supplied.new))
                    gotBase = true
                }
            }
        }
        if !gotBase, sides == .old, wantsContext(forFile: file), records[file]?.publishedContext != true {
            onUpdate?(.contextUnavailable(file: file))
        }
        startJobs()
    }

    private func startJobs() {
        for file in wanted where runningJobs < Self.jobLimit {
            start(file)
        }
    }

    private func start(_ file: Int) {
        guard let record = records[file], record.task == nil, let job = record.job else { return }
        records[file]?.job = nil
        runningJobs += 1
        let document = record.document
        let highlighter = highlighter
        let policy = contextPolicy
        let running = RunningJob(job)
        let work = Task.detached(priority: .userInitiated) {
            running.complete(await Self.run(job, document: document, highlighter: highlighter, policy: policy))
        }
        records[file]?.running = running
        records[file]?.task = Task { [weak self] in
            await withTaskCancellationHandler { await work.value } onCancel: { work.cancel() }
            guard !Task.isCancelled else { return }
            self?.deliver(running, forFile: file)
        }
    }

    private func deliver(_ running: RunningJob, forFile file: Int) {
        // A waited-for job has been delivered before its task gets a turn.
        guard records[file]?.running === running, let outcome = running.outcome else { return }
        records[file]?.running = nil
        finished(running.job, with: outcome, forFile: file)
    }

    /// Blocks the main thread, for `limit` at most, until the syntax context of
    /// `files` has been published. Only files whose contents are already here
    /// are waited for, and each only once. The job limit does not apply.
    func waitForContext(_ files: [Int], atMost limit: Duration) {
        guard contextPolicy != .patch, highlighter != nil else { return }
        let local = files.filter { file in
            guard let record = records[file], !record.awaited, !record.publishedContext,
                  wantsContext(forFile: file) else { return false }
            switch record.running?.job ?? record.job {
            case .complete, .base: return true
            default: return false
            }
        }
        for file in local {
            records[file]?.awaited = true
            start(file)
        }
        let parts = limit.components
        let deadline = DispatchTime.now()
            + .nanoseconds(Int(parts.seconds * 1_000_000_000 + parts.attoseconds / 1_000_000_000))
        for file in local {
            guard let running = records[file]?.running, running.wait(until: deadline) else { continue }
            deliver(running, forFile: file)
        }
    }

    private func finished(_ job: Job, with outcome: Outcome, forFile file: Int) {
        runningJobs -= 1
        records[file]?.task = nil
        switch outcome {
        case let .colors(highlights, parse, windows):
            let hadColor = colors[file]?.isEmpty == false
            let previous = colors.fileHighlights(of: file)
            let hadWrap = previous.old?.hasWrappableLine == true || previous.new?.hasWrappableLine == true
            colors.insert(highlights.lines, oldFile: highlights.oldFile, newFile: highlights.newFile, for: file)
            records[file]?.colored = true
            let hasWrap = highlights.oldFile?.hasWrappableLine == true || highlights.newFile?.hasWrappableLine == true
            if !highlights.lines.isEmpty || hadColor || hasWrap || hadWrap { onUpdate?(.colored(file: file)) }
            if case .hunks = job {
                if (Self.canUseBase(highlights) && wantsBase(forFile: file)) || wantsContext(forFile: file) {
                    requestContext(forFile: file)
                }
            } else {
                publishParse(parse, forFile: file, windows: windows)
            }
        case let .computed(computed, columns):
            records[file]?.document = computed
            if (highlighter != nil && !computed.files[0].hunks.isEmpty) || computed.files[0].canRevealHiddenContext {
                records[file]?.job = .complete
            }
            onUpdate?(.computed(file: file, document: computed, columns: columns))
        case let .context(contents):
            publishParse(.ready(contents), forFile: file)
        case .contextUnusable:
            publishParse(.unusable, forFile: file)
        case .rejected:
            onUpdate?(.rejected(file: file))
        case .failed:
            if wantsContext(forFile: file), records[file]?.publishedContext != true {
                onUpdate?(.contextUnavailable(file: file))
            }
        }
        startJobs()
    }

    private func publishParse(_ parse: DiffContextContents.Parse?, forFile file: Int, windows: DiffContextWindows? = nil) {
        guard let parse else { return }
        switch parse {
        case let .ready(contents):
            records[file]?.publishedContext = true
            if contents.gaps.contains(where: { $0.count > 0 }) {
                onUpdate?(.context(file: file, contents: contents, windows: windows))
            } else {
                onUpdate?(.contextUnavailable(file: file))
            }
        case .unusable:
            records[file]?.publishedContext = true
            onUpdate?(.contextUnavailable(file: file))
        case .mismatch:
            onUpdate?(.rejected(file: file))
        }
    }

    /// False when no base would give the file any colour.
    private static func canUseBase(_ highlights: DiffSyntaxHighlights) -> Bool {
        highlights.oldStatus != .unsupportedLanguage && highlights.oldStatus != .unavailable
    }

    private func wantsBase(forFile file: Int) -> Bool {
        guard let planned = records[file]?.document.files[0] else { return false }
        return planned.id.oldPath != nil && planned.baseRejection == nil
    }

    private func wantsContext(forFile file: Int) -> Bool {
        records[file]?.document.files[0].canRevealHiddenContext == true
    }

    // MARK: Off the main thread

    private nonisolated static func run(_ job: Job, document: DiffDocument,
                                        highlighter: (any SyntaxHighlighting)?, policy: DiffContextPolicy) async -> Outcome {
        let file = document.files[0]
        var old: Data?
        var new: Data?
        switch job {
        case .hunks:
            break
        case let .base(base), let .contextBase(base):
            guard case let .applied(derived) = document.applyPatch(of: file, toBase: base) else { return .rejected }
            old = base
            new = derived
            if case .contextBase = job {
                return parseOutcome(DiffContextContents.parse(old: base, new: derived ?? Data(), file: file))
                    ?? .failed
            }
        case .complete:
            old = document.fullContent(for: file, side: .old)
            new = document.fullContent(for: file, side: .new)
        case let .diff(supplied):
            let input = DiffFileInput(oldPath: file.id.oldPath, newPath: file.id.newPath, status: file.status,
                                      source: .contents(old: supplied.old, new: supplied.new))
            let computed = DiffDocument(files: [input])
            return .computed(computed, columns: DiffLayout.widestLine(in: computed, wrappingMarkdown: false))
        }
        let parse = contextParse(old: old, new: new, file: file)
        do {
            guard let highlighter else {
                return parseOutcome(parse) ?? .failed
            }
            let highlights = try await highlighter.highlights(
                document: document, file: file.id, oldContents: old, newContents: new,
                language: language(of: file.id), includingContext: policy != .patch)
            return .colors(highlights, parse: parse, windows: DiffContextWindows.select(
                file: file, highlights: highlights, policy: policy))
        } catch {
            return parseOutcome(parse) ?? .failed
        }
    }

    private nonisolated static func contextParse(old: Data?, new: Data?, file: DiffFile) -> DiffContextContents.Parse? {
        guard file.canRevealHiddenContext, let old else { return nil }
        return DiffContextContents.parse(old: old, new: new ?? Data(), file: file)
    }

    private nonisolated static func parseOutcome(_ parse: DiffContextContents.Parse?) -> Outcome? {
        switch parse {
        case let .ready(contents): return .context(contents)
        case .unusable: return .contextUnusable
        case .mismatch: return .rejected
        case nil: return nil
        }
    }

    /// The language name the highlighter is asked for, taken from the path.
    nonisolated static func language(of file: DiffFileID) -> String {
        DiffSourceLanguage.languageName(forPath: file.newPath ?? file.oldPath ?? "")
    }
}
