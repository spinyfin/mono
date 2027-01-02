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
            for width: CGFloat in [760, 1_100, 1_280, 1_440, 1_950] {
                let state = ReviewState(samples: samples)
                state.design = design
                let log = PassageFrameLog()
                state.passageFrameObserver = { index, frame in log.frames[index] = frame }
                var chrome: [String: CGRect] = [:]
                state.chromeFrameObserver = { name, frame in chrome[name] = frame }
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
                    if width >= ReviewStyle.splitWidth, design == .demand || design == .follow {
                        guard let guide = chrome["guide-pane"], let detail = chrome["detail-pane"],
                              abs(guide.width - ReviewStyle.guidePaneWidth) < 1,
                              detail.width >= ReviewStyle.minimumDetailWidth else {
                            throw PrototypeError("Guide/detail widths do not preserve the prose and usable code width")
                        }
                        if depth == .keyLines {
                            print("LAYOUT: \(design.id), window=\(width), guide=\(guide.width), detail=\(detail.width)")
                        }
                    }
                }
                state.closeDetail()
                try await settle(host)
                try check(scroll, expected: initial, frame: passageFrame, log: log,
                          design: design, operation: "return to guide")
                guard let closedFrame = log.frames[1], abs(closedFrame.minX - passageFrame.minX) < 1 else {
                    throw PrototypeError("Closing detail did not restore the guide's horizontal position")
                }
                print("PASS: \(design.rawValue), \(Int(width))pt, reading offset and passage position preserved through every depth and return")
            }
        }
        try await verifySampleSwitch(samples: samples)
        try await verifyMarginCardChrome(samples: samples)
        try await verifyLastPassageCardReachable(samples: samples)
        try await verifyPaneChromeAtMinimumHeight(samples: samples)
    }

    private static func verifyMarginCardChrome(samples: [ReviewSample]) async throws {
        let state = ReviewState(samples: samples)
        state.design = .margin
        state.chooseSample(1)
        var chrome: [String: CGRect] = [:]
        state.chromeFrameObserver = { name, frame in chrome[name] = frame }
        state.open(0)
        state.depth = .keyLines
        state.comment(on: "PR chat · \(state.passage.title)")
        state.draft = state.passage.question
        state.submit()
        let size = NSSize(width: 1_440, height: 1_000)
        let host = NSHostingView(rootView: ReviewScreen(state: state))
        let window = NSWindow(contentRect: NSRect(origin: .zero, size: size), styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = host
        defer { window.contentView = nil; window.close() }
        try await settle(host)
        try requireChrome(chrome, inside: "card", names: ["header", "composer"], context: "Margin cards 1440×1000 Key lines with a reply")
        print("PASS: expanded Margin card keeps Close card and the composer inside the \(ReviewStyle.marginCardHeight)pt card at Key lines with a reply")
    }

    private static func verifyLastPassageCardReachable(samples: [ReviewSample]) async throws {
        let state = ReviewState(samples: samples)
        state.design = .margin
        state.chooseSample(1)
        let last = state.sample.fixture.passages.count - 1
        let log = PassageFrameLog()
        state.passageFrameObserver = { index, frame in log.frames[index] = frame }
        var chrome: [String: CGRect] = [:]
        state.chromeFrameObserver = { name, frame in chrome[name] = frame }
        state.open(last)
        state.depth = .keyLines
        state.comment(on: "PR chat · \(state.passage.title)")
        state.draft = state.passage.question
        state.submit()
        state.revealRequest = RevealRequest(passage: state.passage.id)
        let size = NSSize(width: 1_440, height: 1_000)
        let host = NSHostingView(rootView: ReviewScreen(state: state))
        let window = NSWindow(contentRect: NSRect(origin: .zero, size: size), styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = host
        defer { window.contentView = nil; window.close() }
        try await settle(host)
        guard let scroll = scrollViews(host).first else { throw PrototypeError("Guide scroll view not found") }
        guard let passage = log.frames[last] else {
            throw PrototypeError("Last passage position was not reported")
        }
        let needed = passage.minY + ReviewStyle.marginCardHeight
        let contentHeight = scroll.documentView?.bounds.height ?? scroll.contentView.documentRect.height
        guard contentHeight + 1 >= needed else {
            throw PrototypeError("Last-passage Margin card extends past scrollable content: card needs \(needed), content is \(contentHeight)")
        }
        let visible = scroll.contentView.bounds
        let overflow = needed - (visible.minY + visible.height)
        if overflow > 1 {
            scroll.contentView.scroll(to: NSPoint(x: visible.minX, y: visible.minY + overflow))
            scroll.reflectScrolledClipView(scroll.contentView)
            try await settle(host)
        }
        try requireChrome(chrome, inside: "card", names: ["header", "composer"], context: "last passage Margin card after scrolling")
        print("PASS: last-passage Margin card bottom is reachable in the guide scroll")
    }

    private static func verifyPaneChromeAtMinimumHeight(samples: [ReviewSample]) async throws {
        for (design, width, label) in [
            (ReviewDesign.follow, CGFloat(1_440), "Follow along pane"),
            (ReviewDesign.margin, CGFloat(760), "Margin cards overlay"),
            (ReviewDesign.demand, CGFloat(1_100), "Open on demand overlay"),
        ] {
            let state = ReviewState(samples: samples)
            state.design = design
            state.chooseSample(1)
            var chrome: [String: CGRect] = [:]
            state.chromeFrameObserver = { name, frame in chrome[name] = frame }
            state.open(0)
            state.depth = .keyLines
            state.comment(on: "PR chat · \(state.passage.title)")
            state.draft = state.passage.question
            state.submit()
            let size = NSSize(width: width, height: 740)
            let host = NSHostingView(rootView: ReviewScreen(state: state))
            let window = NSWindow(contentRect: NSRect(origin: .zero, size: size), styleMask: [.titled], backing: .buffered, defer: false)
            window.isReleasedWhenClosed = false
            window.contentView = host
            defer { window.contentView = nil; window.close() }
            try await settle(host)
            try requireVisible(chrome, names: ["header", "composer"], in: host.bounds, context: "\(label) at 740pt")
            print("PASS: \(label) keeps header and composer on-screen at 740pt with a Key lines reply")
        }
    }

    private static func requireChrome(_ chrome: [String: CGRect], inside container: String, names: [String], context: String) throws {
        guard let card = chrome[container], card.width > 1, card.height > 1 else {
            throw PrototypeError("\(context): \(container) frame was not reported")
        }
        let bounds = card.insetBy(dx: -1, dy: -1)
        for name in names {
            guard let frame = chrome[name], frame.width > 1, frame.height > 1 else {
                throw PrototypeError("\(context): \(name) frame was not reported")
            }
            guard bounds.contains(frame) else {
                throw PrototypeError("\(context): \(name) \(frame) falls outside \(container) \(card)")
            }
        }
    }

    private static func requireVisible(_ chrome: [String: CGRect], names: [String], in bounds: CGRect, context: String) throws {
        let area = bounds.insetBy(dx: -1, dy: -1)
        for name in names {
            guard let frame = chrome[name], frame.width > 1, frame.height > 1 else {
                throw PrototypeError("\(context): \(name) frame was not reported")
            }
            guard area.contains(frame) else {
                throw PrototypeError("\(context): \(name) \(frame) falls outside the window \(bounds)")
            }
        }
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
        guard abs(current.width - frame.width) < 1, abs(current.height - frame.height) < 1 else {
            throw PrototypeError("\(design.rawValue) rewrapped the passage during \(operation): \(frame.size) → \(current.size); scroll=\(scroll.bounds), clip=\(scroll.contentView.bounds), style=\(scroll.scrollerStyle.rawValue)")
        }
    }

    private static func settle(_ view: NSView) async throws {
        for _ in 0..<5 {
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
