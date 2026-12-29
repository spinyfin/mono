import CoreGraphics
import Foundation
import ImageIO
import SwiftUI

/// A bitmap decoded once, off the main thread, and no larger than asked for.
struct DecodedImage: View {
    let data: Data
    let maxPixelSize: Int
    @State private var image: CGImage?
    @State private var failed = false

    var body: some View {
        Group {
            if let image {
                Image(decorative: image, scale: 1)
                    .resizable()
                    .scaledToFit()
            } else if failed {
                Image(systemName: "photo.badge.exclamationmark")
                    .foregroundStyle(.secondary)
            } else {
                ProgressView()
            }
        }
        .task {
            let data = data
            let size = maxPixelSize
            image = await Task.detached { Self.decode(data, maxPixelSize: size) }.value
            failed = image == nil
        }
    }

    nonisolated static func decode(_ data: Data, maxPixelSize: Int) -> CGImage? {
        guard let source = CGImageSourceCreateWithData(data as CFData, nil) else { return nil }
        let options: [CFString: Any] = [
            kCGImageSourceCreateThumbnailFromImageAlways: true,
            // Photos are stored sideways with an orientation tag.
            kCGImageSourceCreateThumbnailWithTransform: true,
            kCGImageSourceThumbnailMaxPixelSize: maxPixelSize,
        ]
        return CGImageSourceCreateThumbnailAtIndex(source, 0, options as CFDictionary)
    }
}

struct ChatImagePreview: Identifiable {
    let id = UUID()
    let data: Data
}

/// One image on the whole screen, with pinch and double-tap to zoom.
struct ChatImagePreviewSheet: View {
    let preview: ChatImagePreview
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            ZoomableImageView(data: preview.data)
                .toolbar {
                    ToolbarItem(placement: .confirmationAction) {
                        Button("Done") { dismiss() }
                    }
                }
        }
    }
}

extension View {
    func chatImagePreview(_ preview: Binding<ChatImagePreview?>) -> some View {
        #if os(iOS)
        fullScreenCover(item: preview) { ChatImagePreviewSheet(preview: $0) }
        #else
        sheet(item: preview) { ChatImagePreviewSheet(preview: $0) }
        #endif
    }
}
