import Foundation

/// The last reviewed commit and its verdict, as the engine sends them.
struct AIReviewLastReview: Hashable {
    let reviewedSha: String
    var reviewedAt: Int? = nil
    /// Absent when no verdict is recorded.
    var findingCount: Int? = nil
    var completedClean = false

    static func parse(_ value: Any?) -> Self? {
        guard let value = value as? [String: Any],
              let reviewedSha = value["reviewed_sha"] as? String else { return nil }
        return Self(
            reviewedSha: reviewedSha,
            reviewedAt: (value["reviewed_at"] as? NSNumber)?.intValue,
            findingCount: (value["finding_count"] as? NSNumber)?.intValue,
            completedClean: value["completed_clean"] as? Bool ?? false
        )
    }

    /// The hover line. The time stays an instant here because card status is
    /// built ahead of rendering; `FriendlyDateProse.engine` words it relative
    /// to the render time and supplies the exact local time on hover.
    var line: String {
        let sha = reviewedSha.prefix(7)
        guard let findingCount else {
            return "Last reviewed \(sha); review time and verdict unavailable."
        }
        let verdict = if !completedClean {
            "\(findingCount) findings"
        } else if findingCount == 0 {
            "clean"
        } else {
            "\(findingCount) non-blocking finding\(findingCount == 1 ? "" : "s")"
        }
        let time = FriendlyDate.parse(epochSeconds: reviewedAt ?? 0).map { ", \(FriendlyDate.rfc3339($0))" } ?? ""
        return "Last reviewed \(sha)\(time): \(verdict)."
    }
}
