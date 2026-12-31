import AppKit
import SwiftUI

@MainActor
enum RevisionCapture {
    static func run(samples: [ReviewSample], output: URL) async throws {
        try FileManager.default.createDirectory(at: output, withIntermediateDirectories: true)
        var attachments: [String] = []
        var inventory: [String: [(String, NSBitmapImageRep)]] = [:]
        for design in ReviewDesign.allCases {
            for appearance in ["Light", "Dark"] {
                let state = ReviewState(samples: samples)
                state.design = design
                state.appearance = appearance
                state.open(0)
                var entries: [(String, NSBitmapImageRep)] = []
                for depth in DetailDepth.allCases {
                    state.depth = depth
                    entries.append((depth.title, try await PrototypeCapture.render(
                        state, size: NSSize(width: 1440, height: 1000))))
                }
                let stem = "\(design.id)-\(appearance)"
                let path = output.appendingPathComponent("\(stem).png")
                try PrototypeCapture.write(try PrototypeCapture.sheet(entries, title: stem), to: path)
                attachments.append("\(path.path)\t\(design.id), \(appearance): Explanation & Key lines, File diff, Context. Real prototype in never-presented windows; original-size panels.")
                state.openInventory(onlyUncovered: false)
                inventory[appearance, default: []].append((design.id, try await PrototypeCapture.render(
                    state, size: NSSize(width: 1440, height: 1000))))
            }
        }
        for appearance in ["Light", "Dark"] {
            let path = output.appendingPathComponent("inventory-\(appearance).png")
            try PrototypeCapture.write(try PrototypeCapture.sheet(inventory[appearance]!, title: "All files · \(appearance)"), to: path)
            attachments.append("\(path.path)\tAll files, \(appearance): all four designs. Real prototype in never-presented windows; original-size panels.")
            let state = ReviewState(samples: samples)
            state.appearance = appearance
            let reader = GuideReader(state: state, margin: false, paneBesideGuide: false)
                .background(ReviewStyle.paper)
                .preferredColorScheme(appearance == "Dark" ? .dark : .light)
            let readerPath = output.appendingPathComponent("reader-\(appearance).png")
            try PrototypeCapture.write(try await PrototypeCapture.render(
                reader, size: NSSize(width: 720, height: 950), dark: appearance == "Dark"), to: readerPath)
            let fixture = state.sample.fixture
            let markdown = fixture.introduction + "\n\n" + fixture.passages.map {
                "## \($0.title)\n\n\($0.prose)"
            }.joined(separator: "\n\n")
            let data = try JSONSerialization.data(withJSONObject: ["markdown": markdown, "prototypeImage": readerPath.path])
            try data.write(to: output.appendingPathComponent("typography-\(appearance).json"))
        }
        try (attachments.joined(separator: "\n") + "\n").write(
            to: output.appendingPathComponent("attachments.tsv"), atomically: true, encoding: .utf8)
        print("Captured all three depths and inventory in every design and appearance; typography comparison fixtures written.")
    }
}
