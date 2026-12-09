import Foundation
import SwiftUI

/// Thin Swift wrapper over the Rust connection-test FFI.
///
/// Reads the stored RPPairing plist, calls selfsync_ping (callback delivery
/// check) then selfsync_run_connection_test, and forwards every Rust log line
/// to LogStore (with timestamps).
///
/// The FFI runs on a detached background task so the main actor is never
/// blocked; the C callback's `Task { @MainActor }` log deliveries can then
/// actually execute.
///
/// Log delivery is callback-independent: Rust also returns all log lines via
/// `out_log` and writes them to Documents/SelfSync/rust.log.
@MainActor
final class ConnectionTest: ObservableObject {
    static let shared = ConnectionTest()

    private init() {}

    /// Returns the raw bytes of the stored RPPairing plist, or nil if absent.
    private func pairingBytes() -> [UInt8]? {
        guard let data = PairingStore.load() else { return nil }
        return [UInt8](data)
    }

    /// Runs the full connection test: pairing → tunnel → RSD list → ATC open →
    /// ATC handshake → heartbeat probe. All Rust log lines are forwarded to
    /// LogStore via the C log callback and via the out_log return value.
    func run() {
        guard let bytes = pairingBytes() else {
            LogStore.shared.log("no pairing plist stored in Documents/SelfSync — pair first", level: .error)
            return
        }
        LogStore.shared.log("pairing plist loaded: \(bytes.count) bytes", level: .success)

        // Log the Rust build stamp as the very first line of Run test output.
        let buildId = String(cString: selfsync_build_id())
        LogStore.shared.log("rust build: \(buildId)", level: .success)

        // Run the blocking FFI on a detached background task. If we ran it on
        // the main actor, the C callback's Task { @MainActor } log deliveries
        // would never execute because the main thread is blocked.
        Task.detached {
            // Build the C callback that forwards Rust log lines to LogStore.
            // The callback runs on an arbitrary Rust thread. We copy the message
            // into a Swift String immediately and synchronously inside the
            // callback, BEFORE any Task/DispatchQueue hop — never capture the
            // raw pointer in an async closure (the CString is freed when the
            // callback returns).
            let callback: SelfSyncConnectionLogCallback = { msg, _ in
                guard let msg else { return }
                let line = String(cString: msg)   // copy immediately, synchronously
                Task { @MainActor in
                    LogStore.shared.log(line)
                }
            }

            // --- Callback delivery check: selfsync_ping ---
            // Use Unmanaged to pass a class instance as context, since a C
            // function pointer cannot capture local variables.
            final class PingBox { var arrived = false }
            let box = PingBox()
            let pingCb: SelfSyncConnectionLogCallback = { msg, ctx in
                guard let msg else { return }
                let line = String(cString: msg)   // copy immediately, synchronously
                if line == "rust: ping ok", let ctx {
                    let b = Unmanaged<PingBox>.fromOpaque(ctx).takeUnretainedValue()
                    b.arrived = true
                }
                Task { @MainActor in
                    LogStore.shared.log(line)
                }
            }
            selfsync_ping(pingCb, Unmanaged.passUnretained(box).toOpaque())
            let pingArrived = box.arrived
            Task { @MainActor in
                LogStore.shared.log("callback delivered synchronously: \(pingArrived)", level: pingArrived ? .success : .error)
            }

            var outError: UnsafeMutablePointer<CChar>? = nil
            var outMilestone: UnsafePointer<CChar>? = nil
            var outLog: UnsafeMutablePointer<CChar>? = nil
            let ctx: UnsafeMutableRawPointer? = nil
            let host: UnsafePointer<CChar>? = nil   // auto-discovery via LocalDevVPN fallbacks
            let extraHosts: UnsafePointer<CChar>? = nil // no extra hosts

            let result = bytes.withUnsafeBufferPointer { buf in
                selfsync_run_connection_test(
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

            // Append the full Rust log to LogStore (primary log, callback-independent).
            Task { @MainActor in
                if !logText.isEmpty {
                    for line in logText.split(separator: "\n", omittingEmptySubsequences: false) {
                        LogStore.shared.log(String(line))
                    }
                }

                // Report result. Never print "REACHED: complete" unless Rust
                // explicitly set milestone == "complete" after the last step.
                LogStore.shared.log("connection test FFI returned \(result)", level: .info)
                let knownMilestones = ["none", "pairing plist loaded", "tunnel up", "RSD list", "AFC proof complete", "ATC opened", "SyncAllowed received", "ReadyForSync received", "complete"]
                if result == 0 && milestone == "complete" && knownMilestones.contains(milestone) {
                    LogStore.shared.log("REACHED: \(milestone)", level: .success)
                } else if result == 0 {
                    LogStore.shared.log("FAILED: no valid milestone reported (returned 0, milestone=\(milestone))", level: .error)
                } else {
                    LogStore.shared.log("FAILED at \(milestone)", level: .error)
                }
            }
        }
    }
}
