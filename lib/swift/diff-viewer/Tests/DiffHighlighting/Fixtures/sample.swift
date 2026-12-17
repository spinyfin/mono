import Foundation

// Immutable snapshot representing one rendered diff file.
public struct RenderedFile: Sendable, Equatable {
    public let path: String
    public let lineCount: Int
    public let isBinary: Bool

    public init(path: String, lineCount: Int, isBinary: Bool = false) {
        self.path = path
        self.lineCount = lineCount
        self.isBinary = isBinary
    }
}

/*
 Block comment spanning multiple lines.
 /* Nested Swift block comment with code-like text:
    let unused = 42
    func ignored() -> Bool { return true }
 */
 End of outer block comment.
 */

public actor DiffMetrics {
    private var totalFiles: Int = 0
    private var totalLines: Int = 0

    public init() {}

    public func record(_ file: RenderedFile) {
        guard !file.isBinary else { return }
        totalFiles += 1
        totalLines += file.lineCount
    }

    public func averageLines() -> Double {
        guard totalFiles > 0 else { return 0.0 }
        return Double(totalLines) / Double(totalFiles)
    }

    public func description() -> String {
        let prefix = "metrics"
        return "\(prefix): \(totalFiles) files, \(totalLines) lines"
    }
}

public func samplePatchHeader() -> String {
    let template = """
        diff --git a/Sources/App.swift b/Sources/App.swift
        --- a/Sources/App.swift
        +++ b/Sources/App.swift
        @@ -1,3 +1,3 @@
        let value = 42
        """
    return template
}

public func rawMultilineFixture() -> String {
    let snippet = #"""
        First line of an extended Swift multiline string
        Second line with "quotes" and func fake() {}
        Third line before closing delimiter
        """#
    return snippet
}

public func clampHeight(_ proposed: Int, minimum: Int, maximum: Int) -> Int {
    if proposed < minimum {
        return minimum
    }
    if proposed > maximum {
        return maximum
    }
    return proposed
}
