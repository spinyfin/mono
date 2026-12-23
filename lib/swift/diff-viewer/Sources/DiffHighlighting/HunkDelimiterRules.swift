import Foundation

/// Per-language multi-line delimiter checks for hunk-only syntax highlighting.
///
/// Any hunk containing a construct that can open or close a multi-line string,
/// comment, fence, or block scalar is left plain so a parser cannot invert
/// colouring when a hunk begins mid-construct.
enum HunkDelimiterRules {
    static func shouldLeaveHunkPlain(_ lines: [ArraySlice<UInt8>], language: HighlightLanguage) -> Bool {
        for line in lines where lineHasUnsafeDelimiter(line, language: language) {
            return true
        }
        return false
    }

    static func lineHasUnsafeDelimiter(_ line: ArraySlice<UInt8>, language: HighlightLanguage) -> Bool {
        switch language {
        case .rust:
            return containsASCII(line, "/*")
                || containsASCII(line, "*/")
                || rustLineHasRawStringOrUnbalancedQuote(line)
        case .swift:
            return containsASCII(line, "/*")
                || containsASCII(line, "*/")
                || containsASCII(line, "\"\"\"")
        case .proto:
            return containsASCII(line, "/*")
                || containsASCII(line, "*/")
        case .typeScript, .tsx:
            return containsASCII(line, "/*")
                || containsASCII(line, "*/")
                || line.contains(0x60) // `
        case .python, .starlark:
            return containsASCII(line, "\"\"\"")
                || containsASCII(line, "'''")
        case .markdown, .markdownInline:
            return containsASCII(line, "```")
                || containsASCII(line, "~~~")
                || containsASCII(line, "<!--")
                || containsASCII(line, "-->")
        case .yaml:
            return yamlLineHasBlockScalarOrUnbalancedQuote(line)
        }
    }

    private static func containsASCII(_ line: ArraySlice<UInt8>, _ needle: StaticString) -> Bool {
        let count = needle.utf8CodeUnitCount
        guard count > 0, line.count >= count else { return false }
        return needle.withUTF8Buffer { pattern in
            let first = pattern[0]
            let lastStart = line.endIndex - count
            var index = line.startIndex
            while index <= lastStart {
                if line[index] == first {
                    var matched = true
                    for offset in 1..<count where line[index + offset] != pattern[offset] {
                        matched = false
                        break
                    }
                    if matched { return true }
                }
                index += 1
            }
            return false
        }
    }

    /// Detects Rust raw-string openers (`r"`, `r#"`, `br#"`, `cr#"`),
    /// raw-string closers (`"#` closing a string), and any unbalanced `"`.
    private static func rustLineHasRawStringOrUnbalancedQuote(_ line: ArraySlice<UInt8>) -> Bool {
        let start = line.startIndex
        let end = line.endIndex
        var inString = false
        var index = start

        while index < end {
            let byte = line[index]
            if inString {
                if byte == 0x5C { // \
                    index = min(index + 2, end)
                    continue
                }
                if byte == 0x22 { // "
                    // In valid Rust, a closing quote is never immediately followed by `#`
                    // unless it terminates a raw string literal.
                    if index + 1 < end, line[index + 1] == 0x23 {
                        return true
                    }
                    inString = false
                }
                index += 1
                continue
            }

            // Skip char literals containing a quote: `'"'` or `'\"'`.
            if byte == 0x27 { // '
                if index + 2 < end, line[index + 1] == 0x22, line[index + 2] == 0x27 {
                    index += 3
                    continue
                }
                if index + 3 < end, line[index + 1] == 0x5C, line[index + 2] == 0x22, line[index + 3] == 0x27 {
                    index += 4
                    continue
                }
            }

            // Check raw-string openers: `(b|c)?r#*"` at a non-identifier boundary.
            if isRustRawStringOpener(line, at: index, start: start, end: end) {
                return true
            }

            if byte == 0x22 { // "
                inString = true
            }
            index += 1
        }

        return inString
    }

    private static func isRustRawStringOpener(_ line: ArraySlice<UInt8>, at index: Int, start: Int, end: Int) -> Bool {
        if index > start {
            let prev = line[index - 1]
            if isASCIIIdentifier(prev) || prev == 0x27 { // identifier char or '
                return false
            }
        }
        var cursor = index
        let byte = line[cursor]
        if byte == 0x62 || byte == 0x63 { // b or c
            cursor += 1
            guard cursor < end, line[cursor] == 0x72 else { return false } // r
            cursor += 1
        } else if byte == 0x72 { // r
            cursor += 1
        } else {
            return false
        }
        while cursor < end, line[cursor] == 0x23 { // #
            cursor += 1
        }
        return cursor < end && line[cursor] == 0x22 // "
    }

    /// Detects YAML block scalar headers (`|` or `>` with optional chomping/indent
    /// indicators) and unbalanced double-quoted scalars on a single line.
    private static func yamlLineHasBlockScalarOrUnbalancedQuote(_ line: ArraySlice<UInt8>) -> Bool {
        let start = line.startIndex
        let end = line.endIndex
        var inDouble = false
        var inSingle = false
        var codeEnd = end
        var index = start

        while index < end {
            let byte = line[index]
            if inDouble {
                if byte == 0x5C { // \
                    index = min(index + 2, end)
                    continue
                }
                if byte == 0x22 {
                    inDouble = false
                }
                index += 1
                continue
            }
            if inSingle {
                if byte == 0x27 {
                    if index + 1 < end, line[index + 1] == 0x27 {
                        index += 2
                        continue
                    }
                    inSingle = false
                }
                index += 1
                continue
            }
            if byte == 0x23, index == start || isYAMLWhitespace(line[index - 1]) {
                codeEnd = index
                break
            }
            if byte == 0x22 {
                inDouble = true
            } else if byte == 0x27, index == start || isYAMLQuotePrefix(line[index - 1]) {
                inSingle = true
            }
            index += 1
        }

        if inDouble || inSingle {
            return true
        }

        // Trim trailing whitespace from the non-comment prefix.
        var trimmedEnd = codeEnd
        while trimmedEnd > start, isYAMLWhitespace(line[trimmedEnd - 1]) {
            trimmedEnd -= 1
        }
        guard trimmedEnd > start else { return false }

        // Check for a trailing block scalar indicator: `|` or `>` followed by optional
        // chomp (`+`/`-`) and/or single-digit indentation (`1`..`9`), preceded by start
        // of line or YAML whitespace.
        var scan = trimmedEnd - 1
        var sawChomp = false
        var sawDigit = false
        while scan > start {
            let byte = line[scan]
            if !sawChomp, byte == 0x2B || byte == 0x2D { // + or -
                sawChomp = true
                scan -= 1
            } else if !sawDigit, byte >= 0x31 && byte <= 0x39 { // 1..9
                sawDigit = true
                scan -= 1
            } else {
                break
            }
        }
        let indicator = line[scan]
        guard indicator == 0x7C || indicator == 0x3E else { return false } // | or >
        return scan == start || isYAMLWhitespace(line[scan - 1])
    }

    private static func isASCIIIdentifier(_ byte: UInt8) -> Bool {
        (byte >= 0x41 && byte <= 0x5A)
            || (byte >= 0x61 && byte <= 0x7A)
            || (byte >= 0x30 && byte <= 0x39)
            || byte == 0x5F
    }

    private static func isYAMLWhitespace(_ byte: UInt8) -> Bool {
        byte == 0x20 || byte == 0x09 || byte == 0x0D
    }

    private static func isYAMLQuotePrefix(_ byte: UInt8) -> Bool {
        isYAMLWhitespace(byte) || byte == 0x3A || byte == 0x2C || byte == 0x5B || byte == 0x7B
    }
}
