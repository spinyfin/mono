import Foundation

struct PatchFailure: Error {
    let message: String
    init(_ message: String) { self.message = message }
}

/// Git's C-quoted paths encode UTF-8 bytes, including three-digit octal escapes.
enum PatchSyntax {
    static func path(_ value: String, stripPrefix: Bool = false) throws -> String? {
        var result = value
        if value.hasPrefix("\"") {
            let bytes = Array(value.utf8)
            var decoded: [UInt8] = []
            var index = 1
            var closed = false
            while index < bytes.count {
                let byte = bytes[index]
                index += 1
                if byte == 34 {
                    guard index == bytes.count else { throw PatchFailure("Trailing quoted path data") }
                    closed = true
                    break
                }
                if byte != 92 { decoded.append(byte); continue }
                guard index < bytes.count else { throw PatchFailure("Incomplete path escape") }
                let escaped = bytes[index]
                index += 1
                let escapes: [UInt8: UInt8] = [97: 7, 98: 8, 116: 9, 110: 10, 118: 11, 102: 12, 114: 13, 92: 92, 34: 34]
                if let decodedByte = escapes[escaped] {
                    decoded.append(decodedByte)
                } else if (48...51).contains(escaped), index + 1 < bytes.count,
                          (48...55).contains(bytes[index]), (48...55).contains(bytes[index + 1]) {
                    // Widen before combining: intermediate sums exceed UInt8. A first
                    // digit of at most 3 keeps the final value within one byte.
                    let value = Int(escaped - 48) * 64 + Int(bytes[index] - 48) * 8 + Int(bytes[index + 1] - 48)
                    decoded.append(UInt8(value))
                    index += 2
                } else { throw PatchFailure("Invalid path escape") }
            }
            guard closed, let text = String(bytes: decoded, encoding: .utf8) else {
                throw PatchFailure("Invalid quoted UTF-8 path")
            }
            result = text
        }
        if result == "/dev/null" { return nil }
        if stripPrefix, result.hasPrefix("a/") || result.hasPrefix("b/") { result = String(result.dropFirst(2)) }
        guard !result.isEmpty else { throw PatchFailure("Empty file path") }
        return result
    }

    static func gitPaths(_ text: String) throws -> (String?, String?) {
        let value = String(text.dropFirst("diff --git ".count))
        // Unquoted Git paths may contain spaces. The b/ separator disambiguates
        // the ordinary same-path case; ---/+++ or rename headers refine it later.
        if !value.hasPrefix("\""), let separator = value.range(of: " b/") {
            return (try path(String(value[..<separator.lowerBound]), stripPrefix: true),
                    try path("b/" + String(value[separator.upperBound...]), stripPrefix: true))
        }
        var quoted = false
        var escaped = false
        for index in value.indices {
            let char = value[index]
            if escaped { escaped = false; continue }
            if char == "\\", quoted { escaped = true; continue }
            if char == "\"" { quoted.toggle() }
            if char == " ", !quoted {
                return (try path(String(value[..<index]), stripPrefix: true),
                        try path(String(value[value.index(after: index)...]), stripPrefix: true))
            }
        }
        throw PatchFailure("Invalid diff file header")
    }

    static func hunk(_ text: String, file: DiffFileID) throws -> DiffHunkID {
        let fields = text.split(separator: " ", omittingEmptySubsequences: false)
        guard fields.count >= 4, fields[0] == "@@", fields[3] == "@@" else {
            throw PatchFailure("Invalid hunk header")
        }
        func span(_ field: Substring, sign: Character) throws -> (Int, Int) {
            guard field.first == sign else { throw PatchFailure("Invalid hunk range") }
            let parts = field.dropFirst().split(separator: ",", omittingEmptySubsequences: false)
            guard (1...2).contains(parts.count),
                  parts.allSatisfy({ !$0.isEmpty && $0.utf8.allSatisfy { (48...57).contains($0) } }),
                  let start = Int(parts[0]), let count = parts.count == 1 ? 1 : Int(parts[1]),
                  start <= Int.max - count, count == 0 || start > 0 else {
                throw PatchFailure("Invalid or overflowing hunk range")
            }
            return (start, count)
        }
        let old = try span(fields[1], sign: "-")
        let new = try span(fields[2], sign: "+")
        return DiffHunkID(file: file, oldStart: old.0, oldCount: old.1, newStart: new.0, newCount: new.1)
    }
}

