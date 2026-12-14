// SPDX-License-Identifier: GPL-2.0-or-later
//
// Persistent local store of tracks imported through SelfSync.
// Codable JSON at Documents/SelfSync/library.json.
// Purely local: nothing here ever touches the phone.

import Foundation

@MainActor
final class LibraryStore: ObservableObject {
    static let shared = LibraryStore()
    private init() {}

    @Published private(set) var tracks: [Track] = []

    private static var documents: URL {
        FileManager.default.urls(for: .documentDirectory, in: .userDomainMask)[0]
    }

    private static var fileURL: URL {
        documents.appendingPathComponent("SelfSync/library.json", isDirectory: false)
    }

    /// Load existing tracks from disk, or start empty.
    func load() {
        guard let data = try? Data(contentsOf: Self.fileURL) else {
            tracks = []
            return
        }
        do {
            tracks = try JSONDecoder().decode([Track].self, from: data)
        } catch {
            NSLog("[SelfSync] LibraryStore.load failed: \(error)")
            tracks = []
        }
    }

    /// Save tracks to disk.
    private func save() {
        do {
            try FileManager.default.createDirectory(
                at: Self.fileURL.deletingLastPathComponent(),
                withIntermediateDirectories: true
            )
            let data = try JSONEncoder().encode(tracks)
            try data.write(to: Self.fileURL, options: [.atomic])
        } catch {
            NSLog("[SelfSync] LibraryStore.save failed: \(error)")
        }
    }

    /// Add a track and persist.
    func add(_ track: Track) {
        tracks.append(track)
        save()
    }

    /// Remove a track from THIS LIST only (never touches the phone).
    func remove(_ track: Track) {
        tracks.removeAll { $0.id == track.id }
        save()
    }

    /// For testing: clear all tracks and delete the library file.
    func reset() {
        tracks = []
        try? FileManager.default.removeItem(at: Self.fileURL)
    }

    /// Mark a track's status (e.g. after finish-pending completes).
    func setStatus(_ track: Track, status: TrackStatus) {
        guard let index = tracks.firstIndex(where: { $0.id == track.id }) else { return }
        tracks[index] = Track(
            id: track.id,
            trackPID: track.trackPID,
            albumPID: track.albumPID,
            artistPID: track.artistPID,
            assetID: track.assetID,
            title: track.title,
            artist: track.artist,
            album: track.album,
            durationMs: track.durationMs,
            format: track.format,
            sourceFileName: track.sourceFileName,
            bytes: track.bytes,
            importedAt: track.importedAt,
            status: status
        )
        save()
    }

    /// All tracks sorted by most recent first.
    var sortedTracks: [Track] {
        tracks.sorted { $0.importedAt > $1.importedAt }
    }

    /// Tracks that need finishing (status == .needsFinishing).
    var needsFinishing: [Track] {
        tracks.filter { $0.status == .needsFinishing }
    }
}
