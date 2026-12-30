import Foundation

// Folds the tool calls between two pieces of visible text into one run. Shared
// by the coordinator chat and worker conversations; pure, so it can be tested
// without rendering.

/// The finished calls, and the thinking between them, that one summary line
/// stands for.
struct CoordinatorChatToolRun: Equatable, Sendable {
    struct Member: Equatable, Sendable {
        /// The transcript row id the member would have on its own.
        let id: String
        let item: CoordinatorChatItem
    }

    /// The id of one of the members, kept as calls join the run so the row
    /// keeps its identity, scroll position and open state.
    let id: String
    let members: [Member]
    /// A later call is shown on its own line below the summary, so the last
    /// member is not the last thing that happened.
    let isFollowedByWork: Bool
}

enum CoordinatorChatToolRunGrouping {
    struct Element {
        let id: String
        /// Nil for a divider, which ends a run.
        let item: CoordinatorChatItem?
        let isLive: Bool
    }

    enum Row: Equatable {
        /// An element shown as it is.
        case source(Int)
        /// A folded run. `representative` is the element whose id the run took.
        case run(CoordinatorChatToolRun, representative: Int)
    }

    struct Result {
        let rows: [Row]
        /// Run id of every folded member; feed it back on the next call.
        let runIDs: [String: String]
    }

    private enum Placement {
        /// Ends the run: something the reader reads.
        case breaker
        /// Folds into the summary.
        case fold
        /// Stays on its own line, after the summary.
        case pinned
        case drop
    }

    /// - Parameter tailCovered: a streaming reply or unsent message follows the
    ///   last element, so its thinking is no longer the latest thing.
    static func group(
        _ elements: [Element],
        tailCovered: Bool,
        previousRunIDs: [String: String]
    ) -> Result {
        let awaitingPermission = pendingPermissionCallIDs(elements)
        var rows: [Row] = []
        var runIDs: [String: String] = [:]
        var claimed = Set<String>()
        var folded: [Int] = []
        var stretch: [(index: Int, folds: Bool)] = []

        func flush() {
            defer {
                folded.removeAll(keepingCapacity: true)
                stretch.removeAll(keepingCapacity: true)
            }
            // Thinking alone is already one short line; only calls make a run.
            guard let lastCall = folded.last(where: { isToolCall(elements[$0].item) }) else {
                rows.append(contentsOf: stretch.map { .source($0.index) })
                return
            }
            let memberIDs = Set(folded.map { elements[$0].id })
            let inherited = folded.lazy
                .compactMap { previousRunIDs[elements[$0].id] }
                .first { memberIDs.contains($0) && !claimed.contains($0) }
            let runID = inherited ?? elements[folded[0]].id
            claimed.insert(runID)
            let members = folded.compactMap { index in
                elements[index].item.map { CoordinatorChatToolRun.Member(id: elements[index].id, item: $0) }
            }
            for member in members { runIDs[member.id] = runID }
            let run = CoordinatorChatToolRun(
                id: runID,
                members: members,
                isFollowedByWork: stretch.contains { entry in
                    !entry.folds && entry.index > lastCall && isWork(elements[entry.index].item)
                }
            )
            let representative = folded.first { elements[$0].id == runID } ?? folded[0]
            rows.append(.run(run, representative: representative))
            rows.append(contentsOf: stretch.filter { !$0.folds }.map { .source($0.index) })
        }

        for (index, element) in elements.enumerated() {
            let isLatest = index == elements.count - 1 && element.isLive && !tailCovered
            switch placement(of: element, isLatest: isLatest, awaitingPermission: awaitingPermission) {
            case .breaker:
                flush()
                rows.append(.source(index))
            case .fold:
                folded.append(index)
                stretch.append((index, true))
            case .pinned:
                stretch.append((index, false))
            case .drop:
                break
            }
        }
        flush()
        return Result(rows: rows, runIDs: runIDs)
    }

    private static func placement(
        of element: Element,
        isLatest: Bool,
        awaitingPermission: Set<String>
    ) -> Placement {
        guard let item = element.item else { return .breaker }
        switch item.kind {
        case .usage:
            return .drop
        case .thought:
            return isLatest ? .pinned : .fold
        case let .toolCall(tool):
            if CoordinatorChatAgentItem.legacy(tool) != nil { return .pinned }
            if awaitingPermission.contains(tool.toolCallId) { return .pinned }
            // An unfinished call in an archived session will never finish.
            let unfinished = tool.status == .pending || tool.status == .inProgress
            if element.isLive, unfinished, (tool.nonExecutionKind ?? "").isEmpty { return .pinned }
            return .fold
        case .agent, .permissionRequest:
            return .pinned
        case .message, .turnBoundary, .notice, .unknown:
            return .breaker
        }
    }

    private static func pendingPermissionCallIDs(_ elements: [Element]) -> Set<String> {
        var ids = Set<String>()
        for element in elements where element.isLive {
            guard case let .permissionRequest(request)? = element.item?.kind,
                  request.resolution == .pending,
                  let callID = request.toolCallId
            else { continue }
            ids.insert(callID)
        }
        return ids
    }

    private static func isToolCall(_ item: CoordinatorChatItem?) -> Bool {
        if case .toolCall? = item?.kind { return true }
        return false
    }

    private static func isWork(_ item: CoordinatorChatItem?) -> Bool {
        switch item?.kind {
        case .toolCall, .agent: true
        default: false
        }
    }
}

// MARK: - Summary

/// The sentence a run is summarised with, as styled pieces.
struct CoordinatorChatToolRunSummary: Equatable, Sendable {
    enum Style: Equatable, Sendable {
        case plain
        case count
        case failure
        case notRun
    }

    struct Segment: Equatable, Sendable {
        let text: String
        let style: Style
    }

    let segments: [Segment]
    var sentence: String { segments.map(\.text).joined() }

    /// Clauses appear in this order.
    private enum Action: CaseIterable {
        case edited, read, searched, listed, ran, other

        var verb: String {
            switch self {
            case .edited: "edited"
            case .read: "read"
            case .searched: "searched for"
            case .listed: "listed"
            case .ran: "ran"
            case .other: "used"
            }
        }

        func noun(_ count: Int) -> String {
            let one = count == 1
            return switch self {
            case .edited, .read: one ? "file" : "files"
            case .searched: one ? "pattern" : "patterns"
            case .listed: one ? "directory" : "directories"
            case .ran: one ? "shell command" : "shell commands"
            case .other: one ? "tool" : "tools"
            }
        }
    }

    /// What one call did: `key` tells distinct targets apart, `name` is shown.
    private struct Target {
        let key: String
        let name: String
    }

    /// One kind's part of the sentence: by name where that is short enough,
    /// and by count.
    private struct Clause {
        let named: [Segment]?
        let counted: [Segment]
    }

    /// Past this, names give way to counts so the sentence stays a line.
    private static let maxSentenceLength = 80
    private static let maxNameLength = 32
    private static let maxNamesLength = 48
    private static let maxFailedNameLength = 60

    init(_ run: CoordinatorChatToolRun) {
        var calls: [CoordinatorChatToolCallItem] = []
        var thoughts = 0
        for member in run.members {
            switch member.item.kind {
            case let .toolCall(tool): calls.append(tool)
            case .thought: thoughts += 1
            default: break
            }
        }

        let notRun = calls.filter { !($0.nonExecutionKind ?? "").isEmpty }
        let unfinished = calls.filter {
            ($0.nonExecutionKind ?? "").isEmpty && ($0.status == .pending || $0.status == .inProgress)
        }
        let finished = calls.filter {
            ($0.nonExecutionKind ?? "").isEmpty && $0.status != .pending && $0.status != .inProgress
        }
        let lists = [(calls: notRun, label: "not run"), (calls: unfinished, label: "unfinished")]
            .filter { !$0.calls.isEmpty }

        // What follows the finished calls. It goes ahead of the name lists, so
        // that none of it reads as one of their entries.
        var suffix: [Segment] = []
        if thoughts > 0 {
            suffix.append(Segment(text: finished.isEmpty ? "thought" : ", thought", style: .plain))
            if thoughts > 1 {
                suffix.append(Segment(text: " ", style: .plain))
                suffix.append(Segment(text: "\(thoughts)", style: .count))
                suffix.append(Segment(text: " times", style: .plain))
            }
        }
        let failed = finished.filter(Self.isFailed)
        if !failed.isEmpty {
            suffix.append(Segment(text: " · ", style: .plain))
            suffix.append(Segment(text: "\(failed.count) failed", style: .failure))
            if calls.count > 1, !run.isFollowedByWork, let last = calls.last, Self.isFailed(last) {
                let lead = failed.count == 1 ? ": " : ", last: "
                // A shorter name leaves room for the lists that follow.
                let limit = lists.isEmpty ? Self.maxFailedNameLength : Self.maxNameLength
                let name = Self.truncated(Self.callName(last), to: limit)
                suffix.append(Segment(text: lead + name, style: .plain))
            }
        }

        // The room each list needs to name one call and count the rest.
        let reserved = lists.reduce(0) { total, list in
            let first = Self.listName(list.calls[0]).count
            let more = list.calls.count > 1 ? Self.moreText(list.calls.count - 1).count : 0
            return total + " · \(list.calls.count) \(list.label): ".count + first + more
        }
        // A lone call is named at any length; beside others it may be counted.
        var segments = calls.count == 1 && finished.count == 1
            ? Self.loneCall(finished[0])
            : Self.clauses(finished, room: Self.maxSentenceLength - Self.length(suffix) - reserved)
        segments.append(contentsOf: suffix)

        var room = Self.maxSentenceLength - Self.length(segments) - reserved
        for list in lists {
            if !segments.isEmpty { segments.append(Segment(text: " · ", style: .plain)) }
            segments.append(Segment(text: "\(list.calls.count) \(list.label): ", style: .notRun))
            var names = [Self.listName(list.calls[0])]
            for tool in list.calls.dropFirst() {
                let name = Self.listName(tool)
                guard name.count + 2 <= room else { break }
                room -= name.count + 2
                names.append(name)
            }
            let more = list.calls.count - names.count
            let text = names.joined(separator: ", ") + (more > 0 ? Self.moreText(more) : "")
            segments.append(Segment(text: text, style: .plain))
        }

        if let first = segments.first {
            let capitalized = first.text.prefix(1).uppercased() + first.text.dropFirst()
            segments[0] = Segment(text: capitalized, style: first.style)
        }
        self.segments = segments
    }

    /// How a call that did not run, or never finished, is listed.
    private static func listName(_ tool: CoordinatorChatToolCallItem) -> String {
        let action = action(tool)
        // A tool's name alone does not say which of its calls this was.
        let name = action == .other ? callName(tool) : firstLine(of: target(action, tool).name)
        return truncated(name, to: maxNameLength)
    }

    private static func moreText(_ count: Int) -> String { ", +\(count) more" }

    private static func clauses(_ calls: [CoordinatorChatToolCallItem], room: Int) -> [Segment] {
        let grouped = Dictionary(grouping: calls, by: action)
        let clauses = Action.allCases.compactMap { action in
            grouped[action].map { clause(action, $0) }
        }
        var chosen = clauses.map { $0.named ?? $0.counted }
        while chosen.reduce(2 * (chosen.count - 1), { $0 + length($1) }) > room {
            // Count the clause that saves the most room first.
            let savings = clauses.indices.map { length(chosen[$0]) - length(clauses[$0].counted) }
            guard let index = savings.indices.max(by: { savings[$0] < savings[$1] }), savings[index] > 0
            else { break }
            chosen[index] = clauses[index].counted
        }
        return Array(chosen.joined(separator: [Segment(text: ", ", style: .plain)]))
    }

    private static func length(_ segments: [Segment]) -> Int {
        segments.reduce(0) { $0 + $1.text.count }
    }

    private static func isFailed(_ tool: CoordinatorChatToolCallItem) -> Bool {
        tool.status == .failed && (tool.nonExecutionKind ?? "").isEmpty
    }

    private static func action(_ tool: CoordinatorChatToolCallItem) -> Action {
        if ["ls", "list", "list_dir", "listdir"].contains(tool.toolName?.lowercased() ?? "") {
            return .listed
        }
        switch tool.toolKind {
        case .edit: return .edited
        case .read: return .read
        case .search: return .searched
        case .execute: return .ran
        case .delete, .move, .think, .fetch, .switchMode, .other: return .other
        }
    }

    /// A run of one call names it, however long; the row truncates.
    private static func loneCall(_ tool: CoordinatorChatToolCallItem) -> [Segment] {
        let action = action(tool)
        // "Used Fetch https://…" reads worse than the call's own title.
        guard action != .other else { return [Segment(text: callName(tool), style: .plain)] }
        let name = target(action, tool).name
        return [Segment(text: "\(action.verb) \(name)", style: .plain)]
    }

    private static func clause(_ action: Action, _ calls: [CoordinatorChatToolCallItem]) -> Clause {
        var seen = Set<String>()
        var names: [String] = []
        // Commands are counted as run; files, patterns and directories once
        // each. Stop collecting names once there are too many to show.
        var count = 0
        for tool in calls {
            let target = target(action, tool)
            let isNew = seen.insert(target.key).inserted
            if isNew, names.count < 3 { names.append(target.name) }
            if isNew || action == .ran || action == .other { count += 1 }
        }
        let allowsNames = (action != .ran && action != .other) || count == seen.count
        let named = allowsNames && namesFit(names, distinct: seen.count)
            ? [Segment(text: "\(action.verb) \(names.joined(separator: " and "))", style: .plain)]
            : nil
        return Clause(named: named, counted: [
            Segment(text: "\(action.verb) ", style: .plain),
            Segment(text: "\(count)", style: .count),
            Segment(text: " \(action.noun(count))", style: .plain),
        ])
    }

    private static func namesFit(_ names: [String], distinct: Int) -> Bool {
        distinct <= 2
            && Set(names).count == names.count
            && names.allSatisfy { $0.count <= maxNameLength && !$0.contains("\n") }
            && names.reduce(0) { $0 + $1.count } <= maxNamesLength
    }

    private static func target(_ action: Action, _ tool: CoordinatorChatToolCallItem) -> Target {
        let input = CoordinatorChatToolInput.fields(tool.input)
        switch action {
        case .edited, .read:
            let path = CoordinatorChatToolInput.string(input, "file_path", "filePath", "path", "notebook_path")
                ?? diffPath(tool.output)
                ?? titleSubject(tool)
            let name = (path as NSString).lastPathComponent
            return Target(key: path, name: name.isEmpty ? path : name)
        case .searched:
            guard let pattern = CoordinatorChatToolInput.string(input, "pattern", "query") else {
                let subject = titleSubject(tool)
                return Target(key: subject, name: subject)
            }
            return Target(key: pattern, name: "“\(pattern)”")
        case .listed:
            let path = CoordinatorChatToolInput.string(input, "path", "directory") ?? titleSubject(tool)
            return Target(key: path, name: path)
        case .ran:
            let command = fullCommand(tool)
            return Target(key: command, name: firstLine(of: command))
        case .other:
            let name = tool.toolName.flatMap { $0.isEmpty ? nil : $0 } ?? callName(tool)
            return Target(key: name, name: name)
        }
    }

    /// The full command string (or else the call's title), used to tell
    /// distinct shell commands apart.
    private static func fullCommand(_ tool: CoordinatorChatToolCallItem) -> String {
        let command = CoordinatorChatToolInput.string(CoordinatorChatToolInput.fields(tool.input), "command")
        return command ?? CoordinatorChatToolHeading(tool).title
    }

    private static func firstLine(of text: String) -> String {
        text.split(whereSeparator: \.isNewline).first.map(String.init) ?? text
    }

    /// The one line that identifies a call: its command, or else its title.
    private static func callName(_ tool: CoordinatorChatToolCallItem) -> String {
        firstLine(of: fullCommand(tool))
    }

    /// The title without its leading verb, for a call whose input was cut off
    /// or never sent: "Write src/clock.rs" names `src/clock.rs`.
    private static func titleSubject(_ tool: CoordinatorChatToolCallItem) -> String {
        let title = CoordinatorChatToolHeading(tool).title
        guard let space = title.firstIndex(of: " ") else { return title }
        let rest = title[space...].trimmingCharacters(in: CharacterSet(charactersIn: " `"))
        return rest.isEmpty ? title : rest
    }

    /// The engine reports a diff it cannot show as `[diff] <path>`.
    private static func diffPath(_ output: String?) -> String? {
        guard let output, let marker = output.range(of: "[diff] ") else { return nil }
        let path = output[marker.upperBound...].prefix { !$0.isNewline }
        return path.isEmpty ? nil : String(path)
    }

    private static func truncated(_ text: String, to length: Int) -> String {
        text.count <= length ? text : text.prefix(length - 1) + "…"
    }
}

/// A call's input is compact JSON, or an arbitrary prefix of it when the engine
/// bounded it. Parsed once per distinct input, since a long run is summarised
/// again on every call that joins it.
enum CoordinatorChatToolInput {
    private final class Fields {
        let values: [String: Any]
        init(_ values: [String: Any]) { self.values = values }
    }

    private nonisolated(unsafe) static let cache: NSCache<NSString, Fields> = {
        let cache = NSCache<NSString, Fields>()
        cache.countLimit = 4000
        return cache
    }()

    static func fields(_ input: String?) -> [String: Any] {
        guard let input, !input.isEmpty else { return [:] }
        if let cached = cache.object(forKey: input as NSString) { return cached.values }
        let parsed = input.data(using: .utf8)
            .flatMap { try? JSONSerialization.jsonObject(with: $0) as? [String: Any] } ?? [:]
        cache.setObject(Fields(parsed), forKey: input as NSString)
        return parsed
    }

    static func string(_ fields: [String: Any], _ keys: String...) -> String? {
        for key in keys {
            if let value = fields[key] as? String, !value.isEmpty { return value }
            if let words = fields[key] as? [String], !words.isEmpty { return words.joined(separator: " ") }
        }
        return nil
    }
}
