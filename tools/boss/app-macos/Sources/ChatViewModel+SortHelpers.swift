import Foundation

func projectSort(_ lhs: WorkProject, _ rhs: WorkProject) -> Bool {
    if lhs.createdAt == rhs.createdAt {
        return lhs.name.localizedCaseInsensitiveCompare(rhs.name) == .orderedAscending
    }
    return lhs.createdAt < rhs.createdAt
}

func taskSort(_ lhs: WorkTask, _ rhs: WorkTask) -> Bool {
    switch (lhs.ordinal, rhs.ordinal) {
    case let (left?, right?) where left != right:
        return left < right
    default:
        if lhs.createdAt != rhs.createdAt {
            return lhs.createdAt < rhs.createdAt
        }
        let nameOrder = lhs.name.localizedCaseInsensitiveCompare(rhs.name)
        if nameOrder != .orderedSame {
            return nameOrder == .orderedAscending
        }
        return lhs.id < rhs.id
    }
}

/// Ordering for the Review column: newest by creation time at the top.
/// `createdAt` is an RFC 3339 string, which sorts lexicographically in
/// chronological order, so a descending string compare yields newest-first.
/// Name then id break ties so the order is fully deterministic when two
/// cards share a `createdAt`. See boss issue #1250.
func reviewBoardSort(_ lhs: WorkTask, _ rhs: WorkTask) -> Bool {
    if lhs.createdAt != rhs.createdAt {
        return lhs.createdAt > rhs.createdAt
    }
    let nameOrder = lhs.name.localizedCaseInsensitiveCompare(rhs.name)
    if nameOrder != .orderedSame {
        return nameOrder == .orderedAscending
    }
    return lhs.id < rhs.id
}

func boardTaskSort(_ lhs: WorkTask, _ rhs: WorkTask) -> Bool {
    if lhs.status != rhs.status {
        if lhs.status == "blocked" {
            return true
        }
        if rhs.status == "blocked" {
            return false
        }
    }
    return taskSort(lhs, rhs)
}

/// Ordering for Needs Attention (Review ▸ Needs Attention and
/// Navigator ▸ Needs attention): open questions first in their existing order
/// (`askedAt` ascending; missing or unparseable timestamps last, ties by id),
/// then actionable human-driven tasks (descending priority matching engine
/// `navigator_projection::priority_rank`, then oldest `createdAt` first, ties
/// by id).
func needsAttentionDateSort(lhsAsked: Date?, lhsID: String, rhsAsked: Date?, rhsID: String) -> Bool {
    switch (lhsAsked, rhsAsked) {
    case let (l?, r?) where l != r: return l < r
    case (.some, .none): return true
    case (.none, .some): return false
    default: return lhsID < rhsID
    }
}

private func needsAttentionRank(for task: WorkTask) -> Int {
    (task.humanDriven && task.operatorQuestion == nil) ? 1 : 0
}

private func humanTaskPriorityRank(_ priority: String) -> Int {
    switch priority {
    case "critical": return 3
    case "high": return 2
    case "low": return 0
    default: return 1
    }
}

func needsAttentionSort(_ lhs: WorkTask, _ rhs: WorkTask) -> Bool {
    let lhsRank = needsAttentionRank(for: lhs)
    let rhsRank = needsAttentionRank(for: rhs)
    if lhsRank != rhsRank { return lhsRank < rhsRank }
    if lhsRank == 0 {
        return needsAttentionDateSort(
            lhsAsked: lhs.operatorQuestion.flatMap { AutomationTime.parse($0.askedAt) },
            lhsID: lhs.id,
            rhsAsked: rhs.operatorQuestion.flatMap { AutomationTime.parse($0.askedAt) },
            rhsID: rhs.id
        )
    }
    let lhsPriority = humanTaskPriorityRank(lhs.priority)
    let rhsPriority = humanTaskPriorityRank(rhs.priority)
    if lhsPriority != rhsPriority { return lhsPriority > rhsPriority }
    return needsAttentionDateSort(
        lhsAsked: AutomationTime.parse(lhs.createdAt),
        lhsID: lhs.id,
        rhsAsked: AutomationTime.parse(rhs.createdAt),
        rhsID: rhs.id
    )
}

/// Shared ordering for completed Done buckets and Navigator ▸ Landed: newest
/// completion/update timestamp first, ties by id.
func doneDateSort(lhsDate: Date, lhsID: String, rhsDate: Date, rhsID: String) -> Bool {
    lhsDate == rhsDate ? lhsID < rhsID : lhsDate > rhsDate
}

extension ChatViewModel {
    /// Placement starts from the same column and section builders as the
    /// board. The navigator projection supplies family/detail data plus the
    /// one fact board state cannot see: an owner question on a revision. The
    /// engine's family projection puts such a row in Needs Attention, and the
    /// app consumes that placement only when a question action names a task
    /// whose `operatorQuestion` matches — follow-up groups share the question
    /// action kind and must not move the row. A live/queued/dispatched writer
    /// suppresses the question action there, keeping the family in its
    /// writer-driven section.
    func navigatorSection(for task: WorkTask) -> NavigatorSection {
        let boardSection = task.navigatorSection(
            column: effectiveBoardColumn(for: task),
            doingMembership: doingSectionsByID
        )
        if let root = task.navigator?.root,
           root.knownSection == .needsAttention,
           hasOpenOwnerQuestion(in: root, for: task) || isHumanTaskAction(in: root) {
            return .needsAttention
        }
        return boardSection
    }

    func isHumanTaskAction(in root: NavigatorRoot) -> Bool {
        root.actions.contains { action in
            action.kind == "human_task"
        }
    }

    /// True when a navigator question action is a real owner question: some
    /// loaded family member carries `operatorQuestion`, and its id matches the
    /// action's attention id when one is present. The named task is tried
    /// first; the row itself is always a candidate so a folded revision that
    /// is not in the work tree cannot hide a matching question on the root.
    func hasOpenOwnerQuestion(in root: NavigatorRoot, for task: WorkTask) -> Bool {
        root.actions.contains { action in
            guard action.kind == "question" else { return false }
            var asked: [WorkTask] = [task]
            if let askedID = action.taskId, askedID != task.id, let other = self.task(withID: askedID) {
                asked.append(other)
            }
            return asked.contains { candidate in
                guard let question = candidate.operatorQuestion else { return false }
                if let attentionID = action.attentionId, !attentionID.isEmpty {
                    return question.id == attentionID
                }
                return true
            }
        }
    }

    /// Use the board's section builders as well as its within-section order.
    /// Sort before search filtering so matching rows retain their lane order.
    func sortNavigatorSectionRows(_ rows: [NavigatorRow], for section: NavigatorSection) -> [NavigatorRow] {
        let items = rows.map(\.task)
        let ordered: [WorkTask]
        switch section {
        case .ready:
            ordered = Self.reviewSections(
                items: items.sorted(by: reviewBoardSort), missingSectionIsExpected: missingReviewSectionIsExpected(for:)
            ).flatMap(\.items)
        case .working:
            ordered = Self.doingSections(
                items: items.sorted(by: boardTaskSort),
                membership: doingSectionsByID, dispatch: queuedDispatchByID
            ).flatMap(\.items)
        case .backlog:
            ordered = projectSections(items: items.sorted(by: boardTaskSort), column: .backlog).flatMap(\.items)
        case .needsAttention:
            ordered = items.sorted(by: needsAttentionSort)
        case .merging:
            ordered = Self.mergingSection(items: items)?.items ?? []
        case .landed:
            ordered = Self.doneSections(items: items).flatMap(\.items)
        }
        let byID = Dictionary(uniqueKeysWithValues: rows.map { ($0.id, $0) })
        return ordered.compactMap { byID[$0.id] }
    }
}
