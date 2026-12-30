import AppKit
import DiffViewer
import SwiftUI

@MainActor
private final class PassageFrameLog {
    var frames: [Int: CGRect] = [:]
}

@MainActor
enum ReadingPositionVerification {
    static func run(samples: [ReviewSample]) async throws {
        NSApplication.shared.setActivationPolicy(.prohibited)
        for design in ReviewDesign.allCases {
            for width: CGFloat in [760, 1_100, 1_440] {
                let state = ReviewState(samples: samples)
                state.design = design
                let log = PassageFrameLog()
                state.passageFrameObserver = { index, frame in log.frames[index] = frame }
                let size = NSSize(width: width, height: 1_000)
                let host = NSHostingView(rootView: ReviewScreen(state: state))
                let window = NSWindow(contentRect: NSRect(origin: .zero, size: size), styleMask: [.titled], backing: .buffered, defer: false)
                window.isReleasedWhenClosed = false
                window.contentView = host
                defer { window.contentView = nil; window.close() }
                try await settle(host)
                guard let scroll = scrollViews(host).first else { throw PrototypeError("Guide scroll view not found") }
                scroll.contentView.scroll(to: NSPoint(x: 0, y: 420))
                scroll.reflectScrolledClipView(scroll.contentView)
                try await settle(host)
                let initial = scroll.contentView.bounds.origin.y
                guard initial > 100 else { throw PrototypeError("Guide did not scroll") }
                guard let passageFrame = log.frames[1] else {
                    throw PrototypeError("Passage position was not reported")
                }
                state.open(1)
                for depth in DetailDepth.allCases {
                    state.depth = depth
                    try await settle(host)
                    try check(scroll, expected: initial, frame: passageFrame, log: log,
                              design: design, operation: depth.title)
                }
                state.closeDetail()
                try await settle(host)
                try check(scroll, expected: initial, frame: passageFrame, log: log,
                          design: design, operation: "return to guide")
                print("PASS: \(design.rawValue), \(Int(width))pt, reading offset and passage position preserved through every depth and return")
            }
        }
        try await verifySampleSwitch(samples: samples)
    }

    private static func verifySampleSwitch(samples: [ReviewSample]) async throws {
        let state = ReviewState(samples: samples)
        state.design = .baseline
        let log = PassageFrameLog()
        state.passageFrameObserver = { index, frame in log.frames[index] = frame }
        let size = NSSize(width: 1_440, height: 1_000)
        let host = NSHostingView(rootView: ReviewScreen(state: state))
        let window = NSWindow(contentRect: NSRect(origin: .zero, size: size), styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = host
        defer { window.contentView = nil; window.close() }
        try await settle(host)
        guard let scroll = scrollViews(host).first else { throw PrototypeError("Guide scroll view not found") }
        scroll.contentView.scroll(to: NSPoint(x: 0, y: 420))
        scroll.reflectScrolledClipView(scroll.contentView)
        try await settle(host)
        state.chooseSample(2)
        try await settle(host)
        guard let introduction = log.frames[-1] else {
            throw PrototypeError("Introduction position was not reported")
        }
        guard abs(introduction.minY) < 2 else {
            throw PrototypeError("Sample switch skipped the introduction: y=\(introduction.minY)")
        }
        print("PASS: sample switch returns to the introduction before the first passage")
    }

    private static func check(_ scroll: NSScrollView, expected: CGFloat, frame: CGRect,
                              log: PassageFrameLog, design: ReviewDesign, operation: String) throws {
        let actual = scroll.contentView.bounds.origin.y
        guard abs(actual - expected) < 1 else {
            throw PrototypeError("\(design.rawValue) lost reading offset during \(operation): \(expected) → \(actual)")
        }
        guard let current = log.frames[1] else {
            throw PrototypeError("Passage position missing during \(operation)")
        }
        guard abs(current.minY - frame.minY) < 1 else {
            throw PrototypeError("\(design.rawValue) moved the visible passage during \(operation): \(frame.minY) → \(current.minY)")
        }
    }

    private static func settle(_ view: NSView) async throws {
        for _ in 0..<3 {
            try await Task.sleep(for: .milliseconds(60))
            view.layoutSubtreeIfNeeded()
        }
    }

    private static func scrollViews(_ view: NSView) -> [NSScrollView] {
        if view is DiffNSView { return [] }
        if let scroll = view as? NSScrollView { return [scroll] }
        return view.subviews.flatMap(scrollViews)
    }
}
