/// Exact offsets for rows of differing heights: row offsets within each file,
/// and file offsets above them. Changing one file leaves every other file's
/// rows untouched.
package struct DiffHeightIndex: Sendable {
    /// Per file, the top of each row within the file, then the file's height.
    private var rowTops: [[Double]]
    /// The top of each file, then the total height.
    private var fileTops: [Double]

    /// `files` holds the height of every row, grouped by file.
    package init(files: [[Double]]) {
        rowTops = files.map(Self.tops)
        fileTops = Array(repeating: 0, count: files.count + 1)
        updateFileTops(from: 0)
    }

    package var totalHeight: Double { fileTops[rowTops.count] }

    package mutating func replaceFile(at file: Int, heights: [Double]) {
        rowTops[file] = Self.tops(heights)
        updateFileTops(from: file)
    }

    package func offset(ofFile file: Int) -> Double { fileTops[file] }

    package func offset(of position: DiffRowPosition) -> Double {
        fileTops[position.file] + rowTops[position.file][position.row]
    }

    package func height(of position: DiffRowPosition) -> Double {
        rowTops[position.file][position.row + 1] - rowTops[position.file][position.row]
    }

    /// The row covering `y`; a row covers its top edge but not its bottom one.
    /// Nil above the first row and at or below the end.
    package func position(atOffset y: Double) -> DiffRowPosition? {
        guard y >= 0, y < totalHeight else { return nil }
        // The first file, then row, whose bottom is below `y`.
        let file = fileTops.partitioningPoint { $0 > y } - 1
        let local = y - fileTops[file]
        let tops = rowTops[file]
        // Rounding in the subtraction must not step past the last row.
        let row = min(tops.partitioningPoint { $0 > local }, tops.count - 1) - 1
        return DiffRowPosition(file: file, row: row)
    }

    /// The next row in document order, for walking the rows in a rectangle.
    package func position(after position: DiffRowPosition) -> DiffRowPosition? {
        if position.row + 2 < rowTops[position.file].count {
            return DiffRowPosition(file: position.file, row: position.row + 1)
        }
        var file = position.file + 1
        while file < rowTops.count, rowTops[file].count == 1 { file += 1 }
        return file < rowTops.count ? DiffRowPosition(file: file, row: 0) : nil
    }

    private static func tops(_ heights: [Double]) -> [Double] {
        var tops: [Double] = [0]
        tops.reserveCapacity(heights.count + 1)
        var top = 0.0
        for height in heights {
            precondition(height >= 0 && height.isFinite, "Row heights must be finite and non-negative")
            top += height
            tops.append(top)
        }
        return tops
    }

    private mutating func updateFileTops(from start: Int) {
        for file in start..<rowTops.count {
            fileTops[file + 1] = fileTops[file] + (rowTops[file].last ?? 0)
        }
    }
}

extension RandomAccessCollection {
    /// The first index matching `predicate`, or `endIndex`. Every element after
    /// a match must also match.
    func partitioningPoint(where predicate: (Element) -> Bool) -> Index {
        var low = startIndex
        var length = count
        while length > 0 {
            let half = length / 2
            let middle = index(low, offsetBy: half)
            if predicate(self[middle]) {
                length = half
            } else {
                low = index(after: middle)
                length -= half + 1
            }
        }
        return low
    }
}
