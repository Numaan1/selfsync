// SPDX-License-Identifier: GPL-2.0-or-later
//
// Thin Swift wrapper over the Rust `selfsync_run_init` FFI.
//
// Runs the Init action: pairing → tunnel → RSD list → init (LibraryID mint, staging
// folders, signed operation file, FinishedSyncingMedia anchor 0 -> 1, identity
// persistence, post-init anchor verify). Never sends Reset, never deletes anything,
// writes only under iTunes_Control.
//
// The FFI runs on a detached background task so the main actor is never blocked; log
// delivery is callback-independent (out_log + Documents/SelfSync/rust.log).

import Foundation

@MainActor
final class InitController: ObservableObject {
    static let shared = InitController()
    private init() {}

    /// Whether init has already been completed (identity persisted on disk).
    var isInitialized: Bool {
        LibraryIdentityStore.exists
    }

    /// The persisted library identity, if init has run.
    var identity: LibraryIdentity? {
        LibraryIdentityStore.load()
    }

    /// Runs the Init action. Requires a stored pairing plist and no existing identity.
    func run() {
        // Refuse to re-init: never regenerate the identity silently.
        guard !LibraryIdentityStore.exists else {
            LogStore.shared.log("Init refused: library identity already exists at \(LibraryIdentityStore.fileURL.path). Never regenerate it silently.", level: .error)
            return
        }

        guard SessionLock.shared.acquire() else {
            LogStore.shared.log("Init refused: another operation is running", level: .error)
            return
        }

        guard let bytes = pairingBytes() else {
            SessionLock.shared.release()
            LogStore.shared.log("no pairing plist stored in Documents/SelfSync — pair first", level: .error)
            return
        }
        LogStore.shared.log("pairing plist loaded: \(bytes.count) bytes", level: .success)

        let buildId = String(cString: selfsync_build_id())
        LogStore.shared.log("rust build: \(buildId)", level: .success)

        Task.detached {
            defer { SessionLock.shared.release() }
            let callback: SelfSyncConnectionLogCallback = { msg, _ in
                guard let msg else { return }
                let line = String(cString: msg)
                Task { @MainActor in
                    LogStore.shared.log(line)
                }
            }

            var outError: UnsafeMutablePointer<CChar>? = nil
            var outMilestone: UnsafePointer<CChar>? = nil
            var outLog: UnsafeMutablePointer<CChar>? = nil
            let ctx: UnsafeMutableRawPointer? = nil
            let host: UnsafePointer<CChar>? = nil
            let extraHosts: UnsafePointer<CChar>? = nil

            let result = bytes.withUnsafeBufferPointer { buf in
                selfsync_run_init(
                    buf.baseAddress,
                    buf.count,
                    host,
                    extraHosts,
                    &outError,
                    &outMilestone,
                    &outLog,
                    callback,
                    ctx
                )
            }

            if let errPtr = outError {
                selfsync_string_free(errPtr)
            }
            let logText: String
            if let logPtr = outLog {
                logText = String(cString: logPtr)
                selfsync_string_free(logPtr)
            } else {
                logText = ""
            }
            let milestone = outMilestone.map { String(cString: $0) } ?? "unknown"

            Task { @MainActor in
                if !logText.isEmpty {
                    for line in logText.split(separator: "\n", omittingEmptySubsequences: false) {
                        LogStore.shared.log(String(line))
                    }
                }
                let knownMilestones = ["none", "pairing plist loaded", "tunnel up", "RSD list", "init complete"]
                if result == 0 && milestone == "init complete" {
                    LogStore.shared.log("REACHED: \(milestone)", level: .success)
                    if let identity = LibraryIdentityStore.load() {
                        LogStore.shared.log("library identity: LibraryID=\(identity.libraryID) dbPID=\(identity.databasePID) primaryContainerPID=\(identity.primaryContainerPID)", level: .success)
                    }
                    LogStore.shared.log("WARNING: deleting this app loses the library identity. Any pushed tracks become orphaned; never delete the app after init.", level: .warning)
                } else if result == 0 {
                    LogStore.shared.log("FAILED: no valid milestone reported (returned 0, milestone=\(milestone))", level: .error)
                } else {
                    LogStore.shared.log("FAILED at \(milestone)", level: .error)
                }
            }
        }
    }

    /// Returns the raw bytes of the stored RPPairing plist, or nil if absent.
    private func pairingBytes() -> [UInt8]? {
        guard let data = PairingStore.load() else { return nil }
        return [UInt8](data)
    }
}
