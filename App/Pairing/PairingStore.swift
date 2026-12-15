import Foundation

/// One RPPairing file that this app created (or later imported).
struct SavedPairing {
    let url: URL
    let savedAt: Date
    let deviceName: String?
}

/// Stores the RPPairing plist under Documents/SelfSync.
///
/// Documents (not the Keychain) is deliberate for this proof of concept: the file is
/// easy to inspect and to hand to the next step, and `UIFileSharingEnabled` exposes it
/// in Files. It is a secret; see README.md.
enum PairingStore {
    static let directoryName = "SelfSync"
    static let fileName = "rp_pairing_file.plist"

    /// Cached pairing bytes — loaded once at app launch and refreshed only after a
    /// successful save. Views must NOT call `load()` from onAppear/view bodies; use
    /// `cachedPairingBytes()` instead.
    private static var cachedBytes: Data? = nil

    /// Return the cached pairing bytes, loading from disk once on first access.
    /// Refresh only happens via `refreshCache()` after `save()`.
    static func cachedPairingBytes() -> Data? {
        if let cached = cachedBytes {
            return cached
        }
        cachedBytes = try? Data(contentsOf: fileURL)
        return cachedBytes
    }

    /// Refresh the cache from disk (call after pairing is saved or deleted).
    static func refreshCache() {
        cachedBytes = try? Data(contentsOf: fileURL)
    }

    /// Clear the cache (call after delete).
    static func clearCache() {
        cachedBytes = nil
    }

    private static var documents: URL {
        FileManager.default.urls(for: .documentDirectory, in: .userDomainMask)[0]
    }

    static var directory: URL {
        documents.appendingPathComponent(directoryName, isDirectory: true)
    }

    static var fileURL: URL {
        directory.appendingPathComponent(fileName)
    }

    private static var metadataURL: URL {
        directory.appendingPathComponent("pairing_metadata.plist")
    }

    static var exists: Bool {
        FileManager.default.fileExists(atPath: fileURL.path)
    }

    /// Validates that the bytes look like an RPPairing plist before saving.
    @discardableResult
    static func save(_ bytes: Data, deviceName: String?) throws -> SavedPairing {
        guard !bytes.isEmpty else {
            throw PairingStoreError.empty
        }
        guard let plist = try? PropertyListSerialization.propertyList(from: bytes, format: nil),
              let dictionary = plist as? [String: Any],
              dictionary["public_key"] != nil,
              dictionary["private_key"] != nil,
              dictionary["identifier"] != nil else {
            throw PairingStoreError.notRPPairing
        }

        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        try bytes.write(to: fileURL, options: [.atomic])

        // The app may receive the result while in the background; do not require the
        // device to be unlocked again before the next run can read it.
        try? FileManager.default.setAttributes(
            [.protectionKey: FileProtectionType.completeUntilFirstUserAuthentication],
            ofItemAtPath: fileURL.path
        )

        refreshCache()

        let metadata: [String: Any] = [
            "savedAt": Date(),
            "deviceName": deviceName ?? ""
        ]
        if let data = try? PropertyListSerialization.data(fromPropertyList: metadata, format: .xml, options: 0) {
            try? data.write(to: metadataURL, options: [.atomic])
        }

        return SavedPairing(url: fileURL, savedAt: Date(), deviceName: deviceName)
    }

    static func load() -> Data? {
        cachedPairingBytes()
    }

    static func savedPairing() -> SavedPairing? {
        guard exists else { return nil }
        var savedAt = (try? FileManager.default.attributesOfItem(atPath: fileURL.path)[.modificationDate] as? Date) ?? Date()
        var deviceName: String?
        if let data = try? Data(contentsOf: metadataURL),
           let plist = try? PropertyListSerialization.propertyList(from: data, format: nil),
           let dictionary = plist as? [String: Any] {
            if let date = dictionary["savedAt"] as? Date { savedAt = date }
            let name = dictionary["deviceName"] as? String
            deviceName = (name?.isEmpty == false) ? name : nil
        }
        return SavedPairing(url: fileURL, savedAt: savedAt, deviceName: deviceName)
    }

    static func delete() {
        try? FileManager.default.removeItem(at: fileURL)
        try? FileManager.default.removeItem(at: metadataURL)
        clearCache()
    }
}

enum PairingStoreError: LocalizedError {
    case empty
    case notRPPairing

    var errorDescription: String? {
        switch self {
        case .empty:
            return "the pairing result was empty"
        case .notRPPairing:
            return "the pairing result is not an RPPairing plist"
        }
    }
}
