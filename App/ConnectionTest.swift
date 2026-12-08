import Foundation
import SwiftUI

/// Thin Swift wrapper over the Rust connection-test FFI.
///
/// Reads the stored RPPairing plist, calls `selfsync_run_connection_test`,
/// and forwards every Rust log line to LogStore (with timestamps).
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

        let ctx: UnsafeMutableRawPointer? = nil
        let host: UnsafePointer<CChar>? = nil   // auto-discovery via LocalDevVPN fallbacks
        let extraHosts: UnsafePointer<CChar>? = nil // no extra hosts

        let result = bytes.withUnsafeBufferPointer { buf in
            selfsync_run_connection_test(
                buf.baseAddress,
                buf.count,
                host,
                extraHosts,
                callback,
                ctx
            )
        }

        if result == 0 {
            LogStore.shared.log("connection test completed successfully", level: .success)
        } else {
            LogStore.shared.log("connection test failed (see errors above)", level: .error)
        }
    }
}
