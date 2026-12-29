import SwiftUI

/// A decoded image with pinch-to-zoom (1x–5x) and double-tap (2.5x).
struct ZoomableImageView: View {
    let data: Data
    var maxPixelSize: Int = 4096

    @State private var scale: CGFloat = 1
    @GestureState private var pinch: CGFloat = 1

    var body: some View {
        GeometryReader { geometry in
            ScrollView([.horizontal, .vertical]) {
                DecodedImage(data: data, maxPixelSize: maxPixelSize)
                    .frame(
                        width: geometry.size.width * Self.clamped(scale * pinch),
                        height: geometry.size.height * Self.clamped(scale * pinch)
                    )
                    .onTapGesture(count: 2) {
                        withAnimation(.easeInOut(duration: 0.2)) {
                            scale = scale > 1 ? 1 : 2.5
                        }
                    }
            }
            .scrollDisabled(scale * pinch <= 1)
            .gesture(
                MagnifyGesture()
                    .updating($pinch) { value, state, _ in state = value.magnification }
                    .onEnded { value in scale = Self.clamped(scale * value.magnification) }
            )
        }
    }

    private static func clamped(_ value: CGFloat) -> CGFloat {
        min(max(value, 1), 5)
    }
}
