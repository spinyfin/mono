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

/// Shared ordering for Needs Attention (Doing ▸ Needs Attention and
/// Navigator ▸ Needs attention): oldest question first (`askedAt` ascending;
/// missing or unparseable timestamps last, ties by id).
func needsAttentionDateSort(lhsAsked: Date?, lhsID: String, rhsAsked: Date?, rhsID: String) -> Bool {
    switch (lhsAsked, rhsAsked) {
    case let (l?, r?) where l != r: return l < r
    case (.some, .none): return true
    case (.none, .some): return false
    default: return lhsID < rhsID
    }
}

func needsAttentionSort(_ lhs: WorkTask, _ rhs: WorkTask) -> Bool {
    needsAttentionDateSort(
        lhsAsked: lhs.operatorQuestion.flatMap { AutomationTime.parse($0.askedAt) },
        lhsID: lhs.id,
        rhsAsked: rhs.operatorQuestion.flatMap { AutomationTime.parse($0.askedAt) },
        rhsID: rhs.id
    )
}

/// Shared ordering for completed Done buckets and Navigator ▸ Landed: newest
/// completion/update timestamp first, ties by id.
func doneDateSort(lhsDate: Date, lhsID: String, rhsDate: Date, rhsID: String) -> Bool {
    lhsDate == rhsDate ? lhsID < rhsID : lhsDate > rhsDate
}

/// Orders a Navigator section using the exact same comparator as its
/// corresponding Kanban lane so the two views cannot drift.
func sortNavigatorSectionRows(_ rows: [NavigatorRow], for section: NavigatorSection) -> [NavigatorRow] {
    switch section {
    case .ready:
        return rows.sorted { reviewBoardSort($0.task, $1.task) }
    case .working, .backlog:
        return rows.sorted { boardTaskSort($0.task, $1.task) }
    case .needsAttention:
        let askedDates = Dictionary(uniqueKeysWithValues: rows.map {
            ($0.id, $0.task.operatorQuestion.flatMap { AutomationTime.parse($0.askedAt) })
        })
        return rows.sorted {
            needsAttentionDateSort(
                lhsAsked: askedDates[$0.id] ?? nil, lhsID: $0.id,
                rhsAsked: askedDates[$1.id] ?? nil, rhsID: $1.id
            )
        }
    case .landed:
        let doneDates = Dictionary(uniqueKeysWithValues: rows.map {
            ($0.id, WorkDoneSectionCache.parseDate($0.task.completedAt ?? $0.task.updatedAt) ?? .distantPast)
        })
        return rows.sorted {
            doneDateSort(
                lhsDate: doneDates[$0.id] ?? .distantPast, lhsID: $0.id,
                rhsDate: doneDates[$1.id] ?? .distantPast, rhsID: $1.id
            )
        }
    }
}
