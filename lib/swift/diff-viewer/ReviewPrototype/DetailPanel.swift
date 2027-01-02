import DiffHighlighting
import DiffModel
import DiffViewer
import SwiftUI

enum DetailPresentation {
    case pane
    case overlay
    case margin
}

struct DetailPanel: View {
    @ObservedObject var state: ReviewState
    var presentation: DetailPresentation = .pane
    @Environment(\.colorScheme) private var colorScheme

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack {
                Label(presentation == .margin ? "Margin card" : "Supporting detail", systemImage: "sidebar.right")
                    .font(.system(size: 11, weight: .semibold)).foregroundStyle(ReviewStyle.accent)
                Spacer()
                if presentation != .pane || state.design == .demand {
                    Button { state.closeDetail() } label: {
                        Label(presentation == .margin ? "Close card" : "Back to guide", systemImage: "xmark")
                    }.buttonStyle(.plain).font(.system(size: 11)).keyboardShortcut(.escape, modifiers: [])
                }
            }.padding(18).background(ChromeReporter(state: state, name: "header")).layoutPriority(1)
            HStack {
                Button { state.stepPassage(-1) } label: { Image(systemName: "chevron.left") }
                    .disabled(state.selected == 0)
                Text("Passage \(state.selected + 1) of \(state.sample.fixture.passages.count)")
                    .font(.system(size: 11)).foregroundStyle(.secondary)
                Button { state.stepPassage(1) } label: { Image(systemName: "chevron.right") }
                    .disabled(state.selected == state.sample.fixture.passages.count - 1)
                Spacer()
                Button { state.comment(on: "PR chat · \(state.passage.title)") } label: {
                    Label("Ask", systemImage: "bubble.left.and.bubble.right")
                }
            }.buttonStyle(.plain).padding(.horizontal, 18).layoutPriority(1)
            ReviewMarkdown(source: state.passage.title, size: ReviewStyle.headingSize, weight: .semibold)
                .padding(.horizontal, 18).padding(.vertical, 12).layoutPriority(1)
            HStack(spacing: 4) {
                ForEach(DetailDepth.allCases) { depth in
                    Button { state.depth = depth } label: {
                        Text("\(depth.rawValue + 1)  \(depth.title)")
                            .font(.system(size: 11, weight: state.depth == depth ? .semibold : .regular))
                            .frame(maxWidth: .infinity).padding(.vertical, 8)
                            .background(state.depth == depth ? ReviewStyle.accent.opacity(0.12) : .clear,
                                        in: RoundedRectangle(cornerRadius: 6))
                    }.buttonStyle(.plain)
                }
            }.padding(.horizontal, 14).padding(.bottom, 12).layoutPriority(1)
            Divider()
            content
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            Divider()
            HStack {
                Button("← Shallower") {
                    state.depth = DetailDepth(rawValue: max(0, state.depth.rawValue - 1)) ?? .keyLines
                }.disabled(state.depth == .keyLines)
                Spacer()
                Button(state.depth == .context ? "Back to key lines" : "Go deeper →") {
                    state.depth = DetailDepth(rawValue: (state.depth.rawValue + 1) % DetailDepth.allCases.count) ?? .keyLines
                }
            }.buttonStyle(.plain).font(.system(size: 12)).padding(14).layoutPriority(1)
            if state.feedbackAnchor != nil {
                Divider()
                FeedbackPanel(state: state)
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .top)
        .background(ReviewStyle.surface.opacity(0.6))
    }

    private var content: some View {
        VStack(alignment: .leading, spacing: 0) {
            if state.depth != .fullDiff {
                if state.feedbackAnchor == nil {
                    narrative.fixedSize(horizontal: false, vertical: true)
                } else {
                    ScrollView { narrative }
                        .frame(minHeight: 0, maxHeight: 100)
                }
            }
            HStack {
                Text(state.depth == .keyLines ? "Selected lines · gaps labeled below" : "Complete file patch")
                    .font(.system(size: 10)).foregroundStyle(.secondary)
                Spacer()
                DiffModePicker(state: state)
                Button { state.linePickerOpen.toggle() } label: { Label("Comment on line", systemImage: "plus.bubble") }
                    .font(.system(size: 11)).buttonStyle(.plain)
            }.padding(.horizontal, 14).padding(.vertical, 8)
            AnnotatedDiff(document: state.depth == .keyLines ? state.keyDocument : state.fileDocument,
                          sample: state.sample, theme: colorScheme == .dark ? .dark : .light,
                          mode: state.diffMode, highlighter: state.highlighter)
                .frame(minHeight: 0, maxHeight: .infinity)
                .background(ChromeReporter(state: state, name: "code"))
                .overlay {
                    if state.linePickerOpen { LinePicker(state: state) }
                }
        }
    }

    private var narrative: some View {
        VStack(alignment: .leading, spacing: 10) {
            ReviewMarkdown(source: state.depth == .context ? state.passage.context : state.passage.explanation)
            Button(state.depth == .context ? "Comment on this context" : "Comment on this explanation") {
                state.comment(on: "Narrative · \(state.passage.title)")
            }.buttonStyle(.plain).font(.system(size: 11)).foregroundStyle(ReviewStyle.accent)
        }
        .padding(18)
        .background(ChromeReporter(state: state, name: "explanation"))
    }

}

struct DiffModePicker: View {
    @ObservedObject var state: ReviewState
    var body: some View {
        Picker("Diff layout", selection: $state.diffMode) {
            Text("Unified").tag(DiffMode.unified)
            Text("Side by side").tag(DiffMode.sideBySide)
        }.labelsHidden().frame(width: 116)
            .help("Hover dotted names for explanations. Click to pin, or focus code and press A then Return. Escape closes.")
    }
}

struct LinePicker: View {
    @ObservedObject var state: ReviewState
    @State private var search = ""

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack {
                Text("Choose an exact line to comment on").font(.system(size: 12, weight: .semibold))
                Spacer()
                Button("Close") { state.linePickerOpen = false }.buttonStyle(.plain)
            }
            TextField("Find code or a line number", text: $search).textFieldStyle(.roundedBorder)
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 3) {
                    ForEach(Array(lines.enumerated()), id: \.offset) { _, line in
                        Button {
                            state.comment(onCode: line.path, side: line.side,
                                          line: line.number, text: line.text)
                        } label: {
                            let commented = state.hasComment(on: line.path, side: line.side, line: line.number)
                            HStack(alignment: .top) {
                                Text("\(line.side == .old ? "old" : "new") \(line.number)")
                                    .frame(width: 72, alignment: .trailing)
                                    .foregroundStyle(.secondary)
                                VStack(alignment: .leading) {
                                    Text(line.path).foregroundStyle(.secondary)
                                    Text(line.text).lineLimit(2)
                                }.frame(maxWidth: .infinity, alignment: .leading)
                                if commented {
                                    Image(systemName: "text.bubble.fill").foregroundStyle(ReviewStyle.accent)
                                }
                            }.font(.system(size: 11, design: .monospaced)).padding(6)
                                .background(ReviewStyle.accent.opacity(commented ? 0.16 : 0.06),
                                            in: RoundedRectangle(cornerRadius: 4))
                        }.buttonStyle(.plain)
                    }
                    if lines.isEmpty { Text("No matching lines").foregroundStyle(.secondary) }
                }
            }
        }.padding(14).background(ReviewStyle.paper).overlay(Rectangle().stroke(.quaternary))
    }

    private var lines: [(path: String, side: DiffSide, number: Int, text: String)] {
        let document = state.commentDocument
        return document.files.flatMap { file in file.hunks.flatMap(\.lines).compactMap { line in
            let text = document.text(in: line.byteRange) ?? ""
            let side: DiffSide = line.kind == .deletion ? .old : .new
            guard let number = line.kind == .deletion ? line.oldLineNumber : line.newLineNumber else { return nil }
            guard search.isEmpty || text.localizedCaseInsensitiveContains(search) || String(number).contains(search) else { return nil }
            return (file.id.newPath ?? file.id.oldPath ?? "", side, number, text)
        } }
    }
}

struct ChromeReporter: View {
    @ObservedObject var state: ReviewState
    let name: String

    var body: some View {
        GeometryReader { proxy in
            let frame = proxy.frame(in: .named("review"))
            Color.clear
                .onAppear { state.chromeFrameObserver?(name, frame) }
                .onChange(of: frame) { _, newFrame in
                    state.chromeFrameObserver?(name, newFrame)
                }
        }
    }
}
