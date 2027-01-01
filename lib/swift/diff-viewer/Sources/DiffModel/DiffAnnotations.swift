import Foundation

public struct DiffLineRange: Hashable, Sendable {
    public let first: DiffLineAddress
    public let last: DiffLineAddress

    public init?(first: DiffLineAddress, last: DiffLineAddress) {
        guard first.file == last.file, first.side == last.side else { return nil }
        if first.lineNumber <= last.lineNumber {
            self.first = first
            self.last = last
        } else {
            self.first = last
            self.last = first
        }
    }

    public var file: DiffFileID { first.file }
    public var side: DiffSide { first.side }
    public var firstLine: Int { first.lineNumber }
    public var lastLine: Int { last.lineNumber }

    public func contains(_ address: DiffLineAddress) -> Bool {
        address.file == file && address.side == side
            && first.lineNumber <= address.lineNumber && address.lineNumber <= last.lineNumber
    }
}

public struct DiffPickedLines: Hashable, Sendable {
    public let range: DiffLineRange
    public let firstText: String
    public let lastText: String
    public let hunkID: DiffHunkID

    public init(range: DiffLineRange, firstText: String, lastText: String, hunkID: DiffHunkID) {
        self.range = range
        self.firstText = firstText
        self.lastText = lastText
        self.hunkID = hunkID
    }

    public var file: DiffFileID { range.file }
    public var side: DiffSide { range.side }
    public var firstLine: Int { range.firstLine }
    public var lastLine: Int { range.lastLine }
}

public struct DiffLineMark: Identifiable, Hashable, Sendable {
    public let id: String
    public let address: DiffLineAddress
    public let symbol: String
    public let accessibilityLabel: String
    public let count: Int?

    public init(id: String, address: DiffLineAddress, symbol: String,
                accessibilityLabel: String, count: Int? = nil) {
        self.id = id
        self.address = address
        self.symbol = symbol
        self.accessibilityLabel = accessibilityLabel
        self.count = count
    }
}