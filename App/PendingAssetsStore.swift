// SPDX-License-Identifier: GPL-2.0-or-later
//
// Store for pending-assets.plist — maps AssetID to asset details for resume.
// Rust persists this before FinishedSyncingMetadata and removes it after SyncFinished.
// Swift reads it to enable/disable the "Finish pending" button.
//
// File paths are stored RELATIVE to the Documents directory (the app container UUID
// changes on every install) and resolved at runtime.

import Foundation

enum PendingAssetsStore {
    static let directoryName = "SelfSync"
    static let fileName = "pending-assets.plist"
    static let legacyPushFileName = "pending-push.plist"
    static let convertedFileName = "source.m4a"

    private static var documents: URL {
        FileManager.default.urls(for: .documentDirectory, in: .userDomainMask)[0]
    }

    static var directory: URL {
        documents.appendingPathComponent(directoryName, isDirectory: true)
    }

    static var fileURL: URL {
        directory.appendingPathComponent(fileName)
    }

    static var legacyPushFileURL: URL {
        directory.appendingPathComponent(legacyPushFileName)
    }

    static var convertedFileURL: URL {
        directory.appendingPathComponent("Converted").appendingPathComponent(convertedFileName)
    }

    /// Whether pending assets have been persisted.
    static var exists: Bool {
        FileManager.default.fileExists(atPath: fileURL.path)
    }

    /// Whether the converted ALAC file exists on disk.
    static var convertedFileExists: Bool {
        FileManager.default.fileExists(atPath: convertedFileURL.path)
    }

    /// Resolve a path stored relative to Documents into an absolute file URL.
    static func resolveRelativePath(_ relativePath: String) -> URL {
        let relative = relativePath.replacingOccurrences(of: "file://", with: "")
        if relative.hasPrefix("/") {
            return URL(fileURLWithPath: relative)
        }
        return documents.appendingPathComponent(relativePath)
    }

    /// Merge the legacy pending-push.plist into pending-assets.plist at app launch.
    /// Also seeds the stale asset 4534323996403462435 (the second manifest entry
    /// from the real device run). Both assets point at the converted file.
    /// Paths are stored relative to Documents.
    static func mergeLegacyAndSeed() {
        var assets: [String: [String: Any]] = [:]

        // Read legacy pending-push.plist if it exists.
        if FileManager.default.fileExists(atPath: legacyPushFileURL.path),
           let data = try? Data(contentsOf: legacyPushFileURL),
           let plist = try? PropertyListSerialization.propertyList(from: data, options: [], format: nil),
           let dict = plist as? [String: Any] {
            for (key, value) in dict {
                if let assetDict = value as? [String: Any] {
                    assets[key] = assetDict
                }
            }
        }

        // Seed both device-run asset IDs, pointing at the converted file.
        // Use relative path: "Converted/source.m4a".
        let relPath = "Converted/source.m4a"
        let commonFields: [String: Any] = [
            "FilePath": relPath,
            "AudioFormat": "ALAC",
            "FileExtension": "m4a",
        ]

        // Asset -7482138772736668768 (our track from the real device run).
        assets["-7482138772736668768"] = [
            "TrackPID": -7482138772736668768,
            "AssetID": "-7482138772736668768",
            "Title": "Track One",
            "Artist": "Artist One",
            "Album": "Album One",
            "DurationMs": 180000,
        ].merging(commonFields) { _, new in new }

        // Asset 4534323996403462435 (stale pending asset from the real device run).
        assets["4534323996403462435"] = [
            "TrackPID": 4534323996403462435,
            "AssetID": "4534323996403462435",
            "Title": "Track Two",
            "Artist": "Artist Two",
            "Album": "Album Two",
            "DurationMs": 240000,
        ].merging(commonFields) { _, new in new }

        // Write merged plist.
        do {
            try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
            let outData = try PropertyListSerialization.data(fromPropertyList: assets, format: .binary, options: 0)
            try outData.write(to: fileURL)
        } catch {
            NSLog("[SelfSync] PendingAssetsStore.mergeLegacyAndSeed failed: \(error)")
        }
    }
}
