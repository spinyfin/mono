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
            Self("expression_statement lexical_declaration return_statement if_statement switch_case for_statement for_in_statement while_statement try_statement arguments array object jsx_element arrow_function",
                 "function_declaration method_definition class_declaration interface_declaration type_alias_declaration enum_declaration")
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

/// What the walk needs to know about a grammar symbol, looked up once per symbol.
private struct NodeKind {
    let isError: Bool
    let isPiece: Bool
    let isDeclaration: Bool
    let isArrowFunction: Bool
    /// Gives an arrow function that is its child a name.
    let namesArrowFunction: Bool
    let isBody: Bool
    let isComment: Bool
    /// A comment or attribute, which belongs to the code after it.
    let isAttachment: Bool
    /// Swift uses one kind for stored and computed properties.
    let isProperty: Bool
    let isComputedProperty: Bool

    init(_ kind: String, _ kinds: ContextKinds) {
        isError = kind == "ERROR"
        isDeclaration = kinds.declarations.contains(kind)
        isPiece = isDeclaration || kinds.pieces.contains(kind)
        isArrowFunction = kind == "arrow_function"
        namesArrowFunction = ["variable_declarator", "public_field_definition", "pair"].contains(kind)
        isBody = ["block", "function_body", "class_body", "statements", "declaration_list", "match_block"].contains(kind)
        isComment = kind.contains("comment")
        isAttachment = isComment || kind.contains("attribute") || kind == "decorator"
        isProperty = kind == "property_declaration"
        isComputedProperty = kind == "computed_property"
    }
}

enum SyntaxContextParser {
    /// What the walk carries between the children of one node.
    private struct Siblings {
        let namesArrowFunction: Bool
        /// A named declaration encloses this node's parent.
        let enclosingNamedDeclaration: Bool
        /// The first line of the comments waiting for their code. The first
        /// child starts with whatever was waiting for its parent.
        var leading: Int?
        var previousEnd: Int?
        var codeEnd: Int?
    }

    static func extract(root: Node, text: String, language: HighlightLanguage) throws -> SyntaxContext {
        let contextKinds = ContextKinds.forLanguage(language)
        var kindsBySymbol: [Int: NodeKind] = [:]
        func lookup(_ node: Node) -> NodeKind {
            let symbol = node.symbol
            if let known = kindsBySymbol[symbol] { return known }
            let found = NodeKind(node.nodeType ?? "", contextKinds)
            kindsBySymbol[symbol] = found
            return found
        }
        // The parser counts rows as it reads, so no line table is needed.
        func lines(_ node: Node) -> Range<Int> {
            let points = node.pointRange
            let first = Int(points.lowerBound.row) + 1
            var last = Int(points.upperBound.row) + 1
            // A node ending in a newline ends on the line before.
            if points.upperBound.column == 0, last > first { last -= 1 }
            return first..<(last + 1)
        }
        var nodes: [SyntaxContextNode] = []
        var errors: [Range<Int>] = []
        // One cursor, and an explicit stack so deeply nested files cannot overflow.
        let cursor = root.treeCursor

        /// Records the cursor's node, says whether to walk its children, and
        /// whether it is a declaration for the code around it.
        func visit(_ node: Node, _ kind: NodeKind, _ range: Range<Int>, prefix: Int?, named: Bool,
                   enclosedByNamedDeclaration: Bool) -> (descend: Bool, declaration: Bool) {
            if kind.isError || node.isMissing {
                errors.append(range)
                return (false, false)
            }
            // Most tokens are leaves and nothing more.
            let hasChildren = node.childCount > 0
            guard kind.isPiece else { return (hasChildren, false) }
            var bodyStart: Int?
            var computed = false
            if hasChildren, cursor.goToFirstChild() {
                repeat {
                    guard let child = cursor.currentNode else { continue }
                    let childKind = lookup(child)
                    if childKind.isBody, bodyStart == nil { bodyStart = lines(child).lowerBound }
                    if childKind.isComputedProperty { computed = true }
                } while cursor.gotoNextSibling()
                _ = cursor.gotoParent()
            }
            let start = prefix ?? range.lowerBound
            let openingEnd = bodyStart.map { $0 + 1 } ?? (range.lowerBound + 3)
            let nameEnd = node.child(byFieldName: "name").map { lines($0).upperBound } ?? range.lowerBound + 1
            let cappedEnd = min(openingEnd, range.lowerBound + 3)
            // An arrow with no name of its own still identifies its line when
            // nothing named around it does, as in a wrapped component or a
            // test callback.
            let declaration = kind.isDeclaration || (kind.isProperty && computed)
                || (kind.isArrowFunction && (named || !enclosedByNamedDeclaration))
            nodes.append(SyntaxContextNode(
                lines: start..<range.upperBound,
                opening: start..<min(range.upperBound, max(cappedEnd, nameEnd)),
                declaration: declaration,
                codeStart: range.lowerBound))
            return (hasChildren, declaration)
        }

        let rootKind = lookup(root)
        var stack: [Siblings] = []
        let rootVisit = visit(root, rootKind, lines(root), prefix: nil, named: false,
                              enclosedByNamedDeclaration: false)
        if rootVisit.descend, cursor.goToFirstChild() {
            stack.append(Siblings(
                namesArrowFunction: rootKind.namesArrowFunction,
                enclosingNamedDeclaration: rootKind.isDeclaration
                    || (rootKind.isProperty && rootVisit.declaration)))
        }
        while !stack.isEmpty {
            try Task.checkCancellation()
            guard let node = cursor.currentNode else { break }
            let nodeKind = lookup(node)
            let range = lines(node)
            let depth = stack.count - 1
            if let end = stack[depth].previousEnd, range.lowerBound > end + 1 { stack[depth].leading = nil }
            let prefix = stack[depth].leading
            let named = stack[depth].namesArrowFunction
            let enclosingNamedDeclaration = stack[depth].enclosingNamedDeclaration
            if nodeKind.isAttachment {
                // A comment after code on the same line describes that code,
                // not the sibling that follows.
                let trailing = nodeKind.isComment && range.lowerBound == stack[depth].codeEnd
                if prefix == nil, !trailing { stack[depth].leading = range.lowerBound }
            } else {
                stack[depth].leading = nil
                stack[depth].codeEnd = range.upperBound - 1
            }
            stack[depth].previousEnd = range.upperBound - 1
            let result = visit(node, nodeKind, range, prefix: prefix, named: named,
                               enclosedByNamedDeclaration: enclosingNamedDeclaration)
            if result.descend, cursor.goToFirstChild() {
                // Only a declaration with a name hides an anonymous arrow's
                // own opening. Another anonymous arrow is still a useful,
                // more specific context for the code inside it.
                let namesChildren = enclosingNamedDeclaration || nodeKind.isDeclaration
                    || (nodeKind.isProperty && result.declaration) || (nodeKind.isArrowFunction && named)
                stack.append(Siblings(
                    namesArrowFunction: nodeKind.namesArrowFunction,
                    enclosingNamedDeclaration: namesChildren,
                    leading: prefix))
                continue
            }
            while !stack.isEmpty, !cursor.gotoNextSibling() {
                _ = cursor.gotoParent()
                stack.removeLast()
            }
        }
        return SyntaxContext(nodes: nodes, errors: SyntaxContext.merge(errors))
    }
}
