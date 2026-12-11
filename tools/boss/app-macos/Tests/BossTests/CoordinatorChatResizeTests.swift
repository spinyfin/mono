import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class CoordinatorChatResizeTests: XCTestCase {
    func testLongIdleTranscriptRemainsVisibleAcrossPaneResizes() throws {
        let model = CoordinatorChatResizeFixture.model()
        let host = NSHostingView(rootView: CoordinatorChatPanel(model: model).preferredColorScheme(.light))
        host.sizingOptions = []
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 420, height: 620),
                              styleMask: [.titled, .resizable], backing: .buffered, defer: false)
        window.contentView = host
        window.appearance = NSAppearance(named: .aqua)
        defer { window.contentView = nil }
        for (index, size) in CoordinatorChatResizeFixture.sizes.enumerated() {
            window.setContentSize(size)
            for _ in 0..<10 {
                host.layoutSubtreeIfNeeded()
                RunLoop.current.run(until: Date().addingTimeInterval(0.05))
            }
            let scroll = try XCTUnwrap(CoordinatorChatFollowFixture.findScroll(in: host))
            let document = try XCTUnwrap(scroll.documentView)
            print("RESIZE \(size): visible=\(scroll.documentVisibleRect) document=\(document.frame)")
            XCTAssertGreaterThan(scroll.documentVisibleRect.height, 100)
            XCTAssertLessThan(scroll.documentVisibleRect.minY, document.frame.height - 20)
            XCTAssertEqual(scroll.documentVisibleRect.maxY, document.frame.height, accuracy: 20)
            let frame = try XCTUnwrap(host.superview)
            let rect = frame.convert(scroll.contentView.bounds, from: scroll.contentView).insetBy(dx: 40, dy: 40)
            let bitmap = try XCTUnwrap(frame.bitmapImageRepForCachingDisplay(in: rect))
            frame.cacheDisplay(in: rect, to: bitmap)
            var ink = 0
            for y in stride(from: 0, to: bitmap.pixelsHigh, by: 2) {
                for x in stride(from: 0, to: bitmap.pixelsWide, by: 2) {
                    if let color = bitmap.colorAt(x: x, y: y)?.usingColorSpace(.deviceRGB),
                       color.alphaComponent > 0.9,
                       max(color.redComponent, color.greenComponent, color.blueComponent) < 0.5 {
                        ink += 1
                    }
                }
            }
            print("INK step=\(index) count=\(ink) rect=\(rect) frame=\(frame.bounds)")
            if let output = ProcessInfo.processInfo.environment["TEST_UNDECLARED_OUTPUTS_DIR"] {
                let data = try XCTUnwrap(bitmap.representation(using: .png, properties: [:]))
                try data.write(to: URL(fileURLWithPath: output).appendingPathComponent("resize-\(index).png"))
                if index == 0 || ink == 0 {
                    let full = try XCTUnwrap(frame.bitmapImageRepForCachingDisplay(in: frame.bounds))
                    frame.cacheDisplay(in: frame.bounds, to: full)
                    try XCTUnwrap(full.representation(using: .png, properties: [:]))
                        .write(to: URL(fileURLWithPath: output).appendingPathComponent("full-\(index).png"))
                }
            }
            XCTAssertGreaterThan(ink, 100, "Transcript is blank at step \(index), \(size)")
        }
    }
}
