import AppKit
import DiffHighlighting
import SwiftUI

enum ReviewStyle {
    // Matches BossMarkdownStyle's editorial system body, leading and measure.
    static let bodySize = NSFont.preferredFont(forTextStyle: .body).pointSize * 1.12
    static let headingSize = bodySize * 1.30
    // Boss MarkdownDocumentMeasure.proseContent: 720 minus two 40pt insets.
    static let proseWidth: CGFloat = 640
    static let highlighter = DiffHighlighter()
    static let leading: CGFloat = bodySize * 0.47
    static let accent = Color(red: 0.08, green: 0.48, blue: 0.47)
    static let paper = Color(nsColor: .textBackgroundColor)
    static let surface = Color(nsColor: .windowBackgroundColor)
    static let guideInset: CGFloat = 28
    @MainActor static var guidePaneWidth: CGFloat {
        // Legacy scrollbars consume width; opening detail must preserve the
        // same prose measure whether scrollbars overlay the guide or not.
        NSScrollView.frameSize(forContentSize: NSSize(width: proseWidth + guideInset * 2, height: 1),
            horizontalScrollerClass: nil, verticalScrollerClass: NSScroller.self, borderType: .noBorder,
            controlSize: .regular, scrollerStyle: NSScroller.preferredScrollerStyle).width
    }
    static let minimumDetailWidth: CGFloat = 440
    @MainActor static var splitWidth: CGFloat { guidePaneWidth + minimumDetailWidth + 1 }
    static let marginCardHeight: CGFloat = 720
}

struct ReviewScreen: View {
    @ObservedObject var state: ReviewState

    var body: some View {
        GeometryReader { geometry in
            let compact = geometry.size.width < 1_080
            let marginWide = geometry.size.width >= ReviewStyle.splitWidth + ReviewStyle.guideInset
            let followWide = geometry.size.width >= ReviewStyle.splitWidth
            let demandWide = geometry.size.width >= ReviewStyle.splitWidth
            let overlayLayout = (state.design == .margin && !marginWide)
                || (state.design == .follow && !followWide)
                || (state.design == .demand && !demandWide)
            let paneBesideGuide = (state.design == .follow && followWide)
                || (state.design == .demand && demandWide && state.detailOpen)
            VStack(spacing: 0) {
                controls(narrow: compact)
                Divider()
                header
                Divider()
                ZStack(alignment: .trailing) {
                    HStack(spacing: 0) {
                        GuideReader(state: state, margin: state.design == .margin && marginWide,
                                    paneBesideGuide: paneBesideGuide,
                                    marginWidth: geometry.size.width - ReviewStyle.guidePaneWidth - ReviewStyle.guideInset)
                            .frame(width: paneBesideGuide ? ReviewStyle.guidePaneWidth : nil)
                            .background(ChromeReporter(state: state, name: "guide-pane"))
                        if state.design == .follow && followWide {
                            Divider()
                            DetailPanel(state: state)
                                .background(ChromeReporter(state: state, name: "detail-pane"))
                        }
                        if state.design == .demand && demandWide && state.detailOpen {
                            Divider()
                            DetailPanel(state: state)
                                .background(ChromeReporter(state: state, name: "detail-pane"))
                                .transition(.move(edge: .trailing).combined(with: .opacity))
                        }
                    }
                    if state.showsOverlay(narrow: overlayLayout) {
                        Color.black.opacity(0.12)
                            .onTapGesture { state.closeDetail() }
                        DetailPanel(state: state, presentation: .overlay)
                            .frame(width: compact ? geometry.size.width - 24
                                   : min(610, geometry.size.width * 0.46))
                            .frame(maxHeight: .infinity, alignment: .top)
                            .background(ReviewStyle.paper)
                            .clipShape(RoundedRectangle(cornerRadius: 14))
                            .overlay(RoundedRectangle(cornerRadius: 14).stroke(.quaternary))
                            .shadow(color: .black.opacity(0.15), radius: 16, x: -4, y: 5)
                            .padding(12)
                    }
                    if state.inventoryOpen { ChangeInventory(state: state).padding(12) }
                }
                Divider()
                HStack {
                    Label("Local prototype · canned replies · nothing is sent", systemImage: "flask")
                    Spacer()
                    Text(state.design.hint).lineLimit(1)
                }
                .font(.system(size: 11)).foregroundStyle(.secondary).padding(.horizontal, 20).padding(.vertical, 8)
            }
            .background(ReviewStyle.paper)
            .coordinateSpace(.named("review"))
        }
        .tint(ReviewStyle.accent)
        .preferredColorScheme(state.appearance == "Dark" ? .dark : .light)
    }

    private func controls(narrow: Bool) -> some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                Label("REVIEW LAB", systemImage: "square.split.2x1")
                    .font(.system(size: 12, weight: .bold)).tracking(1.2).foregroundStyle(ReviewStyle.accent)
                Spacer()
                Picker("Sample PR", selection: Binding(get: { state.sampleIndex }, set: state.chooseSample)) {
                    ForEach(state.samples.indices, id: \.self) { index in
                        let sample = state.samples[index]
                        Text(verbatim: "\(sample.fixture.size) · #\(sample.id) · \(sample.paths.count) files").tag(index)
                    }
                }.labelsHidden().frame(width: 245)
                Picker("Appearance", selection: $state.appearance) {
                    Text("Light").tag("Light")
                    Text("Dark").tag("Dark")
                }.labelsHidden().frame(width: 85)
            }
            HStack {
                Picker("Design", selection: $state.design) {
                    ForEach(ReviewDesign.allCases) { design in Text(design.rawValue).tag(design) }
                }.pickerStyle(.segmented).frame(maxWidth: narrow ? .infinity : 650)
                if !narrow { Spacer() }
                Button { state.openInventory(onlyUncovered: false) } label: {
                    Label("All \(state.sample.paths.count) files", systemImage: "square.stack.3d.up")
                }.buttonStyle(.bordered)
            }
        }
        .padding(.horizontal, 22).padding(.vertical, 14).background(ReviewStyle.surface)
        .onChange(of: state.design) { _, _ in
            state.detailOpen = false
            state.detailDismissed = false
            state.feedbackAnchor = nil
            state.feedbackLocation = nil
        }
    }

    private var header: some View {
        HStack(alignment: .center, spacing: 20) {
            VStack(alignment: .leading, spacing: 7) {
                Text(verbatim: "MERGED PR #\(state.sample.id)  /  REVIEW GUIDE")
                    .font(.system(size: 10, weight: .semibold)).tracking(1).foregroundStyle(.secondary)
                ReviewMarkdown(source: state.sample.fixture.title, size: ReviewStyle.headingSize, weight: .semibold)
                    .fixedSize(horizontal: false, vertical: true)
            }
            Spacer(minLength: 0)
            Button { state.openInventory(onlyUncovered: true) } label: {
                VStack(alignment: .trailing, spacing: 4) {
                    Text("\(state.sample.uncovered.count) \(state.sample.uncovered.count == 1 ? "file" : "files") beyond the guide")
                        .font(.system(size: 12, weight: .medium))
                    Text("Browse every change →").font(.system(size: 11)).foregroundStyle(.secondary)
                }
            }.buttonStyle(.plain)
        }.padding(.horizontal, 24).padding(.vertical, 18)
    }
}

struct GuideReader: View {
    @ObservedObject var state: ReviewState
    let margin: Bool
    let paneBesideGuide: Bool
    var marginWidth: CGFloat = ReviewStyle.minimumDetailWidth
    @State private var viewportHeight: CGFloat = 0

    private let introductionID = "guide-introduction"

    var body: some View {
        ScrollViewReader { reader in
            ScrollView {
                VStack(alignment: .leading, spacing: 24) {
                    VStack(alignment: .leading, spacing: 14) {
                        Text("Start with the problem").font(.system(size: 12, weight: .semibold)).foregroundStyle(ReviewStyle.accent)
                        prose(state.sample.fixture.introduction)
                    }
                    .frame(maxWidth: ReviewStyle.proseWidth, alignment: .leading)
                    .id(introductionID)
                    .background(frameReporter(index: -1))
                    ForEach(Array(state.sample.fixture.passages.enumerated()), id: \.element.id) { index, passage in
                        HStack(alignment: .top, spacing: ReviewStyle.guideInset) {
                            passageView(passage, index: index)
                                .frame(width: margin ? ReviewStyle.proseWidth : nil)
                                .frame(maxWidth: ReviewStyle.proseWidth, alignment: .leading)
                            if margin {
                                marginCard(passage, index: index)
                            }
                        }
                        .id(passage.id)
                        .zIndex(state.design == .margin && state.detailOpen && state.selected == index ? 1 : 0)
                    }
                    Button { state.openInventory(onlyUncovered: true) } label: {
                        Label("Continue with \(state.sample.uncovered.count) files beyond this guide", systemImage: "arrow.right.circle")
                    }.buttonStyle(.bordered).padding(.vertical, 10)
                    ReviewMarkdown(source: state.sample.fixture.guideSource, size: 11, leading: 3)
                        .foregroundStyle(.secondary).frame(maxWidth: ReviewStyle.proseWidth, alignment: .leading)
                    if margin && state.detailOpen {
                        Color.clear.frame(height: ReviewStyle.marginCardHeight)
                            .accessibilityHidden(true)
                    }
                }
                .frame(maxWidth: margin ? .infinity : ReviewStyle.proseWidth, alignment: .leading)
                .padding(.horizontal, ReviewStyle.guideInset).padding(.vertical, 32)
                .frame(maxWidth: .infinity, alignment: .center)
            }
            .coordinateSpace(.named("guide"))
            .onGeometryChange(for: CGFloat.self, of: { $0.size.height }) { viewportHeight = $0 }
            .onChange(of: state.sampleIndex) { _, _ in
                reader.scrollTo(introductionID, anchor: .top)
            }
            .onAppear {
                if let request = state.revealRequest, paneBesideGuide || margin {
                    reader.scrollTo(request.passage, anchor: .top)
                }
            }
            .onChange(of: state.revealRequest) { _, request in
                guard let request, paneBesideGuide || margin else { return }
                withAnimation(.easeInOut(duration: 0.2)) {
                    reader.scrollTo(request.passage, anchor: .top)
                }
            }
        }
    }

    private func frameReporter(index: Int) -> some View {
        GeometryReader { proxy in
            let frame = proxy.frame(in: .named("guide"))
            Color.clear
                .onAppear { state.passageFrameObserver?(index, frame) }
                .onChange(of: frame) { _, newFrame in
                    state.passageFrameObserver?(index, newFrame)
                }
        }
    }

    private func prose(_ text: String) -> some View {
        ReviewMarkdown(source: text)
    }

    private func passageView(_ passage: Passage, index: Int) -> some View {
        VStack(alignment: .leading, spacing: 16) {
            PassageHeading(state: state, passage: passage, index: index)
            prose(passage.prose)
                .accessibilityIdentifier("passage-body-\(index)")
            HStack(spacing: 16) {
                Button {
                    withAnimation(.easeInOut(duration: 0.2)) { state.openFromGuide(index) }
                } label: {
                    Label(state.design == .follow ? "Follow this passage" : "Explore this change", systemImage: "arrow.up.right.square")
                }
                Button {
                    state.openFromGuide(index)
                    state.comment(on: "Guide · \(passage.title)")
                } label: { Label("Comment", systemImage: "text.bubble") }
                if let thread = state.passageThreads(passage.id).last {
                    Button("View conversation") {
                        state.openConversation(thread)
                    }
                }
            }.font(.system(size: 12)).buttonStyle(.plain).foregroundStyle(ReviewStyle.accent)
            Divider().padding(.top, 6)
        }
        .padding(.leading, 12)
        .background(frameReporter(index: index))
        .overlay(alignment: .leading) {
            let active = state.showsDetail || (state.design == .follow && paneBesideGuide)
            if active && state.selected == index {
                RoundedRectangle(cornerRadius: 2).fill(ReviewStyle.accent).frame(width: 3)
            }
        }
    }

    private func marginCard(_ passage: Passage, index: Int) -> some View {
        let expanded = state.detailOpen && state.selected == index
        return Button { state.openFromGuide(index) } label: {
            VStack(alignment: .leading, spacing: 9) {
                Text("CHANGE \(index + 1)").font(.system(size: 10, weight: .bold)).tracking(1)
                    .foregroundStyle(ReviewStyle.accent)
                ReviewMarkdown(source: passage.summary, size: 13, weight: .medium, leading: 3, selectable: false)
                Text("Explanation & key lines → file diff → context").font(.system(size: 10)).foregroundStyle(.secondary)
            }
            .frame(maxWidth: .infinity, alignment: .leading).padding(14)
            .background(ReviewStyle.accent.opacity(0.07), in: RoundedRectangle(cornerRadius: 10))
            .overlay(RoundedRectangle(cornerRadius: 10).stroke(ReviewStyle.accent.opacity(0.16)))
        }
        .buttonStyle(.plain)
        .opacity(expanded ? 0 : 1)
        .allowsHitTesting(!expanded)
        .overlay(alignment: .topLeading) {
            if expanded {
                GeometryReader { proxy in
                    let top = proxy.frame(in: .named("guide")).minY
                    let height = min(ReviewStyle.marginCardHeight, viewportHeight)
                    let shift = top >= 0 ? max(-top, min(0, viewportHeight - top - height - 8)) : 0
                    DetailPanel(state: state, presentation: .margin)
                        .frame(width: marginWidth, height: height, alignment: .top)
                        .background(ReviewStyle.paper)
                        .clipShape(RoundedRectangle(cornerRadius: 12))
                        .overlay(RoundedRectangle(cornerRadius: 12).stroke(.quaternary))
                        .shadow(color: .black.opacity(0.18), radius: 18, x: 0, y: 8)
                        .background(ChromeReporter(state: state, name: "card"))
                        .offset(y: shift)
                }
            }
        }
        .frame(width: marginWidth, alignment: .topLeading)
        .padding(.top, 4)
    }
}
