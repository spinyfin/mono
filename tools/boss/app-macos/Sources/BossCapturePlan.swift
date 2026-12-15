import AppKit
import CoreFoundation
import Foundation
import os

private let capturePlanLog = Logger(subsystem: "dev.spinyfin.bossmacapp", category: "capture-plan")

/// The argument vector the capture code sees for the entry currently running.
///
/// Single-capture launches set no override and read `CommandLine.arguments`
/// directly. A `--capture-plan` run swaps in each entry's generated vector so
/// every existing capture flag (`--capture-reveal-state=`, fixture flags,
/// `--capture-appearance`, …) resolves per entry without relaunching.
enum CaptureInvocation {
    private static let override = OSAllocatedUnfairLock<[String]?>(initialState: nil)

    /// The real process argv, bypassing the module's capture-plan shim.
    static var processArguments: [String] { Swift.CommandLine.arguments }

    static var arguments: [String] {
        override.withLock { $0 } ?? processArguments
    }

    static func setOverride(_ arguments: [String]?) {
        override.withLock { $0 = arguments }
    }
}

/// Module-local shadow of the stdlib `CommandLine`.
///
/// Capture implementations read `CommandLine.arguments` for their flags.
/// Declaring this type in the Boss module makes those reads resolve here, so a
/// capture plan can swap the whole argument vector between entries without
/// editing every capture file. Non-capture uses that need the real process
/// argv (Ghostty init, single-capture replay) name `Swift.CommandLine`
/// explicitly.
enum CommandLine {
    static var arguments: [String] { CaptureInvocation.arguments }
}

/// One screenshot in a `--capture-plan`.
struct BossCapturePlanEntry: Equatable, Sendable {
    /// Destination PNG path.
    var output: String
    /// `--capture-reveal-state` value (fixture family / lifecycle state).
    var revealState: String?
    /// `light` or `dark`.
    var appearance: String?
    /// Content size as `WxH`.
    var size: CGSize?
    /// Delay before this entry's grab.
    var captureAfter: TimeInterval?
    /// `--capture-brief-markdown` fixture file.
    var briefMarkdown: String?
    /// `--capture-card-json` fixture file (merge-popover / guide cards).
    var cardJSON: String?
    /// `--capture-review-footer` fixture variant.
    var reviewFooter: String?
    /// `--capture-attachment-image` fixture file.
    var attachmentImage: String?
    /// `--capture-merge-status-file` fixture file.
    var mergeStatusFile: String?
    /// Extra capture flags for this entry (e.g. `--capture-reveal-rows=8`).
    var arguments: [String]
    /// Single-capture plans use the original argv verbatim so every existing
    /// `--capture-*` flag keeps working without being re-modelled here.
    var rawInvocation: [String]?

    var appModel: BossCapturePlan.AppModel? {
        if revealState == "coordinator-chat-live" { return .coordinatorChatLive }
        if revealState == "tooltip-churn" { return .tooltipChurn }
        if arguments.contains("--capture-metrics") { return .metrics }
        if arguments.contains("--capture-token-usage") { return .tokenUsage }
        return nil
    }

    var invocationArguments: [String] {
        if let rawInvocation { return rawInvocation }
        var args = ["Boss"]
        if let revealState { args.append("--capture-reveal-state=\(revealState)") }
        if let appearance { args.append("--capture-appearance=\(appearance)") }
        if let size {
            args.append("--capture-size=\(dimension(size.width))x\(dimension(size.height))")
        }
        if let captureAfter { args.append("--capture-after=\(captureAfter)") }
        if let briefMarkdown { args.append("--capture-brief-markdown=\(briefMarkdown)") }
        if let cardJSON { args.append("--capture-card-json=\(cardJSON)") }
        if let reviewFooter { args.append("--capture-review-footer=\(reviewFooter)") }
        if let attachmentImage { args.append("--capture-attachment-image=\(attachmentImage)") }
        if let mergeStatusFile { args.append("--capture-merge-status-file=\(mergeStatusFile)") }
        args.append("--capture-to=\(output)")
        args.append(contentsOf: arguments)
        return args
    }

    private func dimension(_ value: CGFloat) -> String {
        if value == value.rounded() {
            return String(Int(value))
        }
        return String(Double(value))
    }
}

/// A batch of screenshots captured by one app launch.
struct BossCapturePlan: Equatable, Sendable {
    /// Default overall deadline; a background watchdog exits non-zero if
    /// capture processing stalls.
    static let defaultTimeout: TimeInterval = 300

    var entries: [BossCapturePlanEntry]
    /// Families whose probes must observe the model owned by the app.
    enum AppModel: String, Hashable {
        case coordinatorChatLive, tooltipChurn, metrics, tokenUsage
    }

    var appModel: AppModel? {
        entries.compactMap(\.appModel).first
    }

    /// Overall timeout in seconds; `nil` uses `defaultTimeout`.
    var timeout: TimeInterval?

    /// Existing single-capture flags are a one-entry plan: the original argv
    /// is replayed verbatim so every existing `--capture-*` flag still works.
    static func singleCapture(arguments: [String], timeout: TimeInterval?) -> BossCapturePlan {
        let parsed = BossCaptureArgs.parse(arguments)
        let entry = BossCapturePlanEntry(
            output: parsed.captureTo ?? "<capture>",
            revealState: nil,
            appearance: nil,
            size: nil,
            captureAfter: nil,
            briefMarkdown: nil,
            cardJSON: nil,
            reviewFooter: nil,
            attachmentImage: nil,
            mergeStatusFile: nil,
            arguments: arguments,
            rawInvocation: arguments
        )
        return BossCapturePlan(entries: [entry], timeout: timeout)
    }

    /// Load a JSON plan. Shape:
    ///
    /// ```json
    /// {
    ///   "timeoutSeconds": 180,
    ///   "captures": [
    ///     {"output": "/tmp/a.png", "revealState": "done",
    ///      "appearance": "light", "size": "1600x900",
    ///      "briefMarkdown": "/tmp/brief.md",
    ///      "arguments": ["--capture-reveal-rows=8"]}
    ///   ]
    /// }
    /// ```
    static func load(path: String) throws -> BossCapturePlan {
        let data: Data
        do {
            data = try Data(contentsOf: URL(fileURLWithPath: path))
        } catch {
            throw BossCapturePlanLoadError(problems: [
                "could not read plan '\(path)': \(error.localizedDescription)"
            ])
        }
        let json: Any
        do {
            json = try JSONSerialization.jsonObject(with: data)
        } catch {
            throw BossCapturePlanLoadError(problems: [
                "plan '\(path)' is not valid JSON: \(error.localizedDescription)"
            ])
        }

        var rawCaptures: [Any] = []
        var timeout: TimeInterval?
        if let array = json as? [Any] {
            rawCaptures = array
        } else if let object = json as? [String: Any] {
            if let value = object["captures"] ?? object["entries"] {
                guard let array = value as? [Any] else {
                    throw BossCapturePlanLoadError(problems: [
                        "plan '\(path)': 'captures' must be an array"
                    ])
                }
                rawCaptures = array
            } else {
                throw BossCapturePlanLoadError(problems: [
                    "plan '\(path)': missing 'captures' array"
                ])
            }
            if let value = object["timeoutSeconds"] ?? object["timeout"] {
                guard let number = value as? NSNumber,
                      CFGetTypeID(number) != CFBooleanGetTypeID(),
                      number.doubleValue.isFinite,
                      number.doubleValue > 0
                else {
                    throw BossCapturePlanLoadError(problems: [
                        "plan '\(path)': 'timeoutSeconds' must be finite and > 0"
                    ])
                }
                timeout = number.doubleValue
            }
        } else {
            throw BossCapturePlanLoadError(problems: [
                "plan '\(path)': expected a JSON object with a 'captures' array"
            ])
        }
        guard !rawCaptures.isEmpty else {
            throw BossCapturePlanLoadError(problems: [
                "plan '\(path)': 'captures' is empty"
            ])
        }

        var entries: [BossCapturePlanEntry] = []
        var problems: [String] = []
        for (index, raw) in rawCaptures.enumerated() {
            if let entry = parseEntry(raw, index: index, problems: &problems) {
                entries.append(entry)
            }
        }
        if Set(entries.compactMap(\.appModel)).count > 1 {
            problems.append("plan combines capture families that require different shared app models; run coordinator-chat-live, tooltip-churn, metrics, and token-usage in separate plans")
        }
        guard problems.isEmpty else {
            throw BossCapturePlanLoadError(problems: problems)
        }
        return BossCapturePlan(entries: entries, timeout: timeout)
    }

    /// Flags that have a first-class plan field. `arguments` is for the many
    /// fixture-specific flags; letting it restate these would make precedence
    /// depend on the order of JSON keys and the generated argv.
    private static let reservedEntryArguments: Set<String> = [
        "--capture-plan",
        "--capture-timeout",
        "--capture-to",
        "--capture-reveal-state",
        "--capture-appearance",
        "--capture-size",
        "--capture-after",
        "--capture-brief-markdown",
        "--capture-card-json",
        "--capture-review-footer",
        "--capture-attachment-image",
        "--capture-merge-status-file",
    ]

    private static func parseEntry(
        _ raw: Any,
        index: Int,
        problems: inout [String]
    ) -> BossCapturePlanEntry? {
        let label = "capture \(index + 1)"
        guard let object = raw as? [String: Any] else {
            problems.append("\(label): expected a JSON object")
            return nil
        }

        var entryProblems: [String] = []
        let output = (object["output"] as? String) ?? (object["captureTo"] as? String)
        guard let output, !output.isEmpty else {
            problems.append("\(label): missing non-empty 'output' path")
            return nil
        }

        var revealState: String?
        if let value = object["revealState"] {
            if let string = value as? String, !string.isEmpty {
                revealState = string
            } else {
                entryProblems.append("'revealState' must be a non-empty string")
            }
        }

        var appearance: String?
        if let value = object["appearance"] {
            if let raw = value as? String,
               let normalized = BossCaptureArgs.normalizedAppearance(raw) {
                appearance = normalized
            } else {
                entryProblems.append("'appearance' must be 'light' or 'dark'")
            }
        }

        var size: CGSize?
        if let value = object["size"] {
            if let raw = value as? String, let parsed = BossCaptureArgs.parseSize(raw) {
                size = parsed
            } else {
                entryProblems.append("'size' must be WxH with finite width and height > 1")
            }
        }

        var captureAfter: TimeInterval?
        if let value = object["after"] ?? object["captureAfter"] {
            if let number = value as? NSNumber,
               CFGetTypeID(number) != CFBooleanGetTypeID(),
               number.doubleValue.isFinite,
               number.doubleValue >= 0 {
                captureAfter = number.doubleValue
            } else {
                entryProblems.append("'after' must be finite seconds >= 0")
            }
        }

        func optionalString(_ key: String) -> String? {
            guard let value = object[key] else { return nil }
            if let string = value as? String, !string.isEmpty {
                return string
            }
            entryProblems.append("'\(key)' must be a non-empty string")
            return nil
        }

        let briefMarkdown = optionalString("briefMarkdown")
        let cardJSON = optionalString("cardJson") ?? optionalString("cardJSON")
        let reviewFooter = optionalString("reviewFooter")
        let attachmentImage = optionalString("attachmentImage")
        let mergeStatusFile = optionalString("mergeStatusFile")

        var arguments: [String] = []
        if let value = object["arguments"] {
            if let array = value as? [String] {
                arguments = array
                for argument in array {
                    let name = argument.split(separator: "=", maxSplits: 1)
                        .first
                        .map(String.init) ?? argument
                    if reservedEntryArguments.contains(name) {
                        entryProblems.append(
                            "'arguments' entry '\(argument)' restates a plan field; use the field"
                        )
                    }
                }
            } else {
                entryProblems.append("'arguments' must be an array of strings")
            }
        }

        guard entryProblems.isEmpty else {
            problems.append("\(label): \(entryProblems.joined(separator: "; "))")
            return nil
        }
        let entry = BossCapturePlanEntry(
            output: output,
            revealState: revealState,
            appearance: appearance,
            size: size,
            captureAfter: captureAfter,
            briefMarkdown: briefMarkdown,
            cardJSON: cardJSON,
            reviewFooter: reviewFooter,
            attachmentImage: attachmentImage,
            mergeStatusFile: mergeStatusFile,
            arguments: arguments,
            rawInvocation: nil
        )
        let parsed = BossCaptureArgs.parse(entry.invocationArguments)
        if !parsed.parseErrors.isEmpty {
            problems.append("\(label): \(parsed.parseErrors.joined(separator: "; "))")
            return nil
        }
        return entry
    }
}

struct BossCapturePlanLoadError: Error, CustomStringConvertible {
    var problems: [String]

    var description: String {
        "invalid capture plan: \(problems.joined(separator: "; "))"
    }
}

/// Runs a `BossCapturePlan` sequentially. The app supplies `hooks`; tests
/// supply fakes so multiple-capture order and the timeout path can be pinned
/// without constructing an NSWindow (which segfaults in the XCTest host).
@MainActor
final class BossCapturePlanRunner {
    struct Hooks {
        /// Start one entry's capture. Completion arrives via
        /// `captureDidComplete()` (normally through the app's terminate
        /// interception).
        var dispatch: @MainActor (BossCapturePlanEntry) -> Void
        /// Close any windows the previous entry created.
        var cleanup: @MainActor () -> Void
        /// All entries finished. `0` is success; the app terminates.
        var finish: @MainActor (Int32) -> Void
        /// The overall watchdog fired. Must not return.
        var timeoutExit: @Sendable (String) -> Void
    }

    static var shared: BossCapturePlanRunner?

    private let plan: BossCapturePlan
    private let hooks: Hooks
    private let timeoutGate = TimeoutGate()
    private let progress = PlanProgress()
    private var currentIndex = 0
    private var finished = false

    init(plan: BossCapturePlan, hooks: Hooks) {
        self.plan = plan
        self.hooks = hooks
    }

    /// True while a capture entry is running. AppKit must not treat the
    /// intentional close of a fixture window between entries as "last window
    /// closed → quit".
    var isActive: Bool { !finished && !timeoutGate.isDone && !plan.entries.isEmpty }

    func start() {
        guard !plan.entries.isEmpty else { finish(0); return }
        armTimeout()
        dispatchCurrentEntry()
    }

    /// Called by `AppDelegate.applicationShouldTerminate` when capture code
    /// calls `NSApp.terminate(nil)`. Consumes the terminate request while an
    /// entry is running so the app can move to the next entry instead of
    /// exiting. The final entry lets the original terminate request proceed;
    /// re-issuing `NSApp.terminate` from inside this delegate would nest
    /// AppKit's termination path.
    func interceptTerminate() -> Bool {
        guard !finished, !plan.entries.isEmpty else { return false }
        guard !timeoutGate.isDone else { return true }
        if currentIndex == plan.entries.count - 1 {
            guard timeoutGate.markDone() else { return true }
            finished = true
            return false
        }
        captureDidComplete()
        return true
    }

    /// Mark the current entry complete. Safe to call from a capture callback.
    func captureDidComplete() {
        guard !finished, !timeoutGate.isDone, currentIndex < plan.entries.count else { return }
        currentIndex += 1
        if currentIndex >= plan.entries.count {
            finish(0)
            return
        }
        hooks.cleanup()
        dispatchCurrentEntry()
    }

    private func dispatchCurrentEntry() {
        let entry = plan.entries[currentIndex]
        progress.update(index: currentIndex, output: entry.output)
        CaptureInvocation.setOverride(entry.invocationArguments)
        hooks.dispatch(entry)
    }

    private func finish(_ code: Int32) {
        guard !finished else { return }
        guard timeoutGate.markDone() else { return }
        finished = true
        hooks.finish(code)
    }

    private func armTimeout() {
        let timeout = plan.timeout ?? BossCapturePlan.defaultTimeout
        guard timeout > 0 else { return }
        let total = plan.entries.count
        let timeoutExit = hooks.timeoutExit
        let progress = self.progress
        let timeoutGate = self.timeoutGate
        // A dedicated thread, not a main-queue timer: the watchdog must still
        // fire when the capture's main thread is the thing that hung. The
        // one-shot gate makes normal completion and the watchdog race-safe.
        Thread.detachNewThread {
            Thread.sleep(forTimeInterval: timeout)
            guard timeoutGate.markDone() else { return }
            let snapshot = progress.snapshot()
            let current = min(snapshot.index + 1, total)
            let output = snapshot.output.isEmpty ? "unknown output" : snapshot.output
            let message = "capture timed out after \(Int(timeout))s "
                + "at capture \(current)/\(total) (\(output)); exiting non-zero"
            capturePlanLog.error("\(message, privacy: .public)")
            timeoutExit(message)
        }
    }
}

/// One-shot gate shared by normal completion and the watchdog. The first
/// caller wins; the loser must not terminate or advance the plan.
private final class TimeoutGate: @unchecked Sendable {
    private let lock = NSLock()
    private var done = false

    var isDone: Bool {
        lock.lock()
        defer { lock.unlock() }
        return done
    }

    func markDone() -> Bool {
        lock.lock()
        defer { lock.unlock() }
        if done { return false }
        done = true
        return true
    }
}

/// Main-actor progress mirrored behind a lock so the background watchdog can
/// name the entry that hung without touching actor-isolated state.
private final class PlanProgress: @unchecked Sendable {
    private let lock = NSLock()
    private var index = 0
    private var output = ""

    func update(index: Int, output: String) {
        lock.lock()
        defer { lock.unlock() }
        self.index = index
        self.output = output
    }

    func snapshot() -> (index: Int, output: String) {
        lock.lock()
        defer { lock.unlock() }
        return (index, output)
    }
}