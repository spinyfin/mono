import DiffModel
import XCTest

final class SyntaxContextTests: XCTestCase {
    func testLongFunctionKeepsOpeningAndSmallStatement() {
        let context = SyntaxContext(nodes: [
            SyntaxContextNode(lines: 2..<100, opening: 2..<5, declaration: true),
            SyntaxContextNode(lines: 40..<46, opening: 40..<41, declaration: false),
        ])
        XCTAssertEqual(context.ranges(changed: [42..<43], lineBudget: 12), [2..<5, 40..<46])
    }

    func testLongPieceKeepsItsOpeningWithoutRevealingTheMiddle() {
        let context = SyntaxContext(nodes: [
            SyntaxContextNode(lines: 1..<100, opening: 1..<2, declaration: true),
            SyntaxContextNode(lines: 30..<80, opening: 30..<33, declaration: false),
        ])
        XCTAssertEqual(context.ranges(changed: [60..<61], lineBudget: 12), [1..<2, 30..<33])
    }

    func testShortFunctionAndTouchingWindowsMerge() {
        let context = SyntaxContext(nodes: [
            SyntaxContextNode(lines: 1..<10, opening: 1..<2, declaration: true),
            SyntaxContextNode(lines: 4..<6, opening: 4..<5, declaration: false),
            SyntaxContextNode(lines: 10..<15, opening: 10..<11, declaration: false),
        ])
        XCTAssertEqual(context.ranges(changed: [4..<5, 12..<13], lineBudget: 12), [1..<15])
    }

    func testParseErrorOnlyRejectsTheAffectedChange() {
        let context = SyntaxContext(nodes: [
            SyntaxContextNode(lines: 1..<10, opening: 1..<2, declaration: true),
            SyntaxContextNode(lines: 20..<30, opening: 20..<21, declaration: true),
        ], errors: [4..<5])
        XCTAssertEqual(context.ranges(changed: [4..<5, 24..<25], lineBudget: 12), [20..<30])
        XCTAssertEqual(context.ranges(changed: [40..<41], lineBudget: 12), [])
    }
}
