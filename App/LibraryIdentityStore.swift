// SPDX-License-Identifier: GPL-2.0-or-later
//
// Library-identity store for SelfSync.
//
// The identity (LibraryID, database PID, primary-container PID) is minted once by `init`
// and persisted in Documents/SelfSync/library-identity.plist. It is never regenerated
// silently: if the file already exists, init is refused. Deleting the app loses the
// identity, which is shown to the user with an in-app warning.
//
// Follows rustunes docs/10 §11.1 / §11.2: init mints a LibraryID and keeps it; a client
// must send the existing library identity and never generate a new one for a phone that
// has one.

import Foundation

/// The library identity minted by `init` and kept for the life of this host on this phone.
struct LibraryIdentity: Codable {
    /// 16 uppercase hex digits: the host's library ID, sent in HostInfo.LibraryID.
    let libraryID: String
    /// Persistent ID of the device library database (signed 64-bit).
    let databasePID: Int64
    /// Persistent ID of the library's primary (hidden, empty) playlist.
    let primaryContainerPID: Int64
}

enum LibraryIdentityStore {
    static let directoryName = "SelfSync"
    static let fileName = "library-identity.plist"

    private static var documents: URL {
        FileManager.default.urls(for: .documentDirectory, in: .userDomainMask)[0]
    }

    static var directory: URL {
        documents.appendingPathComponent(directoryName, isDirectory: true)
    }

    static var fileURL: URL {
        directory.appendingPathComponent(fileName)
    }

    /// Whether an identity has already been persisted.
    static var exists: Bool {
        FileManager.default.fileExists(atPath: fileURL.path)
    }

    /// Load the persisted identity, or nil if none exists yet.
    static func load() -> LibraryIdentity? {
        guard let data = try? Data(contentsOf: fileURL) else { return nil }
        return try? PropertyListDecoder().decode(LibraryIdentity.self, from: data)
    }

    /// Persist the identity. Fails (returns nil) if a file already exists — never
    /// regenerate silently.
    @discardableResult
    static func save(_ identity: LibraryIdentity) -> Bool {
        if exists { return false }
        do {
            try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
            let data = try PropertyListEncoder().encode(identity)
            try data.write(to: fileURL, options: [.atomic])
            return true
        } catch {
            NSLog("[SelfSync] LibraryIdentityStore.save failed: \(error)")
            return false
        }
    }
}
