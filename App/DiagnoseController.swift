// SPDX-License-Identifier: GPL-2.0-or-later
//
// Thin Swift wrapper over the Rust `selfsync_run_diagnose` FFI.
//
// Diagnose: read-only inspection of the phone's Music library state.
// Lists iTunes_Control/iTunes and iTunes_Control/Sync/Media over AFC with names
// and sizes, parses iTunesPrefs/iTunesPrefs.plist for LibraryID/persistentUserID
// (rustunes docs/10 §5.1-5.2), logs our Documents/SelfSync/library-identity.plist
// contents, opens heartbeat, opens ATC, handshakes to ReadyForSync, logs the
// Media anchor, and stops. No FinishedSyncingMetadata. No writes to the phone.
//
// The FFI runs on a detached background task so the main actor is never blocked;
// log delivery is callback-independent (out_log + Documents/SelfSync/rust.log).

import Foundation

@MainActor
final class DiagnoseController: ObservableObject {
    static let shared = DiagnoseController()
    private init() {}

    /// Whether a diagnose is currently running.
    @Published private(set) var isRunning = false

    /// Runs the Diagnose action. Requires a stored pairing plist.
    func run() {
        guard !isRunning else { return }

        guard let bytes = pairingBytes() else {
            LogStore.shared.log("no pairing plist stored in Documents/SelfSync — pair first", level: .error)
            return
        }
        LogStore.shared.log("pairing plist loaded: \(bytes.count) bytes", level: .success)

        let buildId = String(cString: selfsync_build_id())
        LogStore.shared.log("rust build: \(buildId)", level: .success)

        isRunning = true

        Task.detached {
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
            let host: UnsafePointer<CChar>? = nil   // auto-discovery via LocalDevVPN fallbacks
            let extraHosts: UnsafePointer<CChar>? = nil // no extra hosts

            let result = bytes.withUnsafeBufferPointer { buf in
                selfsync_run_diagnose(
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

            // Free the error string if allocated.
            if let errPtr = outError {
                selfsync_string_free(errPtr)
            }
            // Free the log string if allocated (after copying its contents).
            let logText: String
            if let logPtr = outLog {
                logText = String(cString: logPtr)
                selfsync_string_free(logPtr)
            } else {
                logText = ""
            }

            let milestone = outMilestone.map { String(cString: $0) } ?? "unknown"

            Task { @MainActor in
                // Append the full Rust log to LogStore (primary log, callback-independent).
                if !logText.isEmpty {
                    for line in logText.split(separator: "\n", omittingEmptySubsequences: false) {
                        LogStore.shared.log(String(line))
                    }
                }

                // Report result honestly. Never claim "REACHED: complete" unless Rust
                // explicitly set milestone == "diagnose complete".
                let knownMilestones = ["none", "pairing plist loaded", "tunnel up", "RSD list", "diagnose complete"]
                if result == 0 && milestone == "diagnose complete" && knownMilestones.contains(milestone) {
                    LogStore.shared.log("REACHED: \(milestone)", level: .success)
                } else if result == 0 {
                    LogStore.shared.log("FAILED: no valid milestone reported (returned 0, milestone=\(milestone))", level: .error)
                } else {
                    LogStore.shared.log("FAILED at \(milestone)", level: .error)
                }

                self.isRunning = false
            }
        }
    }

    /// Returns the raw bytes of the stored RPPairing plist, or nil if absent.
    private func pairingBytes() -> [UInt8]? {
        guard let data = PairingStore.load() else { return nil }
        return [UInt8](data)
    }
}
