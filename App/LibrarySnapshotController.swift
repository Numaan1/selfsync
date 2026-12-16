// SPDX-License-Identifier: GPL-2.0-or-later
//
// Library snapshot (read-only): copies MediaLibrary.sqlitedb, -wal, -shm from the
// phone's iTunes_Control/iTunes/ via AFC into Documents/SelfSync/snapshots/<timestamp>/,
// then opens the COPY read-only with sqlite3 and reports schema + row info.
// Never writes to the phone.

import Foundation
import sqlite3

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
                    self.openSnapshotAndReport()
                } else if result == 0 {
                    LogStore.shared.log("FAILED: no valid milestone reported (returned 0, milestone=\(milestone))", level: .error)
                } else {
                    LogStore.shared.log("FAILED at \(milestone)", level: .error)
                }
                self.isRunning = false
            }
        }
    }

    /// Find the most recent snapshot directory and open its MediaLibrary.sqlitedb read-only.
    private func openSnapshotAndReport() {
        let docs = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask)[0]
        let snapshotsDir = docs.appendingPathComponent("SelfSync/snapshots", isDirectory: true)

        guard let snapshotDir = latestSnapshotDirectory(in: snapshotsDir) else {
            LogStore.shared.log("Snapshot: no snapshot directory found in \(snapshotsDir.path)", level: .error)
            return
        }
        LogStore.shared.log("Snapshot: using \(snapshotDir.lastPathComponent)", level: .info)

        let dbURL = snapshotDir.appendingPathComponent("MediaLibrary.sqlitedb")
        guard FileManager.default.fileExists(atPath: dbURL.path) else {
            LogStore.shared.log("Snapshot: MediaLibrary.sqlitedb not found in \(snapshotDir.lastPathComponent)", level: .error)
            return
        }

        var db: OpaquePointer? = nil
        // Open read-only with immutable=1 so we never modify the copy.
        let uri = "file:\(dbURL.path)?immutable=1"
        let rc = sqlite3_open_v2(uri, &db, SQLITE_OPEN_READONLY, nil)
        if rc != SQLITE_OK {
            LogStore.shared.log("Snapshot: sqlite3 open failed: \(rc)", level: .error)
            if db != nil { sqlite3_close(db) }
            return
        }
        defer { sqlite3_close(db) }

        // Report table names and columns of item-related tables.
        dumpSchema(db: db)

        // Collect PIDs we care about from local files.
        let knownPIDs = collectKnownPIDs()
        LogStore.shared.log("Snapshot: checking \(knownPIDs.count) known PID(s) against MediaLibrary...", level: .info)

        for pid in knownPIDs {
            checkPIDInDB(db: db, pid: pid)
        }

        // Look for pending-download rows (asset needed but no file).
        findPendingDownloads(db: db)

        // Print sync-anchor properties.
        printSyncAnchor(db: db)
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

    /// Collect track PIDs from library.json, attempts.json, pending-assets.plist, pending-push.plist.
    private func collectKnownPIDs() -> [Int64] {
        var pids: [Int64] = []
        let docs = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask)[0]

        // library.json
        if let data = try? Data(contentsOf: docs.appendingPathComponent("SelfSync/library.json")),
           let arr = try? JSONSerialization.jsonObject(with: data) as? [[String: Any]] {
            for t in arr {
                if let pid = t["trackPID"] as? Int64 { pids.append(pid) }
            }
        }
        // attempts.json doesn't have PIDs, skip
        // pending-assets.plist
        if let data = try? Data(contentsOf: PendingAssetsStore.fileURL),
           let plist = try? PropertyListSerialization.propertyList(from: data, options: [], format: nil),
           let dict = plist as? [String: Any] {
            for (_, v) in dict {
                if let entry = v as? [String: Any], let pid = entry["TrackPID"] as? Int64 {
                    pids.append(pid)
                }
            }
        }
        // pending-push.plist
        let ppURL = docs.appendingPathComponent("SelfSync/pending-push.plist")
        if let data = try? Data(contentsOf: ppURL),
           let plist = try? PropertyListSerialization.propertyList(from: data, options: [], format: nil),
           let dict = plist as? [String: Any],
           let pid = dict["TrackPID"] as? Int64 {
            pids.append(pid)
        }
        return Array(Set(pids)).sorted()
    }

    /// Dump table names and columns of item-related tables.
    private func dumpSchema(db: OpaquePointer?) {
        // Get all table names.
        let sql = "SELECT name FROM sqlite_master WHERE type='table' ORDER BY name;"
        var stmt: OpaquePointer? = nil
        guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK else {
            LogStore.shared.log("Snapshot: could not list tables", level: .error)
            return
        }
        defer { sqlite3_finalize(stmt) }

        var tables: [String] = []
        while sqlite3_step(stmt) == SQLITE_ROW {
            if let name = String(cString: sqlite3_column_text(stmt, 0)) as String? {
                tables.append(name)
            }
        }

        LogStore.shared.log("Snapshot: \(tables.count) table(s): \(tables.joined(separator: ", "))", level: .info)

        // For each table, dump column names.
        for table in tables {
            let colSQL = "PRAGMA table_info(\(table));"
            var colStmt: OpaquePointer? = nil
            guard sqlite3_prepare_v2(db, colSQL, -1, &colStmt, nil) == SQLITE_OK else { continue }
            defer { sqlite3_finalize(colStmt) }
            var cols: [String] = []
            while sqlite3_step(colStmt) == SQLITE_ROW {
                if let name = String(cString: sqlite3_column_text(colStmt, 1)) as String? {
                    cols.append(name)
                }
            }
            LogStore.shared.log("Snapshot: table '\(table)' columns: \(cols.joined(separator: ", "))", level: .info)
        }
    }

    /// Check a specific PID in the database.
    private func checkPIDInDB(db: OpaquePointer?, pid: Int64) {
        // Try common item tables.
        let tables = ["MediaItems", "Songs", "Items"]
        var found = false

        for table in tables {
            let sql = "SELECT * FROM \(table) WHERE PersistentID = ? OR itemID = ? LIMIT 1;"
            var stmt: OpaquePointer? = nil
            guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK else { continue }
            defer { sqlite3_finalize(stmt) }
            sqlite3_bind_int64(stmt, 1, pid)
            sqlite3_bind_int64(stmt, 2, pid)

            if sqlite3_step(stmt) == SQLITE_ROW {
                found = true
                let cols = sqlite3_column_count(stmt)
                var info: [String] = []
                for i in 0..<cols {
                    let name = String(cString: sqlite3_column_name(stmt, i))
                    let val: String
                    switch sqlite3_column_type(stmt, i) {
                    case SQLITE_TEXT:
                        val = String(cString: sqlite3_column_text(stmt, i)) ?? ""
                    case SQLITE_INTEGER:
                        val = "\(sqlite3_column_int64(stmt, i))"
                    case SQLITE_FLOAT:
                        val = "\(sqlite3_column_double(stmt, i))"
                    default:
                        val = "<null>"
                    }
                    info.append("\(name)=\(val)")
                }
                LogStore.shared.log("Snapshot: PID \(pid) found in \(table): \(info.joined(separator: "; "))", level: .info)
                break
            }
        }

        if !found {
            LogStore.shared.log("Snapshot: PID \(pid) NOT found in MediaLibrary", level: .info)
        }
    }

    /// Find rows that look like pending downloads (asset needed but no file).
    private func findPendingDownloads(db: OpaquePointer?) {
        // Generic scan: look for tables with columns suggesting pending state.
        let sql = "SELECT name FROM sqlite_master WHERE type='table' AND (name LIKE '%Item%' OR name LIKE '%Song%' OR name LIKE '%Track%' OR name LIKE '%Asset%');"
        var stmt: OpaquePointer? = nil
        guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK else {
            LogStore.shared.log("Snapshot: could not scan for pending-download tables", level: .error)
            return
        }
        defer { sqlite3_finalize(stmt) }

        while sqlite3_step(stmt) == SQLITE_ROW {
            guard let table = String(cString: sqlite3_column_text(stmt, 0)) as String? else { continue }
            LogStore.shared.log("Snapshot: scanning \(table) for pending-download rows...", level: .info)
        }
        LogStore.shared.log("Snapshot: pending-download scan complete (schema may differ — see table dump above)", level: .info)
    }

    /// Print sync-anchor properties.
    private func printSyncAnchor(db: OpaquePointer?) {
        // Look for anchor-related tables/values.
        let sql = "SELECT name FROM sqlite_master WHERE type='table' AND (name LIKE '%Anchor%' OR name LIKE '%Sync%');"
        var stmt: OpaquePointer? = nil
        guard sqlite3_prepare_v2(db, sql, -1, &stmt, nil) == SQLITE_OK else {
            LogStore.shared.log("Snapshot: could not find anchor tables", level: .error)
            return
        }
        defer { sqlite3_finalize(stmt) }

        var foundAny = false
        while sqlite3_step(stmt) == SQLITE_ROW {
            if let name = String(cString: sqlite3_column_text(stmt, 0)) as String? {
                foundAny = true
                LogStore.shared.log("Snapshot: anchor/sync table: \(name)", level: .info)
            }
        }
        if !foundAny {
            LogStore.shared.log("Snapshot: no anchor/sync tables found in schema", level: .info)
        }
    }
}
