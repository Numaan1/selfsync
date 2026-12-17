// SPDX-License-Identifier: GPL-2.0-or-later
//
// CoverArtwork: reads embedded artwork via AVFoundation, downscales to at most
// 1000 px on the longest side and re-encodes as JPEG at quality 0.85 in the
// app sandbox (Documents/SelfSync/Covers/<UUID>.jpg). Used by the Add preview
// card; the resulting path is passed through the additive selfsync_run_push_v3 FFI.

import AVFoundation
import UIKit

@MainActor
enum CoverArtwork {
    static let maxPixel: CGFloat = 1000
    static let jpegQuality: CGFloat = 0.85

    private static var coversDir: URL {
        let docs = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask)[0]
        let dir = docs.appendingPathComponent("SelfSync/Covers", isDirectory: true)
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    /// Downscale (never upscale) to <=1000 px on the longest side, flatten onto
    /// white, and encode as JPEG quality 0.85.
    static func downscaleAndEncode(_ image: UIImage) -> Data? {
        let size = image.size
        guard size.width > 0, size.height > 0 else { return nil }
        let longest = max(size.width, size.height)
        let scale = min(1.0, maxPixel / longest)
        let target = CGSize(
            width: max(1, floor(size.width * scale)),
            height: max(1, floor(size.height * scale))
        )
        let format = UIGraphicsImageRendererFormat()
        format.scale = 1
        format.opaque = true
        let renderer = UIGraphicsImageRenderer(size: target, format: format)
        let rendered = renderer.image { ctx in
            UIColor.white.setFill()
            ctx.fill(CGRect(origin: .zero, size: target))
            image.draw(in: CGRect(origin: .zero, size: target))
        }
        return rendered.jpegData(compressionQuality: jpegQuality)
    }

    /// Process raw image bytes (JPEG/PNG/HEIC/…) and write a sandbox JPEG.
    /// Returns the absolute path, or nil on unsupported data.
    static func saveProcessed(data: Data, id: UUID) -> String? {
        guard let image = UIImage(data: data) else { return nil }
        return saveProcessed(image: image, id: id)
    }

    static func saveProcessed(image: UIImage, id: UUID) -> String? {
        guard let jpeg = downscaleAndEncode(image) else { return nil }
        let url = coversDir.appendingPathComponent("\(id.uuidString).jpg")
        do {
            try jpeg.write(to: url, options: .atomic)
            return url.path
        } catch {
            return nil
        }
    }

    /// Read embedded artwork metadata from the source audio file.
    static func embeddedCoverData(from url: URL) async -> Data? {
        let asset = AVURLAsset(url: url)
        guard let metadata = try? await asset.load(.metadata) else { return nil }
        for item in metadata {
            guard item.commonKey == .commonKeyArtwork else { continue }
            if let data = item.value as? Data {
                return data
            }
            if let data = try? await item.load(.dataValue) {
                return data
            }
        }
        return nil
    }

    static func embeddedCoverPath(from url: URL, id: UUID) async -> String? {
        guard let data = await embeddedCoverData(from: url) else { return nil }
        return saveProcessed(data: data, id: id)
    }

    static func delete(_ path: String?) {
        guard let path, !path.isEmpty else { return }
        try? FileManager.default.removeItem(atPath: path)
    }
}
