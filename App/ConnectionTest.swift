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
    /// LogStore via the C log callback.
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
            // The callback runs on an arbitrary Rust thread, so each log line is
            // dispatched to the main actor via Task { @MainActor ... }.
            let callback: SelfSyncConnectionLogCallback = { msg, _ in
                guard let msg else { return }
                let line = String(cString: msg)
                Task { @MainActor in
                    LogStore.shared.log(line)
                }
            }

            // --- Callback delivery check: selfsync_ping ---
            // Use log_ctx to pass a pointer to a Bool, since a C function pointer
            // cannot capture local variables.
            let pingArrivedPtr = UnsafeMutablePointer<Bool>.allocate(capacity: 1)
            pingArrivedPtr.initialize(to: false)
            defer { pingArrivedPtr.deallocate() }

            let pingCb: SelfSyncConnectionLogCallback = { msg, ctx in
                guard let msg else { return }
                let line = String(cString: msg)
                if line == "rust: ping ok", let ctx {
                    ctx.assumingMemoryBound(to: Bool).pointee = true
                }
                Task { @MainActor in
                    LogStore.shared.log(line)
                }
            }
            selfsync_ping(pingCb, pingArrivedPtr)
            let pingArrived = pingArrivedPtr.pointee
            Task { @MainActor in
                LogStore.shared.log("callback delivered synchronously: \(pingArrived)", level: pingArrived ? .success : .error)
            }

            var outError: UnsafeMutablePointer<CChar>? = nil
            var outMilestone: UnsafePointer<CChar>? = nil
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
                    callback,
                    ctx
                )
            }

            // Free the error string if allocated.
            if let errPtr = outError {
                selfsync_string_free(errPtr)
            }

            let milestone = outMilestone.map { String(cString: $0) } ?? "unknown"

            Task { @MainActor in
                LogStore.shared.log("connection test FFI returned \(result)", level: .info)
                if result == 0 {
                    LogStore.shared.log("REACHED: \(milestone)", level: .success)
                } else {
                    LogStore.shared.log("FAILED at \(milestone)", level: .error)
                }
            }
        }
    }
}
