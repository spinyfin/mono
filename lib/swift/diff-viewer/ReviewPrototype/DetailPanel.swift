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
            Text(state.passage.title).font(.system(size: ReviewStyle.headingSize, weight: .semibold))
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
                    state.depth = DetailDepth(rawValue: max(0, state.depth.rawValue - 1)) ?? .explanation
                }.disabled(state.depth == .explanation)
                Spacer()
                Button(state.depth == .context ? "Back to why" : "Go deeper →") {
                    state.depth = DetailDepth(rawValue: (state.depth.rawValue + 1) % DetailDepth.allCases.count) ?? .explanation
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

    @ViewBuilder private var content: some View {
        if state.depth == .explanation {
            ScrollView {
                VStack(alignment: .leading, spacing: 18) {
                    Text("WHAT CHANGED & WHY").font(.system(size: 10, weight: .bold)).tracking(1)
                        .foregroundStyle(ReviewStyle.accent)
                    Text(state.passage.explanation).font(.system(size: ReviewStyle.bodySize)).lineSpacing(ReviewStyle.leading).textSelection(.enabled)
                    Button { state.comment(on: "Narrative · \(state.passage.title)") } label: {
                        Label("Comment on this explanation", systemImage: "text.bubble")
                    }.buttonStyle(.plain).font(.system(size: 12)).foregroundStyle(ReviewStyle.accent)
                    Label(state.passage.path, systemImage: "doc.text")
                        .font(.system(size: 11, design: .monospaced)).foregroundStyle(.secondary)
                    Button { state.depth = .keyLines } label: {
                        Label("Show the key lines", systemImage: "chevron.left.forwardslash.chevron.right")
                    }.buttonStyle(.bordered)
                    if !state.currentThreads.isEmpty {
                        Button("\(state.currentThreads.count) replies · open conversation") {
                            state.feedbackAnchor = state.currentThreads.last?.anchor
                        }.font(.system(size: 12))
                    }
                }.frame(maxWidth: .infinity, alignment: .leading).padding(22)
            }
        } else {
            VStack(alignment: .leading, spacing: 0) {
                if state.depth == .context {
                    ScrollView {
                        VStack(alignment: .leading, spacing: 10) {
                            Text("HOW THE SURROUNDING CODE FITS").font(.system(size: 10, weight: .bold))
                                .foregroundStyle(ReviewStyle.accent)
                            Text(state.passage.context).font(.system(size: ReviewStyle.bodySize)).lineSpacing(ReviewStyle.leading).textSelection(.enabled)
                            Button("Comment on this context") {
                                state.comment(on: "Context · \(state.passage.title)")
                            }.buttonStyle(.plain).font(.system(size: 11)).foregroundStyle(ReviewStyle.accent)
                        }.padding(18)
                    }.frame(maxHeight: .infinity)
                } else {
                    Text(state.passage.summary).font(.system(size: 13)).padding(14)
                }
                HStack {
                    Text(state.depth == .keyLines ? "Key excerpt · original line numbers" : "Complete file patch · unchanged context from the patch")
                        .font(.system(size: 10)).foregroundStyle(.secondary)
                    Spacer()
                    Button { state.linePickerOpen.toggle() } label: { Label("Comment on line", systemImage: "plus.bubble") }
                        .font(.system(size: 11)).buttonStyle(.plain)
                }.padding(.horizontal, 14).padding(.bottom, 10)
                DiffView(document: state.depth == .keyLines
                         ? state.sample.keyLines[state.passage.id] ?? state.fileDocument : state.fileDocument,
                         theme: colorScheme == .dark ? .dark : .light,
                         highlighter: ReviewStyle.highlighter)
                    .frame(minHeight: 0, maxHeight: .infinity)
                    .overlay {
                        if state.linePickerOpen { LinePicker(state: state) }
                    }
            }
        }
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
                            state.comment(onCode: state.currentPath, side: line.side,
                                          line: line.number, text: line.text)
                        } label: {
                            let commented = state.hasComment(on: state.currentPath, side: line.side, line: line.number)
                            HStack(alignment: .top) {
                                Text("\(line.side == .old ? "old" : "new") \(line.number)")
                                    .frame(width: 72, alignment: .trailing)
                                    .foregroundStyle(.secondary)
                                Text(line.text).lineLimit(2).frame(maxWidth: .infinity, alignment: .leading)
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

    private var lines: [(side: DiffSide, number: Int, text: String)] {
        let document = state.fileDocument
        return document.files.flatMap { $0.hunks.flatMap(\.lines) }.compactMap { line in
            let text = document.text(in: line.byteRange) ?? ""
            let side: DiffSide = line.kind == .deletion ? .old : .new
            guard let number = line.kind == .deletion ? line.oldLineNumber : line.newLineNumber else { return nil }
            guard search.isEmpty || text.localizedCaseInsensitiveContains(search) || String(number).contains(search) else { return nil }
            return (side, number, text)
        }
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
