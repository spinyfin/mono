/// Locate file boundaries without interpreting ---/+++ content lines as headers.
func patchSectionStarts(_ lines: PatchLines) -> [Int] {
    var starts: [Int] = []
    var oldRemaining = 0
    var newRemaining = 0
    var gitSection = false
    for index in lines.ranges.indices {
        let text = lines.text(index)
        if text.hasPrefix("diff --git ") {
            starts.append(index)
            gitSection = true
            oldRemaining = 0
            newRemaining = 0
        } else if text.hasPrefix("@@") {
            if let hunk = try? PatchSyntax.hunk(text, file: DiffFileID(oldPath: nil, newPath: nil)) {
                oldRemaining = hunk.oldCount
                newRemaining = hunk.newCount
            }
        } else if !gitSection, oldRemaining == 0, newRemaining == 0,
                  text.hasPrefix("--- "), index + 1 < lines.ranges.count,
                  lines.text(index + 1).hasPrefix("+++ ") {
            starts.append(index)
        } else {
            if text.hasPrefix(" ") || text.hasPrefix("-") { oldRemaining = max(0, oldRemaining - 1) }
            if text.hasPrefix(" ") || text.hasPrefix("+") { newRemaining = max(0, newRemaining - 1) }
        }
    }
    if starts.isEmpty, !lines.ranges.isEmpty { starts = [0] }
    if let first = starts.first, first > 0 { starts.insert(0, at: 0) }
    return starts
}
