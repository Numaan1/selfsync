// SPDX-License-Identifier: GPL-2.0-or-later
//
// A single item in the Add-tab import queue.
// States: queued → converting → uploading → done / failed / needsFinishing.

import Foundation
import SwiftUI

enum ImportStatus: String, Codable, CaseIterable, Sendable {
    case queued = "queued"
    case converting = "converting"
    case uploading = "uploading"
    case done = "done"
    case failed = "failed"
    case needsFinishing = "needs-finishing"
    case awaitingConfirmation = "awaiting-confirmation"
    /// Uploaded and verified, but SyncFinished never came. Not counted as added
    /// until a re-check (10+ min later) still finds the file + DB row.
    case uploadedNotConfirmed = "uploaded-not-confirmed"

    var displayName: String {
        switch self {
        case .queued: return "Queued"
        case .converting: return "Converting"
        case .uploading: return "Uploading"
        case .done: return "Done"
        case .failed: return "Failed"
        case .needsFinishing: return "Needs finishing"
        case .awaitingConfirmation: return "Uploaded, waiting for the phone to confirm"
        case .uploadedNotConfirmed: return "Uploaded, not confirmed yet"
        }
    }

    var symbolColor: Color {
        switch self {
        case .queued: return .secondary
        case .converting: return .blue
        case .uploading: return .blue
        case .done: return .green
        case .failed: return .red
        case .needsFinishing: return .orange
        case .awaitingConfirmation: return .yellow
        case .uploadedNotConfirmed: return .yellow
        }
    }
}

/// Result of a single push v2 run, used by the queue to update the item.
struct ImportResult: Codable {
    let trackPID: Int64
    let albumPID: Int64
    let artistPID: Int64
    let assetID: String
    let anchorBefore: String
    let anchorAfter: String
    /// "uploaded_awaiting_confirmation" when FileComplete was sent but SyncFinished
    /// was not received before the scaled timeout.
    let syncStatus: String?
    /// Read-only verification result: "not_attempted", "verified", or "unverified: <reason>".
    let verificationStatus: String?
}

struct ImportItem: Identifiable, Codable {
    let id: UUID
    let sourceURL: URL          // file in Documents/SelfSync/Imports
    let fileName: String        // original filename
    let title: String
    let artist: String
    let album: String
    let durationMs: Int64
    let fileSize: Int64
    let sourceFormat: String
    let estimatedALACSize: Int64
    /// Processed JPEG cover in the app sandbox (Documents/SelfSync/Covers), if any.
    var coverPath: String?

    var status: ImportStatus
    var errorMessage: String?
    var result: ImportResult?

    init(
        id: UUID = UUID(),
        sourceURL: URL,
        fileName: String,
        title: String,
        artist: String,
        album: String,
        durationMs: Int64,
        fileSize: Int64,
        sourceFormat: String,
        estimatedALACSize: Int64,
        coverPath: String? = nil,
        status: ImportStatus = .queued,
        errorMessage: String? = nil,
        result: ImportResult? = nil
    ) {
        self.id = id
        self.sourceURL = sourceURL
        self.fileName = fileName
        self.title = title
        self.artist = artist
        self.album = album
        self.durationMs = durationMs
        self.fileSize = fileSize
        self.sourceFormat = sourceFormat
        self.estimatedALACSize = estimatedALACSize
        self.coverPath = coverPath
        self.status = status
        self.errorMessage = errorMessage
        self.result = result
    }
}
