// SPDX-License-Identifier: GPL-2.0-or-later
//
// A track imported through SelfSync, kept in the local library store
// (Documents/SelfSync/library.json). The store is purely local: removing an
// entry only removes it from THIS list, it never touches the phone.

import Foundation
import SwiftUI

/// Status of a track in the local library.
enum TrackStatus: String, Codable, CaseIterable, Sendable {
    case importing = "importing"
    case complete = "complete"
    case needsFinishing = "needs-finishing"
    case failed = "failed"
    /// Uploaded and verified, but SyncFinished never came — not yet confirmed as added.
    case uploadedNotConfirmed = "uploaded-not-confirmed"

    var displayName: String {
        switch self {
        case .importing: return "Importing"
        case .complete: return "Complete"
        case .needsFinishing: return "Needs finishing"
        case .failed: return "Failed"
        case .uploadedNotConfirmed: return "Uploaded, not confirmed"
        }
    }

    var symbolName: String {
        switch self {
        case .importing: return "arrow.down.circle"
        case .complete: return "checkmark.circle"
        case .needsFinishing: return "arrow.clockwise"
        case .failed: return "exclamationmark.circle"
        case .uploadedNotConfirmed: return "hourglass"
        }
    }

    var symbolColor: Color {
        switch self {
        case .importing: return .blue
        case .complete: return .green
        case .needsFinishing: return .orange
        case .failed: return .red
        case .uploadedNotConfirmed: return .yellow
        }
    }
}

/// A single imported track.
struct Track: Identifiable, Codable, Sendable {
    let id: UUID
    /// The track's persistent ID on the phone (AssetID / TrackPID).
    let trackPID: Int64
    /// The album persistent ID on the phone.
    let albumPID: Int64
    /// The artist persistent ID on the phone.
    let artistPID: Int64
    /// The phone's AssetID for this track (signed decimal string).
    let assetID: String
    let title: String
    let artist: String
    let album: String
    let durationMs: Int64
    let format: String            // e.g. "ALAC"
    let sourceFileName: String    // original filename the user picked
    let bytes: Int64
    let importedAt: Date
    let status: TrackStatus

    init(id: UUID = UUID(),
         trackPID: Int64,
         albumPID: Int64,
         artistPID: Int64,
         assetID: String,
         title: String,
         artist: String,
         album: String,
         durationMs: Int64,
         format: String,
         sourceFileName: String,
         bytes: Int64,
         importedAt: Date = Date(),
         status: TrackStatus = .complete) {
        self.id = id
        self.trackPID = trackPID
        self.albumPID = albumPID
        self.artistPID = artistPID
        self.assetID = assetID
        self.title = title
        self.artist = artist
        self.album = album
        self.durationMs = durationMs
        self.format = format
        self.sourceFileName = sourceFileName
        self.bytes = bytes
        self.importedAt = importedAt
        self.status = status
    }
}
