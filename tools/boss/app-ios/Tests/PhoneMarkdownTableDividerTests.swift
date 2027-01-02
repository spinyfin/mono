#if os(macOS)
import AppKit
import SwiftUI
import Textual
import XCTest

@testable import BossIOS

/// The grid lines of a phone markdown table must sit in the gaps between its
/// cells. The table is laid out once before its width is known, with every
/// cell on one line, and again once it wraps.
///
/// Lines are read from the layer tree, and each must be a solid color layer.
/// On iPhone, lines drawn into one image the size of the table stop updating
/// once that image passes about 8000 pixels. The Mac these tests run on has no
/// such limit, so lines drawn that way would look right here and wrong there.
@MainActor
final class PhoneMarkdownTableDividerTests: XCTestCase {
    private static let wrappingTable: String = {
        let question = "Can a stack be created and extended through the interface?"
        let result = "Yes. The first call makes the stack and a second call adds to it. "
        let rows = (1...8).map { "| \($0) | \(question) | \(String(repeating: result, count: 1 + $0 % 3)) |" }
        return (["| # | Question | Result |", "| --- | --- | --- |"] + rows).joined(separator: "\n")
    }()

    private static let shortTable = """
        | Name | State |
        | --- | --- |
        | Alpha | Ready |
        | Beta | Waiting |
        """

    func testDividersMatchWrappedCells() {
        let table = HostedTable(Self.wrappingTable, width: 390)
        table.assertDividersMatchCells(rows: 9, columns: 3, "first display")
        XCTAssertGreaterThan(table.cells.frames[.init(row: 1, column: 2)]?.height ?? 0, 60, "cells should wrap")
    }

    /// Many times taller than the largest image an iPhone will draw.
    func testDividersMatchCellsInVeryTallTable() {
        let row = "| 1 | Question | \(String(repeating: "A long result that wraps to many lines. ", count: 30)) |"
        let source = (["| # | Question | Result |", "| --- | --- | --- |"] + Array(repeating: row, count: 40))
            .joined(separator: "\n")
        let table = HostedTable(source, width: 390, height: 24000)
        XCTAssertGreaterThan(table.cells.frames.values.map(\.maxY).max() ?? 0, 8192)
        table.assertDividersMatchCells(rows: 41, columns: 3, "very tall table")
    }

    func testDividersFollowWidthChange() {
        let table = HostedTable(Self.wrappingTable, width: 390)
        for width in [800, 390] as [CGFloat] {
            table.model.width = width
            table.settle()
            table.assertDividersMatchCells(rows: 9, columns: 3, "width \(width)")
        }
    }

    func testDividersFollowTextSizeChange() {
        let table = HostedTable(Self.wrappingTable, width: 390)
        for size in [22, 13] as [CGFloat] {
            table.model.fontSize = size
            table.settle()
            table.assertDividersMatchCells(rows: 9, columns: 3, "text size \(size)")
        }
    }

    func testShortTableDividersMatchCells() {
        HostedTable(Self.shortTable, width: 390)
            .assertDividersMatchCells(rows: 3, columns: 2, "short table")
    }
}

@MainActor @Observable
private final class TableModel {
    var width: CGFloat
    var fontSize: CGFloat = 13
    init(width: CGFloat) { self.width = width }
}

@MainActor
private final class CellFrames {
    struct Cell: Hashable {
        var row: Int
        var column: Int
    }
    var frames: [Cell: CGRect] = [:]
}

/// The default cell, reporting where it ends up in the window.
private struct MeasuredCellStyle: StructuredText.TableCellStyle {
    let cells: CellFrames

    func makeBody(configuration: Configuration) -> some View {
        StructuredText.DefaultTableCellStyle().makeBody(configuration: configuration)
            .onGeometryChange(for: CGRect.self) { $0.frame(in: .global) } action: { frame in
                cells.frames[.init(row: configuration.row, column: configuration.column)] = frame
            }
    }
}

private struct HostedTableView: View {
    let source: String
    let model: TableModel
    let cells: CellFrames

    var body: some View {
        ChatMarkdownText(text: source)
            .textual.tableCellStyle(MeasuredCellStyle(cells: cells))
            .font(.system(size: model.fontSize))
            .frame(width: model.width, alignment: .leading)
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
            .background(Color.white)
            .environment(\.colorScheme, .light)
    }
}

@MainActor
private final class HostedTable {
    let model: TableModel
    let cells = CellFrames()
    private let document: HostedMarkdownWindow.Document

    init(_ source: String, width: CGFloat, height: CGFloat = 2400) {
        model = TableModel(width: width)
        document = HostedMarkdownWindow.host(
            HostedTableView(source: source, model: model, cells: cells), width: 820, height: height)
    }

    func settle() { HostedMarkdownWindow.settle(document.hosting) }

    func assertDividersMatchCells(
        rows: Int, columns: Int, _ label: String, file: StaticString = #filePath, line: UInt = #line
    ) {
        XCTAssertEqual(cells.frames.count, rows * columns, label, file: file, line: line)
        // SwiftUI's global space starts above the title bar; the layers start below it.
        let titleBar = document.window.frame.height - document.hosting.frame.height
        let frames = cells.frames.mapValues { $0.offsetBy(dx: 0, dy: -titleBar) }
        let bounds = frames.values.reduce(CGRect.null) { $0.union($1) }
        // Cells hug their text, so a row's edges are its tallest cell's.
        func edges(_ count: Int, _ index: KeyPath<CellFrames.Cell, Int>) -> [CGRect] {
            (0..<count).map { value in
                frames.filter { $0.key[keyPath: index] == value }.values.reduce(CGRect.null) { $0.union($1) }
            }
        }
        let rowEdges = edges(rows, \.row)
        let columnEdges = edges(columns, \.column)
        let expectedY = zip(rowEdges, rowEdges.dropFirst()).map { ($0.maxY + $1.minY) / 2 }
        let expectedX = zip(columnEdges, columnEdges.dropFirst()).map { ($0.maxX + $1.minX) / 2 }

        let lines = solidLayers().filter { bounds.insetBy(dx: -1, dy: -1).contains($0) }
        let drawnY = lines.filter { $0.height <= 2 && abs($0.width - bounds.width) <= 2 }.map(\.midY).sorted()
        let drawnX = lines.filter { $0.width <= 2 && abs($0.height - bounds.height) <= 2 }.map(\.midX).sorted()
        assertClose(drawnY, expectedY, "\(label): row lines", file: file, line: line)
        assertClose(drawnX, expectedX, "\(label): column lines", file: file, line: line)
    }

    /// Frames of the layers that are a plain color, with no image to render.
    private func solidLayers() -> [CGRect] {
        guard let root = document.hosting.layer else { return [] }
        var found: [CGRect] = []
        func walk(_ layer: CALayer) {
            if layer.backgroundColor != nil, layer.contents == nil {
                found.append(root.convert(layer.bounds, from: layer))
            }
            layer.sublayers?.forEach(walk)
        }
        walk(root)
        return found
    }

    private func assertClose(
        _ drawn: [CGFloat], _ expected: [CGFloat], _ label: String, file: StaticString, line: UInt
    ) {
        let matches = drawn.count == expected.count && zip(drawn, expected).allSatisfy { abs($0 - $1) <= 1 }
        XCTAssertTrue(matches, "\(label): drawn at \(drawn), cells part at \(expected)", file: file, line: line)
    }
}
#endif
