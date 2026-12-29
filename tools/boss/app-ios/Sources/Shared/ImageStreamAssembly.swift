import Foundation

/// The image stream ended early, skipped bytes, or did not add up to the declared size.
struct IncompleteImageStream: Error {}

/// Joins a chunked image stream, refusing anything but the whole image.
struct ImageStreamAssembly {
    private var data = Data()
    private var byteLength: UInt64?
    private var reachedEnd = false

    mutating func append(offset: UInt64, data chunk: Data, declaredLength: UInt64?, eof: Bool) throws {
        guard offset == UInt64(data.count) else { throw IncompleteImageStream() }
        if byteLength == nil, let declaredLength { byteLength = declaredLength }
        data.append(chunk)
        reachedEnd = eof
    }

    func image() throws -> Data {
        guard reachedEnd, byteLength == UInt64(data.count) else { throw IncompleteImageStream() }
        return data
    }
}
