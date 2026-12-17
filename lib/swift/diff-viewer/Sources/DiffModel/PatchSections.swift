/// Locate file boundaries without interpreting ---/+++ content lines as headers.
func patchSectionStarts(_ lines: PatchLines) -> [Int] {
    var starts: [Int] = []
    var oldRemaining = 0
    var newRemaining = 0
    var gitSection = false
    // Set once a hunk is known to be invalid, so its counts can no longer be trusted.
    var broken = false

    func isPlainFileHeader(_ index: Int) -> Bool {
        guard lines.text(index).hasPrefix("--- "), index + 1 < lines.ranges.count,
              lines.text(index + 1).hasPrefix("+++ ") else { return false }
        let exhausted = oldRemaining == 0 && newRemaining == 0
        if exhausted, !broken { return true }
        guard index + 2 < lines.ranges.count, lines.text(index + 2).hasPrefix("@@") else { return false }
        // Inside a valid hunk, "@@" can follow this pair only if the pair is the
        // last deletion and addition. Any other counts mean the hunk was truncated.
        return broken || oldRemaining != 1 || newRemaining != 1
    }

    for index in lines.ranges.indices {
        let text = lines.text(index)
        if text.hasPrefix("diff --git ") {
            starts.append(index)
            gitSection = true
            oldRemaining = 0
            newRemaining = 0
            broken = false
        } else if text.hasPrefix("@@") {
            if let hunk = try? PatchSyntax.hunk(text, file: DiffFileID(oldPath: nil, newPath: nil)) {
                oldRemaining = hunk.oldCount
                newRemaining = hunk.newCount
                broken = false
            } else {
                broken = true
            }
        } else if !gitSection, isPlainFileHeader(index) {
            starts.append(index)
            oldRemaining = 0
            newRemaining = 0
            broken = false
        } else {
            if oldRemaining > 0 || newRemaining > 0,
               !(text.hasPrefix(" ") || text.hasPrefix("+") || text.hasPrefix("-") || text.hasPrefix("\\")) {
                broken = true
            }
            if text.hasPrefix(" ") || text.hasPrefix("-") { oldRemaining = max(0, oldRemaining - 1) }
            if text.hasPrefix(" ") || text.hasPrefix("+") { newRemaining = max(0, newRemaining - 1) }
        }
    }
    if starts.isEmpty, !lines.ranges.isEmpty { starts = [0] }
    if let first = starts.first, first > 0 { starts.insert(0, at: 0) }
    return starts
}
