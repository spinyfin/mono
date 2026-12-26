import SwiftUI

/// Wraps children onto subsequent lines from the same leading edge. A child
/// wider than the row is proposed the full row width so it can wrap or
/// truncate internally.
public struct FlowLayout: Layout {
    /// How children of different heights sit within one line.
    public enum RowAlignment: Sendable {
        case top
        case center
    }

    /// Horizontal gap between chips on the same line.
    public var horizontalSpacing: CGFloat
    /// Vertical gap between wrapped lines.
    public var verticalSpacing: CGFloat
    /// Vertical placement of shorter children within a line.
    public var rowAlignment: RowAlignment

    public init(
        horizontalSpacing: CGFloat = 6,
        verticalSpacing: CGFloat = 3,
        rowAlignment: RowAlignment = .top
    ) {
        self.horizontalSpacing = horizontalSpacing
        self.verticalSpacing = verticalSpacing
        self.rowAlignment = rowAlignment
    }

    /// Keep ideal sizes separately so a narrow proposal never poisons a later
    /// wider layout. Constrained sizes and rows share the same width key.
    public struct Cache {
        var idealSizes: [CGSize] = []
        var sizes: [CGSize] = []
        var rows: [Row] = []
        /// Max width the cached `rows` were computed for; `nil` means rows are invalid.
        var rowsMaxWidth: CGFloat? = nil
    }

    public func makeCache(subviews: Subviews) -> Cache {
        Cache(idealSizes: measureSizes(subviews))
    }

    public func updateCache(_ cache: inout Cache, subviews: Subviews) {
        cache = makeCache(subviews: subviews)
    }

    public func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout Cache) -> CGSize {
        ensureSizes(subviews: subviews, cache: &cache)
        let maxWidth = max(0, proposal.width ?? .infinity)
        let rows = rows(for: maxWidth, subviews: subviews, cache: &cache)
        let width = rows.map(\.width).max() ?? 0
        let height = rows.reduce(0) { $0 + $1.height }
            + verticalSpacing * CGFloat(max(0, rows.count - 1))
        return CGSize(width: min(width, maxWidth), height: height)
    }

    public func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout Cache) {
        ensureSizes(subviews: subviews, cache: &cache)
        let rows = rows(for: max(0, bounds.width), subviews: subviews, cache: &cache)
        var y = bounds.minY
        for row in rows {
            var x = bounds.minX
            for index in row.indices {
                let size = cache.sizes[index]
                let offset = rowAlignment == .center ? (row.height - size.height) / 2 : 0
                subviews[index].place(
                    at: CGPoint(x: x, y: y + offset),
                    anchor: .topLeading,
                    proposal: ProposedViewSize(size)
                )
                x += size.width + horizontalSpacing
            }
            y += row.height + verticalSpacing
        }
    }

    struct Row {
        var indices: [Int] = []
        var width: CGFloat = 0
        var height: CGFloat = 0
    }

    // MARK: - Cache helpers

    private func measureSizes(_ subviews: Subviews) -> [CGSize] {
        subviews.map { $0.sizeThatFits(.unspecified) }
    }

    /// Defensive refresh if the cache is empty or out of sync with the subview list
    /// (e.g. first call before SwiftUI has driven `makeCache`/`updateCache`).
    private func ensureSizes(subviews: Subviews, cache: inout Cache) {
        if cache.idealSizes.count != subviews.count {
            cache = makeCache(subviews: subviews)
        }
    }

    /// Only oversized chips need remeasurement. Propose the whole available
    /// row, including the chip's padding, so its label truncates inside its pill.
    private func rows(for maxWidth: CGFloat, subviews: Subviews, cache: inout Cache) -> [Row] {
        if cache.rowsMaxWidth == maxWidth {
            return cache.rows
        }
        cache.sizes = cache.idealSizes.enumerated().map { index, ideal in
            guard ideal.width > maxWidth else { return ideal }
            let measured = subviews[index].sizeThatFits(ProposedViewSize(width: maxWidth, height: nil))
            // Reserve the full constraint, not Text's smaller glyph-fitted
            // width, so placement cannot truncate an already truncated label.
            return CGSize(width: maxWidth, height: measured.height)
        }
        let computed = computeRows(maxWidth: maxWidth, sizes: cache.sizes)
        cache.rows = computed
        cache.rowsMaxWidth = maxWidth
        return computed
    }

    private func computeRows(maxWidth: CGFloat, sizes: [CGSize]) -> [Row] {
        var rows: [Row] = []
        var current = Row()
        for index in sizes.indices {
            let size = sizes[index]
            let lead = current.indices.isEmpty ? 0 : horizontalSpacing
            // Oversized chips have already been measured against the row width.
            if !current.indices.isEmpty && current.width + lead + size.width > maxWidth {
                rows.append(current)
                current = Row()
            }
            let gap = current.indices.isEmpty ? 0 : horizontalSpacing
            current.width += gap + size.width
            current.height = max(current.height, size.height)
            current.indices.append(index)
        }
        if !current.indices.isEmpty {
            rows.append(current)
        }
        return rows
    }
}
