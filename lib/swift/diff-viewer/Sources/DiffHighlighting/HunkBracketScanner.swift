/// Line-local delimiter scan shared by hunk repair strategies. Callers reject
/// multiline strings and block comments before scanning.
enum HunkBracketScanner {
    struct Balance {
        /// Closing bytes for unmatched openers, in opening order.
        var pendingClosers: [UInt8] = []
        var unmatchedClosers: [UInt8] = []
    }

    static func scan(_ lines: [ArraySlice<UInt8>], language: HighlightLanguage,
                     bracesOnly: Bool = false) -> Balance {
        enum CommentStyle { case slashSlash, hash, none }
        let commentStyle: CommentStyle
        let supportsSingleQuotedStrings: Bool
        switch language {
        case .rust, .swift:
            commentStyle = .slashSlash
            supportsSingleQuotedStrings = false
        case .typeScript, .tsx, .proto:
            commentStyle = .slashSlash
            supportsSingleQuotedStrings = true
        case .python, .starlark:
            commentStyle = .hash
            supportsSingleQuotedStrings = true
        case .yaml, .markdown, .markdownInline:
            return Balance()
        }

        var stack: [UInt8] = []
        var unmatchedClosers: [UInt8] = []
        for line in lines {
            var index = line.startIndex
            let end = line.endIndex
            var inDouble = false
            var inSingle = false
            while index < end {
                let byte = line[index]
                if inDouble {
                    if byte == 0x5C { index = min(index + 2, end); continue }
                    if byte == 0x22 { inDouble = false }
                    index += 1
                    continue
                }
                if inSingle {
                    if byte == 0x5C { index = min(index + 2, end); continue }
                    if byte == 0x27 { inSingle = false }
                    index += 1
                    continue
                }
                if commentStyle == .slashSlash, byte == 0x2F, index + 1 < end, line[index + 1] == 0x2F {
                    break
                }
                if commentStyle == .hash, byte == 0x23 {
                    break
                }
                if byte == 0x22 {
                    inDouble = true
                    index += 1
                    continue
                }
                if byte == 0x27 {
                    if supportsSingleQuotedStrings {
                        inSingle = true
                        index += 1
                        continue
                    }
                    // Rust character literal (e.g. `'{'`, `'\''`): skip without misreading lifetimes like `'a`.
                    if language == .rust {
                        if index + 3 < end, line[index + 1] == 0x5C, line[index + 3] == 0x27 {
                            index += 4
                            continue
                        }
                        if index + 2 < end, line[index + 2] == 0x27 {
                            index += 3
                            continue
                        }
                    }
                }
                if bracesOnly && ![UInt8(0x7B), 0x7D].contains(byte) {
                    index += 1
                    continue
                }
                switch byte {
                case 0x7B: stack.append(0x7D) // { -> }
                case 0x28: stack.append(0x29) // ( -> )
                case 0x5B: stack.append(0x5D) // [ -> ]
                case 0x7D, 0x29, 0x5D:
                    if stack.last == byte {
                        stack.removeLast()
                    } else {
                        unmatchedClosers.append(byte)
                    }
                default:
                    break
                }
                index += 1
            }
        }

        return Balance(pendingClosers: stack, unmatchedClosers: unmatchedClosers)
    }
}
