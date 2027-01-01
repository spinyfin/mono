import DiffModel
import Foundation
import SwiftTreeSitter

/// Only this table knows grammar names. Selection works on ordinary line ranges.
private struct ContextKinds {
    let pieces: Set<String>
    let declarations: Set<String>

    init(_ pieces: String, _ declarations: String) {
        self.pieces = Set(pieces.split(separator: " ").map(String.init))
        self.declarations = Set(declarations.split(separator: " ").map(String.init))
    }

    static func forLanguage(_ language: HighlightLanguage) -> Self {
        switch language {
        case .rust:
            Self("let_declaration expression_statement if_expression match_expression match_arm for_expression while_expression loop_expression arguments array_expression struct_expression macro_invocation",
                 "function_item impl_item struct_item enum_item trait_item mod_item")
        case .swift:
            Self("property_declaration assignment if_statement guard_statement switch_statement switch_entry for_statement while_statement repeat_while_statement do_statement call_expression array_literal dictionary_literal",
                 "function_declaration class_declaration protocol_declaration init_declaration")
        case .python, .starlark:
            Self("expression_statement assignment if_statement elif_clause for_statement while_statement with_statement try_statement return_statement call list dictionary tuple argument_list",
                 "function_definition class_definition decorated_definition")
        case .typeScript, .tsx:
            Self("expression_statement lexical_declaration return_statement if_statement switch_case for_statement for_in_statement while_statement try_statement arguments array object jsx_element",
                 "function_declaration method_definition class_declaration interface_declaration type_alias_declaration enum_declaration arrow_function")
        case .yaml:
            Self("block_mapping_pair block_sequence_item flow_mapping flow_sequence", "block_mapping block_sequence")
        case .markdown:
            Self("paragraph list_item fenced_code_block", "section")
        case .markdownInline:
            Self("inline", "")
        case .proto:
            Self("field enum_field option map_field rpc", "message enum service oneof")
        }
    }
}

enum SyntaxContextParser {
    static func extract(root: Node, text: String, language: HighlightLanguage) throws -> SyntaxContext {
        let kinds = ContextKinds.forLanguage(language)
        let units = Array(text.utf16)
        var starts = [0]
        for (index, unit) in units.enumerated() where unit == 10 { starts.append(index + 1) }
        func line(_ offset: Int) -> Int {
            var low = 0
            var high = starts.count
            while low < high {
                let mid = (low + high) / 2
                if starts[mid] <= offset { low = mid + 1 } else { high = mid }
            }
            return max(1, low)
        }
        func lines(_ node: Node) -> Range<Int> {
            line(node.range.location)..<(line(max(node.range.location, NSMaxRange(node.range) - 1)) + 1)
        }
        var nodes: [SyntaxContextNode] = []
        var errors: [Range<Int>] = []
        // Iterative traversal also bounds stack use on deeply nested files.
        var pending: [(Node, Int?)] = [(root, nil)]
        while let (node, prefix) = pending.popLast() {
            try Task.checkCancellation()
            let kind = node.nodeType ?? ""
            let range = lines(node)
            if kind == "ERROR" || node.isMissing {
                errors.append(range)
                continue
            }
            let children = (0..<node.childCount).compactMap { node.child(at: $0) }
            if kinds.pieces.contains(kind) || kinds.declarations.contains(kind) {
                let start = prefix ?? range.lowerBound
                let body = children.first {
                    ["block", "function_body", "class_body", "statements", "declaration_list", "match_block"].contains($0.nodeType ?? "")
                }
                let openingEnd = body.map { line($0.range.location) + 1 } ?? (range.lowerBound + 3)
                let nameEnd = node.child(byFieldName: "name").map { lines($0).upperBound } ?? range.lowerBound + 1
                let cappedEnd = min(openingEnd, range.lowerBound + 3)
                // Swift uses one kind for stored and computed properties.
                let computed = kind == "property_declaration"
                    && children.contains { $0.nodeType == "computed_property" }
                nodes.append(SyntaxContextNode(lines: start..<range.upperBound,
                                               opening: start..<min(range.upperBound, max(cappedEnd, nameEnd)),
                                               declaration: computed || kinds.declarations.contains(kind),
                                               codeStart: range.lowerBound))
            }
            var leading = prefix
            var previousEnd: Int?
            var codeEnd: Int?
            for child in children {
                let childKind = child.nodeType ?? ""
                let childLines = lines(child)
                let attachment = childKind.contains("comment") || childKind.contains("attribute")
                    || childKind == "decorator"
                if let end = previousEnd, childLines.lowerBound > end + 1 { leading = nil }
                pending.append((child, leading))
                if attachment {
                    // A comment after code on the same line describes that code,
                    // not the sibling that follows.
                    let trailing = childKind.contains("comment") && childLines.lowerBound == codeEnd
                    if leading == nil, !trailing { leading = childLines.lowerBound }
                } else {
                    leading = nil
                    codeEnd = childLines.upperBound - 1
                }
                previousEnd = childLines.upperBound - 1
            }
        }
        return SyntaxContext(nodes: nodes, errors: SyntaxContext.merge(errors))
    }
}
