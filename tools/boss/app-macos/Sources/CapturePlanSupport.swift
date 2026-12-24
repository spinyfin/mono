import CoreFoundation
import Foundation
import os

/// The batch-file shape shared by full-app (`BossCapturePlan`) and component
/// (`ComponentCapturePlan`) capture plans: either a bare array of captures, or
/// an object with `captures` (or `entries`) and an optional `timeoutSeconds`
/// (or `timeout`). Each plan type parses its own entries.
struct CapturePlanEnvelope {
    var captures: [Any]
    var timeout: TimeInterval?

    static func read(path: String) throws(CapturePlanEnvelopeError) -> Data {
        do {
            return try Data(contentsOf: URL(fileURLWithPath: path))
        } catch {
            throw CapturePlanEnvelopeError(problem: "could not read plan '\(path)': \(error.localizedDescription)")
        }
    }

    static func parse(data: Data, sourceLabel: String) throws(CapturePlanEnvelopeError) -> CapturePlanEnvelope {
        func fail(_ problem: String) -> CapturePlanEnvelopeError {
            CapturePlanEnvelopeError(problem: "plan '\(sourceLabel)'\(problem)")
        }
        let json: Any
        do {
            json = try JSONSerialization.jsonObject(with: data)
        } catch {
            throw fail(" is not valid JSON: \(error.localizedDescription)")
        }

        let captures: [Any]
        var timeout: TimeInterval?
        if let array = json as? [Any] {
            captures = array
        } else if let object = json as? [String: Any] {
            guard let value = object["captures"] ?? object["entries"] else {
                throw fail(": missing 'captures' array")
            }
            guard let array = value as? [Any] else {
                throw fail(": 'captures' must be an array")
            }
            captures = array
            if let value = object["timeoutSeconds"] ?? object["timeout"] {
                guard let number = finiteNumber(value), number > 0 else {
                    throw fail(": 'timeoutSeconds' must be finite and > 0")
                }
                timeout = number
            }
        } else {
            throw fail(": expected a JSON object with a 'captures' array")
        }
        guard !captures.isEmpty else {
            throw fail(": 'captures' is empty")
        }
        return CapturePlanEnvelope(captures: captures, timeout: timeout)
    }

    /// Parse every capture, collecting all entry problems rather than stopping
    /// at the first.
    func parseEntries<Entry>(
        _ parse: (Any, Int, inout [String]) -> Entry?
    ) -> (entries: [Entry], problems: [String]) {
        var entries: [Entry] = []
        var problems: [String] = []
        for (index, raw) in captures.enumerated() {
            if let entry = parse(raw, index, &problems) {
                entries.append(entry)
            }
        }
        return (entries, problems)
    }

    /// A finite JSON number; booleans are not numbers.
    static func finiteNumber(_ value: Any) -> Double? {
        guard let number = value as? NSNumber,
              CFGetTypeID(number) != CFBooleanGetTypeID(),
              number.doubleValue.isFinite
        else { return nil }
        return number.doubleValue
    }
}

struct CapturePlanEnvelopeError: Error {
    var problem: String
}

/// Overall deadline for a batch of captures, shared by both capture runners.
///
/// It waits on a dedicated thread, not a main-queue timer, so it still fires
/// when the hung thing is the capture's main thread. Normal completion and the
/// timeout race through one gate: whoever calls `markDone()` first wins.
///
/// The deadline covers the whole batch, so the capture in progress when it
/// fires is not necessarily the slow one. The timeout message therefore gives
/// the time spent on every capture, and what the current one was doing.
final class CaptureWatchdog: Sendable {
    private struct State {
        var done = false
        var index = 0
        var output = ""
        var finished: [CaptureTiming] = []
        var current: CaptureTiming?
    }

    private let total: Int
    private let state = OSAllocatedUnfairLock(initialState: State())

    init(total: Int) {
        self.total = total
    }

    var isDone: Bool {
        state.withLock { $0.done }
    }

    /// Returns `true` for the first caller only.
    @discardableResult
    func markDone() -> Bool {
        state.withLock {
            if $0.done { return false }
            $0.done = true
            return true
        }
    }

    /// Record the capture in progress so a timeout can name it. The previous
    /// capture, if any, ends here.
    func update(index: Int, output: String) {
        let now = ProcessInfo.processInfo.systemUptime
        state.withLock {
            if var previous = $0.current {
                previous.finish(at: now)
                $0.finished.append(previous)
            }
            $0.index = index
            $0.output = output
            $0.current = CaptureTiming(output: output, startedAt: now)
        }
    }

    /// Record which stage the current capture has reached.
    func enter(phase: String) {
        let now = ProcessInfo.processInfo.systemUptime
        state.withLock { $0.current?.enter(phase: phase, at: now) }
    }

    /// Record the step within the current phase.
    func note(_ detail: String) {
        state.withLock { $0.current?.detail = detail }
    }

    /// Timing of the capture in progress, for its success line.
    func currentTimingSummary() -> String {
        let now = ProcessInfo.processInfo.systemUptime
        return state.withLock { $0.current?.summary(at: now) ?? "" }
    }

    func timeoutMessage(timeout: TimeInterval) -> String {
        let now = ProcessInfo.processInfo.systemUptime
        let (index, output, finished, active) = state.withLock { ($0.index, $0.output, $0.finished, $0.current) }
        let current = min(index + 1, max(1, total))
        var message = "capture timed out after \(Int(timeout))s at capture \(current)/\(total) "
            + "(\(output.isEmpty ? "unknown output" : output))"
        if let active {
            message += ", during \(active.activity(at: now))"
            message += "; the limit covers the whole run, time per capture: "
                + (finished.map { $0.summary(at: now) } + [active.summary(at: now) + " so far"])
                .joined(separator: ", ")
        }
        return message + "; exiting non-zero"
    }

    func arm(timeout: TimeInterval, onTimeout: @escaping @Sendable (String) -> Void) {
        guard timeout > 0 else { return }
        Thread.detachNewThread { [self] in
            Thread.sleep(forTimeInterval: timeout)
            guard markDone() else { return }
            onTimeout(timeoutMessage(timeout: timeout))
        }
    }
}

/// Time spent on one capture, split into the phases its runner reported.
private struct CaptureTiming {
    private let output: String
    private let startedAt: TimeInterval
    private var finishedAt: TimeInterval?
    private var phases: [(name: String, startedAt: TimeInterval)] = []
    var detail: String?

    init(output: String, startedAt: TimeInterval) {
        self.output = output
        self.startedAt = startedAt
    }

    mutating func enter(phase: String, at now: TimeInterval) {
        phases.append((phase, now))
        detail = nil
    }

    mutating func finish(at now: TimeInterval) {
        finishedAt = now
    }

    /// The phase and step in progress, e.g. `drive fixture for 12.0s (turn 1 sent)`.
    func activity(at now: TimeInterval) -> String {
        guard let phase = phases.last else { return "an unreported phase" }
        return "\(phase.name) for \(Self.seconds(now - phase.startedAt))" + (detail.map { " (\($0))" } ?? "")
    }

    /// e.g. `streaming-light.png 9.1s [mount 0.4s, settle 1.2s, drive fixture 7.5s]`.
    func summary(at now: TimeInterval) -> String {
        let end = finishedAt ?? now
        let name = URL(fileURLWithPath: output).lastPathComponent
        let ends = phases.dropFirst().map(\.startedAt) + [end]
        let parts = zip(phases, ends).map { "\($0.name) \(Self.seconds($1 - $0.startedAt))" }
        return "\(name) \(Self.seconds(end - startedAt))"
            + (parts.isEmpty ? "" : " [\(parts.joined(separator: ", "))]")
    }

    private static func seconds(_ value: TimeInterval) -> String {
        String(format: "%.1fs", value)
    }
}
