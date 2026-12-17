import XCTest
import DiffModel

final class HeightIndexTests: XCTestCase {
    func testRowBoundariesAcrossFiles() {
        let index = DiffHeightIndex(files: [[30, 18.5], [], [24, 0, 18]])
        XCTAssertEqual(index.totalHeight, 90.5)
        XCTAssertEqual(index.offset(ofFile: 2), 48.5)
        XCTAssertEqual(index.offset(of: .init(file: 2, row: 2)), 72.5)
        XCTAssertEqual(index.height(of: .init(file: 0, row: 1)), 18.5)

        XCTAssertNil(index.position(atOffset: -0.5))
        XCTAssertEqual(index.position(atOffset: 0), .init(file: 0, row: 0))
        XCTAssertEqual(index.position(atOffset: 29.5), .init(file: 0, row: 0))
        XCTAssertEqual(index.position(atOffset: 30), .init(file: 0, row: 1))
        // An empty file and a zero-height row cover no point.
        XCTAssertEqual(index.position(atOffset: 48.5), .init(file: 2, row: 0))
        XCTAssertEqual(index.position(atOffset: 72.5), .init(file: 2, row: 2))
        XCTAssertNil(index.position(atOffset: 90.5))

        XCTAssertEqual(index.position(after: .init(file: 0, row: 1)), .init(file: 2, row: 0))
        XCTAssertNil(index.position(after: .init(file: 2, row: 2)))
    }

    func testEmptyDocument() {
        for files in [[], [[]]] as [[[Double]]] {
            let index = DiffHeightIndex(files: files)
            XCTAssertEqual(index.totalHeight, 0)
            XCTAssertNil(index.position(atOffset: 0))
        }
    }

    func testSingleFileUpdatesMatchALinearScan() {
        var random = SeededGenerator(state: 7)
        func heights() -> [Double] {
            (0..<Int.random(in: 0...40, using: &random)).map { _ in
                [16, 18, 24.5, 32].randomElement(using: &random)!
            }
        }
        var files = (0..<30).map { _ in heights() }
        var index = DiffHeightIndex(files: files)
        for _ in 0..<20 {
            let changed = Int.random(in: files.indices, using: &random)
            files[changed] = heights()
            index.replaceFile(at: changed, heights: files[changed])

            var top = 0.0
            var walked = index.position(atOffset: 0)
            for (file, rows) in files.enumerated() {
                XCTAssertEqual(index.offset(ofFile: file), top)
                for (row, height) in rows.enumerated() {
                    let position = DiffRowPosition(file: file, row: row)
                    XCTAssertEqual(walked, position)
                    XCTAssertEqual(index.offset(of: position), top)
                    XCTAssertEqual(index.height(of: position), height)
                    XCTAssertEqual(index.position(atOffset: top), position)
                    XCTAssertEqual(index.position(atOffset: top + height - 0.25), position)
                    walked = index.position(after: position)
                    top += height
                }
            }
            XCTAssertNil(walked)
            XCTAssertEqual(index.totalHeight, top)
        }
    }
}

private struct SeededGenerator: RandomNumberGenerator {
    var state: UInt64

    mutating func next() -> UInt64 {
        state = state &* 6_364_136_223_846_793_005 &+ 1_442_695_040_888_963_407
        return state
    }
}
