// SPDX-License-Identifier: GPL-2.0-or-later
//
// Network + LocalDevVPN status for the Library status card.
// NWPathMonitor tells us Wi-Fi vs cellular; getifaddrs scans for a utun
// interface carrying a 10.7.0.x address (LocalDevVPN's subnet).

import Foundation
import Network
import SwiftUI

/// The overall connection state shown on the Library status card.
enum ConnectionState {
    case unknown
    case disconnected
    case cellular
    case wifiWithoutVPN
    case wifiWithVPN
}

@MainActor
final class ConnectionMonitor: ObservableObject {
    static let shared = ConnectionMonitor()
    private init() {}

    @Published private(set) var state: ConnectionState = .unknown
    @Published private(set) var vpnActive = false
    @Published private(set) var friendlyLine: String = ""
    @Published private(set) var technicalDetails: String = ""
    @Published private(set) var diagnoseRunning = false

    private let monitor = NWPathMonitor()
    private let queue = DispatchQueue(label: "selfsync.connection.monitor")

    func start() {
        monitor.pathUpdateHandler = { [weak self] path in
            Task { @MainActor in
                self?.updateState(from: path)
            }
        }
        monitor.start(queue: queue)
        // Initial scan.
        self.updateVPN()
    }

    func stop() {
        monitor.cancel()
    }

    private func updateState(from path: NWPath) {
        let isVPN = vpnActive
        switch path.status {
        case .satisfied:
            if path.usesInterfaceType(.cellular) {
                state = .cellular
                friendlyLine = "You're on cellular — turn on Wi-Fi and LocalDevVPN to sync."
            } else if path.usesInterfaceType(.wifi) || path.usesInterfaceType(.wiredEthernet) {
                if isVPN {
                    state = .wifiWithVPN
                    friendlyLine = "Wi-Fi and LocalDevVPN are on. You're ready to sync."
                } else {
                    state = .wifiWithoutVPN
                    friendlyLine = "Wi-Fi is on, but LocalDevVPN isn't detected. Turn it on to sync."
                }
            } else {
                state = .unknown
                friendlyLine = "Network status unclear."
            }
        case .unsatisfied:
            state = .disconnected
            friendlyLine = "No network connection. Turn on Wi-Fi and LocalDevVPN."
        case .requiresConnection:
            state = .disconnected
            friendlyLine = "Connection required. Turn on Wi-Fi and LocalDevVPN."
        @unknown default:
            state = .unknown
            friendlyLine = "Network status unclear."
        }
        technicalDetails = path.debugDescription
    }

    /// Scan interfaces for a utun interface with a 10.7.0.x address.
    private func updateVPN() {
        var found = false
        var ifaddrs: UnsafeMutablePointer<ifaddrs>? = nil
        guard getifaddrs(&ifaddrs) == 0 else { return }
        defer { freeifaddrs(ifaddrs) }

        var ptr = ifaddrs
        while let current = ptr?.pointee {
            let name = String(cString: current.ifa_name)
            if name.hasPrefix("utun") {
                if let addr = current.ifa_addr {
                    let family = Int32(addr.pointee.sa_family)
                    if family == AF_INET {
                        // Bind the sockaddr memory as sockaddr_in to read sin_addr.
                        let sinPtr = UnsafeMutableRawPointer(addr).assumingMemoryBound(to: sockaddr_in.self)
                        let inet = sinPtr.pointee.sin_addr
                        let bytes = withUnsafeBytes(of: inet) { Data($0) }
                        let ip = bytes.map { String($0) }.joined(separator: ".")
                        if ip.hasPrefix("10.7.0.") {
                            found = true
                        }
                    }
                }
            }
            ptr = current.ifa_next
        }
        vpnActive = found
    }

    /// Run Diagnose in the background and show ONE friendly line.
    /// Technical details go behind "Show details".
    func runDiagnoseCheck() {
        friendlyLine = "Checking connection…"
        technicalDetails = ""

        guard PairingStore.exists else {
            friendlyLine = "Not paired — pair SelfSync in Settings."
            return
        }

        guard SessionLock.shared.acquire() else {
            friendlyLine = "Another operation is running."
            return
        }

        diagnoseRunning = true

        Task.detached {
            var outError: UnsafeMutablePointer<CChar>? = nil
            var outMilestone: UnsafePointer<CChar>? = nil
            var outLog: UnsafeMutablePointer<CChar>? = nil
            let callback: SelfSyncConnectionLogCallback = { msg, _ in
                guard let msg else { return }
                let line = String(cString: msg)
                Task { @MainActor in
                    LogStore.shared.log(line)
                }
            }

            let bytes = [UInt8](PairingStore.load()!)
            let result = bytes.withUnsafeBufferPointer { buf in
                selfsync_run_diagnose(
                    buf.baseAddress,
                    buf.count,
                    nil, nil,
                    &outError,
                    &outMilestone,
                    &outLog,
                    callback,
                    nil
                )
            }

            if let errPtr = outError {
                selfsync_string_free(errPtr)
            }
            var logText = ""
            if let logPtr = outLog {
                logText = String(cString: logPtr)
                selfsync_string_free(logPtr)
            }

            Task { @MainActor in
                SessionLock.shared.release()
                self.diagnoseRunning = false
                for line in logText.split(separator: "\n", omittingEmptySubsequences: false) {
                    LogStore.shared.log(String(line))
                }
                let milestone = outMilestone.map { String(cString: $0) } ?? "unknown"
                self.technicalDetails = "Diagnose: result=\(result) milestone=\(milestone)\n\(logText)"

                if result != 0 {
                    self.friendlyLine = "Diagnose failed at \(milestone). See details."
                } else if milestone == "diagnose complete" {
                    self.friendlyLine = "Connection looks good — the phone responded."
                } else {
                    self.friendlyLine = "Diagnose reached \(milestone) but didn't complete."
                }
            }
        }
    }
}
