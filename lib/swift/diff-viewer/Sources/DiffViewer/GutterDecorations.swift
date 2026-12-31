import AppKit
import DiffModel

struct GutterDecorations {
    var showsAddButton = false
    var marks: [DiffLineMark] = []
    var picked = false
    var cursorSide: DiffSide?
}

package struct GutterHit<Value> {
    package let frame: CGRect
    package let value: Value

    package init(frame: CGRect, value: Value) {
        self.frame = frame
        self.value = value
    }
}

struct DrawnGutterDecorations {
    var addButton: CGRect?
    var marks: [GutterHit<DiffLineMark>] = []
}

enum GutterMarkStyle {
    static func text(for mark: DiffLineMark) -> String {
        mark.symbol + (mark.count.map { "\($0)" } ?? "")
    }

    static func width(of mark: DiffLineMark, font: NSFont) -> CGFloat {
        ceil((text(for: mark) as NSString).size(withAttributes: [.font: font]).width) + 6
    }
}