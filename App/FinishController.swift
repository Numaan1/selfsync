// SPDX-License-Identifier: GPL-2.0-or-later
//
// Thin Swift wrapper over the Rust `selfsync_run_finish_pending` FFI.
//
// Finish Pending: resumes pending assets from Documents/SelfSync/pending-assets.plist.
// Heartbeat + ATC handshake, rebuilds the same operation, FinishedSyncingMetadata,
// AFC upload + FileComplete for pending assets, SyncFinished, re-handshake.
// Additive-only: nothing already on the phone is touched. Never sends Reset, never deletes.

import Foundation

@MainActor
final class FinishController: ObservableObject {
    static let shared = FinishController()
    private init() {}

    /// Whether a finish pending is currently running.
    @Published var isRunning = false

    /// Whether there are pending assets to finish.
    var hasPendingAssets: Bool {
        PendingAssetsStore.exists
    }

    /// Runs the Finish Pending action. Requires a stored pairing plist and pending assets.
    func run() {
        guard !isRunning else { return }

        guard SessionLock.shared.acquire() else {
            LogStore.shared.log("Finish pending refused: another operation is running", level: .error)
            return
        }

        guard hasPendingAssets else {
            SessionLock.shared.release()
            LogStore.shared.log("Finish pending refused: no pending assets at Documents/SelfSync/pending-assets.plist", level: .error)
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

            let result = buf.withUnsafeBufferPointer { buf in
                selfsync_run_finish_pending(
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
                let knownMilestones = ["none", "pairing plist loaded", "tunnel up", "RSD list", "AFC open", "finish pending complete"]
                if result == 0 && milestone == "finish pending complete" && knownMilestones.contains(milestone) {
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
}
