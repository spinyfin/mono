import Foundation

enum PatchApplier {
    static func apply(file: DiffFile, documentBytes: [UInt8], base: Data) -> DiffBaseApplicationResult {
        if file.error != nil { return .rejected(reason: "Patch has parse errors") }
        if file.isBinary { return .rejected(reason: "File is binary") }
        if file.unavailable != nil { return .rejected(reason: "File has no patch") }

        let baseBytes = Array(base)
        guard isUTF8Text(baseBytes) else {
            return .rejected(reason: "Base file is not UTF-8 text")
        }
        let baseLines = splitFileLines(baseBytes, in: 0..<baseBytes.count)

        let exact = applyOnce(file: file, documentBytes: documentBytes, baseBytes: baseBytes,
                              baseLines: baseLines, stripBaseCR: false)
        if case .applied = exact { return exact }

        if hasCRLFTransport(rawRange: file.rawByteRange, in: documentBytes),
           isAllCRLF(baseBytes: baseBytes, baseLines: baseLines) {
            let crlf = applyOnce(file: file, documentBytes: documentBytes, baseBytes: baseBytes,
                                 baseLines: baseLines, stripBaseCR: true)
            if case .applied = crlf { return crlf }
        }
        return exact
    }

    static func isCompleteAddedPatch(
        status: DiffFileStatus,
        isBinary: Bool,
        error: String?,
        unavailable: DiffUnavailable?,
        hunks: [DiffHunk]
    ) -> Bool {
        guard error == nil, !isBinary, unavailable == nil, status == .added else { return false }
        if hunks.isEmpty { return true }
        guard hunks.count == 1 else { return false }
        let hunk = hunks[0]
        return hunk.id.oldStart == 0 && hunk.id.oldCount == 0
            && hunk.id.newStart == 1 && hunk.id.newCount == hunk.lines.count
            && hunk.lines.allSatisfy { $0.kind == .addition }
    }

    static func isCompleteDeletedPatch(
        status: DiffFileStatus,
        isBinary: Bool,
        error: String?,
        unavailable: DiffUnavailable?,
        hunks: [DiffHunk]
    ) -> Bool {
        guard error == nil, !isBinary, unavailable == nil, status == .deleted else { return false }
        if hunks.isEmpty { return true }
        guard hunks.count == 1 else { return false }
        let hunk = hunks[0]
        return hunk.id.oldStart == 1 && hunk.id.oldCount == hunk.lines.count
            && hunk.id.newStart == 0 && hunk.id.newCount == 0
            && hunk.lines.allSatisfy { $0.kind == .deletion }
    }

    static func assembleFromPatchLines(file: DiffFile, documentBytes: [UInt8]) -> Data? {
        if file.hunks.isEmpty { return Data() }
        guard file.hunks.count == 1 else { return nil }
        var result: [UInt8] = []
        for line in file.hunks[0].lines {
            guard line.byteRange.lowerBound >= 0, line.byteRange.upperBound <= documentBytes.count else {
                return nil
            }
            result.append(contentsOf: documentBytes[line.byteRange])
            if !line.hasNoFinalNewline { result.append(10) }
        }
        return Data(result)
    }

    private static func hasCRLFTransport(rawRange: Range<Int>, in bytes: [UInt8]) -> Bool {
        guard rawRange.lowerBound >= 0, rawRange.upperBound <= bytes.count, !rawRange.isEmpty else {
            return false
        }
        for index in rawRange where bytes[index] == 10 {
            return index > rawRange.lowerBound && bytes[index - 1] == 13
        }
        return false
    }

    private static func isAllCRLF(baseBytes: [UInt8], baseLines: [FileLine]) -> Bool {
        var sawTerminated = false
        for line in baseLines where !line.hasNoFinalNewline {
            sawTerminated = true
            guard !line.contentRange.isEmpty, baseBytes[line.contentRange.upperBound - 1] == 13 else {
                return false
            }
        }
        return sawTerminated
    }

    private static func applyOnce(
        file: DiffFile,
        documentBytes: [UInt8],
        baseBytes: [UInt8],
        baseLines: [FileLine],
        stripBaseCR: Bool
    ) -> DiffBaseApplicationResult {
        if file.hunks.isEmpty {
            if file.status == .deleted {
                guard baseLines.isEmpty else {
                    return .rejected(reason: "Base file has lines not deleted by patch")
                }
                return .applied(newContent: file.id.newPath == nil ? nil : Data())
            }
            if file.status == .added {
                guard baseLines.isEmpty else {
                    return .rejected(reason: "Added file cannot have non-empty base")
                }
                return .applied(newContent: Data())
            }
            return .applied(newContent: Data(baseBytes))
        }

        if file.status == .added, !baseLines.isEmpty {
            return .rejected(reason: "Added file cannot have non-empty base")
        }

        var oldCursor = 1
        var newLineCount = 0
        var newEndedWithoutNewline = false
        var newBytes: [UInt8] = []
        newBytes.reserveCapacity(baseBytes.count)

        func copyBaseLines(from start: Int, through end: Int) -> String? {
            guard start <= end else { return nil }
            for lineNumber in start...end {
                if newEndedWithoutNewline {
                    return "Content follows a line without a final newline"
                }
                let line = baseLines[lineNumber - 1]
                newBytes.append(contentsOf: baseBytes[line.fullRange])
                newLineCount += 1
                if line.hasNoFinalNewline { newEndedWithoutNewline = true }
            }
            return nil
        }

        for hunk in file.hunks {
            if hunk.id.oldCount == 0 {
                guard hunk.id.oldStart >= oldCursor - 1, hunk.id.oldStart <= baseLines.count else {
                    return .rejected(reason: "Hunk old start \(hunk.id.oldStart) is out of range for base file")
                }
                if let reason = copyBaseLines(from: oldCursor, through: hunk.id.oldStart) {
                    return .rejected(reason: reason)
                }
                oldCursor = hunk.id.oldStart + 1
            } else {
                guard hunk.id.oldStart >= oldCursor,
                      hunk.id.oldStart + hunk.id.oldCount - 1 <= baseLines.count else {
                    return .rejected(reason: "Hunk old range \(hunk.id.oldStart),\(hunk.id.oldCount) is out of range for base file")
                }
                if let reason = copyBaseLines(from: oldCursor, through: hunk.id.oldStart - 1) {
                    return .rejected(reason: reason)
                }
                oldCursor = hunk.id.oldStart
            }

            let expectedNewStart = hunk.id.newCount == 0 ? newLineCount : newLineCount + 1
            guard hunk.id.newStart == expectedNewStart else {
                return .rejected(reason: "Hunk new start \(hunk.id.newStart) does not match derived line \(expectedNewStart)")
            }

            for line in hunk.lines {
                guard line.byteRange.lowerBound >= 0, line.byteRange.upperBound <= documentBytes.count else {
                    return .rejected(reason: "Patch line range is outside document")
                }
                switch line.kind {
                case .context, .deletion:
                    guard let oldNum = line.oldLineNumber, oldNum == oldCursor, oldNum <= baseLines.count else {
                        return .rejected(reason: "Patch old line number does not match base file")
                    }
                    let baseLine = baseLines[oldNum - 1]
                    guard baseLine.hasNoFinalNewline == line.hasNoFinalNewline else {
                        return .rejected(reason: "Base file newline at line \(oldNum) does not match patch")
                    }
                    let baseContent: Range<Int> = if stripBaseCR, !baseLine.hasNoFinalNewline {
                        baseLine.contentRange.lowerBound..<(baseLine.contentRange.upperBound - 1)
                    } else {
                        baseLine.contentRange
                    }
                    guard baseBytes[baseContent].elementsEqual(documentBytes[line.byteRange]) else {
                        return .rejected(reason: "Base file line \(oldNum) does not match patch")
                    }
                    oldCursor += 1
                    if line.kind == .context {
                        guard !newEndedWithoutNewline else {
                            return .rejected(reason: "Content follows a line without a final newline")
                        }
                        newBytes.append(contentsOf: baseBytes[baseLine.fullRange])
                        newLineCount += 1
                        if baseLine.hasNoFinalNewline { newEndedWithoutNewline = true }
                    }
                case .addition:
                    guard !newEndedWithoutNewline else {
                        return .rejected(reason: "Content follows a line without a final newline")
                    }
                    newBytes.append(contentsOf: documentBytes[line.byteRange])
                    if !line.hasNoFinalNewline {
                        if stripBaseCR {
                            newBytes.append(contentsOf: [13, 10])
                        } else {
                            newBytes.append(10)
                        }
                    } else {
                        newEndedWithoutNewline = true
                    }
                    newLineCount += 1
                }
            }
        }

        if let reason = copyBaseLines(from: oldCursor, through: baseLines.count) {
            return .rejected(reason: reason)
        }
        if file.status == .deleted {
            guard newLineCount == 0 else {
                return .rejected(reason: "Base file has lines not deleted by patch")
            }
            return .applied(newContent: file.id.newPath == nil ? nil : Data())
        }
        return .applied(newContent: Data(newBytes))
    }
}
