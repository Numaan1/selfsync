// SPDX-License-Identifier: GPL-2.0-or-later
//
// Store for pending-assets.plist — maps AssetID to asset details for resume.
// Rust persists this before FinishedSyncingMetadata and removes it after SyncFinished.
// Swift reads it to enable/disable the "Finish pending" button.

import Foundation

enum PendingAssetsStore {
    static let directoryName = "SelfSync"
    static let fileName = "pending-assets.plist"

    private static var documents: URL {
        FileManager.default.urls(for: .documentDirectory, in: .userDomainMask)[0]
    }

    static var directory: URL {
        documents.appendingPathComponent(directoryName, isDirectory: true)
    }

    static var fileURL: URL {
        directory.appendingPathComponent(fileName)
    }

    /// Whether pending assets have been persisted.
    static var exists: Bool {
        FileManager.default.fileExists(atPath: fileURL.path)
    }
}
