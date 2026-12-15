// SPDX-License-Identifier: GPL-2.0-or-later
//
// Thin Swift wrapper over the Rust `selfsync_run_diagnose` FFI.
//
// Diagnose: read-only inspection of the phone's Music library state.
// Lists iTunes_Control/iTunes and iTunes_Control/Sync/Media over AFC with names
// and sizes, parses iTunesPrefs/iTunesPrefs.plist for LibraryID/persistentUserID
// (rustunes docs/10 §5.1-5.2), logs our Documents/SelfSync/library-identity.plist
// contents, opens heartbeat, opens ATC, handshakes to ReadyForSync, logs the Media
// anchor, and stops. No FinishedSyncingMetadata. No writes to the phone.

import Foundation

@MainActor
final class DiagnoseController: ObservableObject {
    static let shared = DiagnoseController()
    private init() {}

    /// Whether a diagnose is currently running.
    @Published var isRunning = false

    /// Runs the Diagnose action. Requires a stored pairing plist.
    func run() {
        guard !isRunning else { return }

        guard SessionLock.shared.acquire() else {
            LogStore.shared.log("Diagnose refused: another operation is running", level: .error)
            return
        }

        guard let bytes = PairingStore.load() else {
            SessionLock.shared.release()
            LogStore.shared.log("no pairing plist stored in Documents/SelfSync — pair first", level: .error)
            return
        }
        let buf = [UInt8](bytes)

        let buildId = String(cString: selfsync_build_id())
        LogStore.shared.log("rust build: \(buildId)", level: .success)

        isRunning = true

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

            let result = bytes.withUnsafeBytes { buf in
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
                let knownMilestones = ["none", "pairing plist loaded", "tunnel up", "RSD list", "diagnose complete"]
                if result == 0 && milestone == "diagnose complete" && knownMilestones.contains(milestone) {
                    LogStore.shared.log("REACHED: \(milestone)", level: .success)
                } else if result == 0 {
                    LogStore.shared.log("FAILED: no valid milestone reported (returned 0, milestone=\(milestone))", level: .error)
                } else {
                    LogStore.shared.log("FAILED at \(milestone)", level: .error)
                }

                // --- Library check (read-only, local files): pending-assets.plist, attempts.json, library.json ---
                self.logLocalFileContents()
                self.isRunning = false
            }
        }
    }

    /// Read-only: log the contents of pending-assets.plist, attempts.json, and library.json
    /// so the user can see what asset paths are recorded locally (no phone writes).
    private func logLocalFileContents() {
        // pending-assets.plist
        let pendingURL = PendingAssetsStore.fileURL
        if let data = try? Data(contentsOf: pendingURL),
           let plist = try? PropertyListSerialization.propertyList(from: data, options: [], format: nil),
           let dict = plist as? [String: Any] {
            LogStore.shared.log("Diagnose: pending-assets.plist has \(dict.keys.count) entries:", level: .info)
            for (key, value) in dict.sorted(by: { $0.key < $1.key }) {
                if let assetDict = value as? [String: Any],
                   let assetID = assetDict["AssetID"] as? String,
                   let filePath = assetDict["FilePath"] as? String {
                    LogStore.shared.log("  pending: \(assetID) -> \(filePath)", level: .info)
                }
            }
        } else {
            LogStore.shared.log("Diagnose: pending-assets.plist not present", level: .info)
        }

        // attempts.json
        let docs = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask)[0]
        let attemptsURL = docs.appendingPathComponent("SelfSync/attempts.json", isDirectory: false)
        if let data = try? Data(contentsOf: attemptsURL),
           let attempts = try? JSONSerialization.jsonObject(with: data) as? [[String: Any]] {
            LogStore.shared.log("Diagnose: attempts.json has \(attempts.count) records:", level: .info)
            for attempt in attempts.suffix(20) {
                let title = attempt["title"] as? String ?? "?"
                let status = attempt["status"] as? String ?? "?"
                let fileName = attempt["fileName"] as? String ?? "?"
                LogStore.shared.log("  attempt: \(title) (\(status)) - \(fileName)", level: .info)
            }
        } else {
            LogStore.shared.log("Diagnose: attempts.json not present", level: .info)
        }

        // library.json
        let libraryURL = docs.appendingPathComponent("SelfSync/library.json", isDirectory: false)
        if let data = try? Data(contentsOf: libraryURL),
           let tracks = try? JSONSerialization.jsonObject(with: data) as? [[String: Any]] {
            LogStore.shared.log("Diagnose: library.json has \(tracks.count) tracks:", level: .info)
            for track in tracks {
                let title = track["title"] as? String ?? "?"
                let artist = track["artist"] as? String ?? "?"
                let trackPID = track["trackPID"] as? Int64 ?? 0
                let assetID = track["assetID"] as? String ?? "?"
                LogStore.shared.log("  track: \(title) by \(artist) (PID=\(trackPID), asset=\(assetID))", level: .info)
            }
        } else {
            LogStore.shared.log("Diagnose: library.json not present", level: .info)
        }
    }

    /// Returns the raw bytes of the stored RPPairing plist, or nil if absent.
    private func pairingBytes() -> [UInt8]? {
        guard let data = PairingStore.load() else { return nil }
        return [UInt8](data)
    }
}
