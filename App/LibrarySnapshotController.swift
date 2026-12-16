// SPDX-License-Identifier: GPL-2.0-or-later
//
// Library snapshot (read-only): copies MediaLibrary.sqlitedb, -wal, -shm from the
// phone's iTunes_Control/iTunes/ via AFC into Documents/SelfSync/snapshots/<timestamp>/.
// Never writes to the phone. Rust then opens the COPY read-only (SQLite via
// rusqlite) and logs per-known-PID row/title/path/file existence/flags plus
// schema; this controller reports the copied files in the latest snapshot.

import Foundation

@MainActor
final class LibrarySnapshotController: ObservableObject {
    static let shared = LibrarySnapshotController()
    private init() {}

    @Published var isRunning = false

    /// Runs the library snapshot. Requires a stored pairing plist and init.
    func run() {
        guard !isRunning else { return }

        guard SessionLock.shared.acquire() else {
            LogStore.shared.log("Snapshot refused: another operation is running", level: .error)
            return
        }

        guard let bytes = PairingStore.load() else {
            SessionLock.shared.release()
            LogStore.shared.log("no pairing plist stored — pair first", level: .error)
            return
        }
        let buf = [UInt8](bytes)

        LogStore.shared.log("rust build: \(String(cString: selfsync_build_id()))", level: .success)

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

            let result = buf.withUnsafeBytes { buf in
                selfsync_run_library_snapshot(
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
                if result == 0 && milestone == "snapshot complete" {
                    LogStore.shared.log("REACHED: \(milestone)", level: .success)
                    self.reportSnapshotFiles()
                } else if result == 0 {
                    LogStore.shared.log("FAILED: no valid milestone reported (returned 0, milestone=\(milestone))", level: .error)
                } else {
                    LogStore.shared.log("FAILED at \(milestone)", level: .error)
                }
                self.isRunning = false
            }
        }
    }

    /// Report the copied snapshot files (read-only, local only).
    private func reportSnapshotFiles() {
        let docs = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask)[0]
        let snapshotsDir = docs.appendingPathComponent("SelfSync/snapshots", isDirectory: true)

        guard let snapshotDir = latestSnapshotDirectory(in: snapshotsDir) else {
            LogStore.shared.log("Snapshot: no snapshot directory found in \(snapshotsDir.path)", level: .error)
            return
        }
        LogStore.shared.log("Snapshot: using \(snapshotDir.lastPathComponent)", level: .info)

        for fileName in ["MediaLibrary.sqlitedb", "MediaLibrary.sqlitedb-wal", "MediaLibrary.sqlitedb-shm"] {
            let fileURL = snapshotDir.appendingPathComponent(fileName)
            if let attrs = try? FileManager.default.attributesOfItem(atPath: fileURL.path),
               let size = attrs[.size] as? Int64 {
                LogStore.shared.log("Snapshot: \(fileName) — \(size) bytes", level: .info)
            } else {
                LogStore.shared.log("Snapshot: \(fileName) — not present", level: .info)
            }
        }

        LogStore.shared.log("Snapshot: copy complete. Database report (schema, known-PID row/title/path/file existence/flags) is logged above from the read-only COPY.", level: .info)
    }

    /// Return the most recently created snapshot directory, or nil.
    private func latestSnapshotDirectory(in snapshotsDir: URL) -> URL? {
        guard let urls = try? FileManager.default.contentsOfDirectory(at: snapshotsDir, includingPropertiesForKeys: [.creationDateKey]) else {
            return nil
        }
        return urls
            .filter { $0.hasDirectoryPath }
            .sorted { (a, b) -> Bool in
                let da = (try? a.resourceValues(forKeys: [.creationDateKey]))?.creationDate ?? .distantPast
                let db = (try? b.resourceValues(forKeys: [.creationDateKey]))?.creationDate ?? .distantPast
                return da > db
            }
            .first
    }
}
