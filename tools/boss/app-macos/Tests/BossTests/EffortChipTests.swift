import XCTest
@testable import Boss

/// Unit tests for effort level badge T-shirt sizing.
/// Verifies that the effort→badge mapping correctly implements:
/// - trivial → XS
/// - small → S
/// - medium → M
/// - large → L
/// - max → XL
final class EffortChipTests: XCTestCase {

    // MARK: - Letter Mapping Tests

    func testTrivialEffortMapsToBadgeXS() {
        XCTAssertEqual(EffortChipMapping.letter(for: "trivial"), "XS")
    }

    func testSmallEffortMapsToBadgeS() {
        XCTAssertEqual(EffortChipMapping.letter(for: "small"), "S")
    }

    func testMediumEffortMapsToBadgeM() {
        XCTAssertEqual(EffortChipMapping.letter(for: "medium"), "M")
    }

    func testLargeEffortMapsToBadgeL() {
        XCTAssertEqual(EffortChipMapping.letter(for: "large"), "L")
    }

    func testMaxEffortMapsToBadgeXL() {
        XCTAssertEqual(EffortChipMapping.letter(for: "max"), "XL")
    }

    // MARK: - Label Mapping Tests (for tooltip/accessibility)

    func testTrivialEffortLabelReadsFull() {
        XCTAssertEqual(EffortChipMapping.label(for: "trivial"), "Trivial")
    }

    func testSmallEffortLabelReadsFull() {
        XCTAssertEqual(EffortChipMapping.label(for: "small"), "Small")
    }

    func testMediumEffortLabelReadsFull() {
        XCTAssertEqual(EffortChipMapping.label(for: "medium"), "Medium")
    }

    func testLargeEffortLabelReadsFull() {
        XCTAssertEqual(EffortChipMapping.label(for: "large"), "Large")
    }

    func testMaxEffortLabelReadsFull() {
        XCTAssertEqual(EffortChipMapping.label(for: "max"), "Max")
    }

    // MARK: - Badge Sizing

    /// XS and XL are two characters each; verify they're not forcing
    /// a single-character width that would clip the text.
    func testXSBadgeTwoCharactersNotClipped() {
        XCTAssertEqual(EffortChipMapping.letter(for: "trivial").count, 2)
    }

    func testXLBadgeTwoCharactersNotClipped() {
        XCTAssertEqual(EffortChipMapping.letter(for: "max").count, 2)
    }

    func testSingleCharacterBadgesRemainSingleCharacter() {
        XCTAssertEqual(EffortChipMapping.letter(for: "small").count, 1)
        XCTAssertEqual(EffortChipMapping.letter(for: "medium").count, 1)
        XCTAssertEqual(EffortChipMapping.letter(for: "large").count, 1)
    }

    // MARK: - Empty / Blank Effort (must not render an empty pill)

    /// A blank or whitespace-only effort_level on the wire must be treated as
    /// unset so the card does not render an empty gray pill in the leftmost
    /// metadata slot. This is `EffortChipMapping.shouldRender`, shared with
    /// `WorkCardChipPresence` and `EngineClient.parseTask`.
    func testEmptyEffortIsTreatedAsUnset() {
        XCTAssertFalse(EffortChipMapping.shouldRender(""))
    }

    func testWhitespaceOnlyEffortIsTreatedAsUnset() {
        XCTAssertFalse(EffortChipMapping.shouldRender("   "))
        XCTAssertFalse(EffortChipMapping.shouldRender("\n\t"))
    }

    func testNilEffortIsTreatedAsUnset() {
        XCTAssertFalse(EffortChipMapping.shouldRender(nil))
    }

    func testKnownEffortLevelsRender() {
        for level in ["trivial", "small", "medium", "large", "max"] {
            XCTAssertTrue(EffortChipMapping.shouldRender(level), "expected \(level) to render")
        }
    }
}
