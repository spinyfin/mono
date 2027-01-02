import AppKit
import DiffHighlighting
import DiffModel
import DiffViewer

/// Records successful complete-file requests made by the mounted viewer itself.
/// A hunk-only result cannot satisfy this evidence, even if it has some colours.
actor HighlightAudit: SyntaxHighlighting {
    private let highlighter = DiffHighlighter()
    private var accepted: Set<Data> = []

    func highlights(document: DiffDocument, file id: DiffFileID, oldContents: Data?,
                    newContents: Data?, language: String) async throws -> DiffSyntaxHighlights {
        let result = try await highlighter.highlights(document: document, file: id,
            oldContents: oldContents, newContents: newContents, language: language)
        if let file = document.files.first(where: { $0.id == id }),
           (id.oldPath == nil || oldContents != nil && result.oldStatus == .highlighted),
           (id.newPath == nil || newContents != nil && result.newStatus == .highlighted) {
            accepted.insert(Data(document.bytes[file.rawByteRange]))
        }
        return result
    }

    func complete(_ document: DiffDocument) -> Bool {
        document.files.allSatisfy { accepted.contains(Data(document.bytes[$0.rawByteRange])) }
    }
}

@MainActor
enum AnnotationVerification {
    static func run(samples: [ReviewSample]) async throws {
        let highlighter = FullFileHighlighter()
        var filesChecked = 0
        var namesChecked = 0
        for sample in samples {
            let complete = try sample.originals.complete(sample.document)
            try FixtureVerification.sourceBlobs(complete, original: sample.document)
            for document in [complete] + Array(sample.keyLines.values) {
                for file in document.files {
                    let path = file.id.newPath ?? file.id.oldPath ?? ""
                    let language = URL(fileURLWithPath: path).pathExtension
                    guard HighlightLanguage(name: language) != nil else { continue }
                    let result = try await highlighter.highlights(document: document, file: file.id,
                        oldContents: document.fullContent(for: file, side: .old),
                        newContents: document.fullContent(for: file, side: .new), language: language)
                    try require(file.id.oldPath == nil || result.oldStatus == .highlighted, "Old side lacks whole-file colour: \(path)")
                    try require(file.id.newPath == nil || result.newStatus == .highlighted, "New side lacks whole-file colour: \(path)")
                    filesChecked += 1
                }
            }
            for name in sample.fixture.annotations {
                let definition = name.definition
                try require(sample.sources.line(path: definition.path, number: definition.line) == definition.text,
                            "Unverified name definition: \(name.name)")
                try require(!name.value.isEmpty && !name.meaning.isEmpty, "Incomplete explanation")
                let marks = sample.keyLines.values.flatMap { name.marks(in: $0) }
                try require(!marks.isEmpty, "Name is absent from every key excerpt: \(name.name)")
                namesChecked += 1
            }
            for passage in sample.fixture.passages {
                guard let key = sample.keyLines[passage.id] else { throw PrototypeError("Missing excerpt") }
                try require(sample.annotations[key.snapshotID]?.isEmpty == false, "Passage has no explained names: \(passage.id)")
            }
        }
        try placement()
        try await interactions(samples: samples)
        print("PASS: \(filesChecked) supported full-file/excerpt projections; \(namesChecked) grounded names; delayed hover, pinning, dismissal and card bounds")
    }

    private static func placement() throws {
        for flipped in [true, false] {
            for x: CGFloat in [0, 370, 730] {
                for y: CGFloat in [12, 180, 560] {
                    let bounds = CGRect(x: 0, y: 0, width: 760, height: 600)
                    let name = CGRect(x: x, y: y, width: 30, height: 18)
                    guard let frame = AnnotationDiffHost.cardFrame(name: name, bounds: bounds,
                        size: CGSize(width: 360, height: 220), flipped: flipped) else { throw PrototypeError("No card placement") }
                    try require(bounds.contains(frame) && !frame.intersects(name), "Card covers name or leaves window")
                }
            }
        }
    }

    private static func interactions(samples: [ReviewSample]) async throws {
        _ = NSApplication.shared.perform(NSSelectorFromString("accessibilitySetValue:forAttribute:"),
                                         with: NSNumber(value: true), with: "AXEnhancedUserInterface")
        defer {
            _ = NSApplication.shared.perform(NSSelectorFromString("accessibilitySetValue:forAttribute:"),
                                             with: NSNumber(value: false), with: "AXEnhancedUserInterface")
        }
        for mode in [DiffMode.unified, .sideBySide] {
            let state = ReviewState(samples: samples)
            state.open(1)
            state.diffMode = mode
            let window = PrototypeDelegate.makeWindow(state: state)
            defer { window.contentView = nil; window.close() }
            guard let root = window.contentView else { throw PrototypeError("Missing test window") }
            try await settle(root)
            guard let host = hosts(root).first else { throw PrototypeError("Missing annotation host") }
            let target = try activate("consecutiveFailureThreshold", in: host)
            try require(host.pinned && host.card != nil, "Keyboard activation did not pin")
            try await Task.sleep(for: .milliseconds(600))
            root.layoutSubtreeIfNeeded()
            try checkCard(host, target: target, root: root)
            host.dismiss()
            try mouse(.mouseMoved, host: host, target: target)
            try require(host.card == nil, "Hover card opened without a delay")
            try await Task.sleep(for: .milliseconds(450))
            try require(host.card != nil && !host.pinned, "Delayed hover did not open")
            try mouse(.leftMouseDown, host: host, target: target)
            try mouse(.leftMouseUp, host: host, target: target)
            try require(host.pinned, "Click did not pin")
            host.receive(.hoverExited(target))
            try require(host.card != nil, "Pinned card disappeared when pointer left")
            guard let escape = NSEvent.keyEvent(with: .keyDown, location: .zero, modifierFlags: [], timestamp: 0,
                windowNumber: window.windowNumber, context: nil, characters: "\u{1b}", charactersIgnoringModifiers: "\u{1b}",
                isARepeat: false, keyCode: 53) else { throw PrototypeError("Cannot make Escape") }
            _ = host.handle(escape)
            try require(host.card == nil, "Escape left a card open")
            host.show(target, pinned: true)
            host.diff.scroll(by: CGPoint(x: 0, y: 20))
            try require(host.card == nil, "Scrolling left a stale card")
            host.show(target, pinned: true)
            guard let outside = NSEvent.mouseEvent(with: .leftMouseDown, location: .zero, modifierFlags: [], timestamp: 0,
                windowNumber: window.windowNumber, context: nil, eventNumber: 0, clickCount: 1, pressure: 1) else {
                throw PrototypeError("Cannot make outside click")
            }
            _ = host.handle(outside)
            try require(host.card == nil, "Outside click left a pinned card")
            host.receive(.hoverEntered(target))
            host.receive(.hoverExited(target))
            try await Task.sleep(for: .milliseconds(400))
            try require(host.card == nil, "Cancelled hover reopened")
            // Reuse one mounted host across documents and across appearances.
            state.chooseSample(0)
            state.open(0)
            state.appearance = "Dark"
            try await settle(root)
            try require(host.card == nil, "Sample change left a stale card")
        }
    }

    static func hosts(_ view: NSView) -> [AnnotationDiffHost] {
        (view as? AnnotationDiffHost).map { [$0] } ?? view.subviews.flatMap(hosts)
    }

    static func activate(_ id: String, in host: AnnotationDiffHost) throws -> DiffAnnotationTarget {
        var attempts: [String] = []
        for _ in host.diff.annotations {
            host.diff.showNextAnnotation(nil)
            host.diff.activateAnnotation(nil)
            if let target = host.target, target.id == id { return target }
            attempts.append(host.target?.id ?? "none")
        }
        throw PrototypeError("Cannot activate \(id): attempts=\(attempts), viewport=\(host.diff.bounds), root=\(String(describing: host.window?.contentView?.bounds))")
    }

    private static func checkCard(_ host: AnnotationDiffHost, target: DiffAnnotationTarget, root: NSView) throws {
        guard let card = host.card else { throw PrototypeError("No card") }
        let name = root.convert(target.rect, from: host.diff)
        try require(card.frame.height > 100 && root.bounds.contains(card.frame) && !card.frame.intersects(name),
                    "Live card is empty, covers name or leaves window")
        let text = accessibilityText(card)
        try require(text.contains("3 by default") && text.contains("successful check resets")
                    && text.contains("EngineProcessController.swift:15"), "Card text is missing from accessibility: \(text)")
    }

    private static func accessibilityText(_ node: NSObject) -> String {
        let own = ["accessibilityLabel", "accessibilityValue"].compactMap {
            HeadingVerification.property($0, of: node) as? String
        }.joined(separator: " ")
        let children = HeadingVerification.property("accessibilityChildren", of: node) as? [NSObject] ?? []
        return own + " " + children.map(accessibilityText).joined(separator: " ")
    }

    private static func mouse(_ type: NSEvent.EventType, host: AnnotationDiffHost, target: DiffAnnotationTarget) throws {
        let point = host.diff.convert(CGPoint(x: target.rect.midX, y: target.rect.midY), to: nil)
        guard let event = NSEvent.mouseEvent(with: type, location: point, modifierFlags: [], timestamp: 0,
            windowNumber: host.window?.windowNumber ?? 0, context: nil, eventNumber: 0, clickCount: 1, pressure: 1) else {
            throw PrototypeError("Cannot make pointer event")
        }
        switch type {
        case .leftMouseDown: host.diff.canvas.mouseDown(with: event)
        case .leftMouseUp: host.diff.canvas.mouseUp(with: event)
        default: host.diff.canvas.mouseMoved(with: event)
        }
    }

    private static func settle(_ host: NSView) async throws {
        let deadline = ContinuousClock.now + .seconds(20)
        for _ in 0..<4 { try await Task.sleep(for: .milliseconds(80)); host.layoutSubtreeIfNeeded() }
        while !LiveDiffVerification.diffs(host).allSatisfy(\.isSettled) {
            guard ContinuousClock.now < deadline else { throw PrototypeError("Annotation view did not settle") }
            try await Task.sleep(for: .milliseconds(50))
            host.layoutSubtreeIfNeeded()
        }
    }

    private static func require(_ condition: Bool, _ message: String) throws {
        guard condition else { throw PrototypeError(message) }
    }
}
