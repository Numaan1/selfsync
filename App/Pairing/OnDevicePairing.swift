// SPDX-License-Identifier: GPL-2.0-or-later
//
// Adapted from Husk's src/app/Husk/JITPairing.swift (GPL-2.0-or-later).
// The Rust side is Rust/rppairing-ios, adapted from Husk's src/rppairing-ios,
// which wraps idevice's PairableHost (MIT, jkcoxson/idevice).

import BackgroundTasks
import dnssd
import Foundation
import SwiftUI
import UIKit
import UserNotifications

/// On-device pairing for iOS 27 and later.
///
/// SelfSync plays the computer in iOS 27's device-initiated pairing: the Rust library
/// listens on a TCP port, this type advertises that port as a
/// `_remotepairing-pairable-host._tcp` service through mDNSResponder (so only the Local
/// Network permission is needed, not the multicast entitlement), and the user pairs from
/// Settings › Privacy & Security › Developer Mode with the PIN shown here.
///
/// The user pairs from Settings, so the app has to keep running in the background: a
/// BGContinuedProcessingTask (`<bundle id>.pairing.session`, permitted by
/// `$(PRODUCT_BUNDLE_IDENTIFIER).pairing.*` in Info.plist) plus a short
/// `beginBackgroundTask` grace period. The PIN is also sent as a notification.
///
/// Everything the app does is written to `LogStore`, including raw FFI and Bonjour
/// errors. The PIN is logged because this is a proof of concept; see README.md.
@MainActor
final class OnDevicePairing: ObservableObject {
    static let shared = OnDevicePairing()

    /// Shown on the iPhone as "Pair with SelfSync"; the host identifier is derived from it.
    static let hostName = "SelfSync"
    static let timeout: TimeInterval = 300

    enum Phase: Equatable {
        case idle
        /// Advertised; the user pairs from Settings.
        case waiting
        /// The phone asked for the code.
        case pin(String)
        case paired(device: String)
        case failed(String)
    }

    @Published private(set) var phase: Phase = .idle
    /// iOS refused the continued-processing task: only the short grace period remains.
    @Published private(set) var backgroundLimited = false
    /// The last saved pairing file, if any.
    @Published private(set) var stored: SavedPairing?

    static var isSupported: Bool {
        ProcessInfo.processInfo.isOperatingSystemAtLeast(
            OperatingSystemVersion(majorVersion: 27, minorVersion: 0, patchVersion: 0)
        )
    }

    var isActive: Bool {
        switch phase {
        case .waiting, .pin: return true
        default: return false
        }
    }

    var isShowingPin: Bool {
        if case .pin = phase { return true }
        return false
    }

    private var session: OpaquePointer?
    private var registration: DNSServiceRef?
    private var continued: AnyObject?            // BGContinuedProcessingTask on iOS 26+
    private var registered: String?
    private var grace: UIBackgroundTaskIdentifier = .invalid
    private var deadline: Timer?

    private init() {
        // Populate stored pairing state once at launch; views must not re-read from
        // onAppear/view bodies (that logs "stored pairing file" repeatedly).
        refreshStoredState()
    }

    private var logStore: LogStore { .shared }

    private func log(_ message: String, level: LogStore.Level = .info) {
        logStore.log(message, level: level)
    }

    /// Called on launch and after pairing so the screen can show what is on disk.
    /// Updates `stored` without logging — callers should not log repeatedly.
    func refreshStoredState() {
        stored = PairingStore.savedPairing()
    }

    // MARK: Starting

    func start() {
        guard Self.isSupported else {
            let message = "On-device pairing needs iOS 27.0 or later; this is iOS \(UIDevice.current.systemVersion)."
            log(message, level: .error)
            phase = .failed(message)
            return
        }
        guard !isActive, session == nil else { return }

        log("iOS \(UIDevice.current.systemVersion): starting on-device pairing")
        requestNotifications()

        var error: UnsafeMutablePointer<CChar>?
        guard let session = selfsync_rppairing_new(Self.hostName, &error) else {
            let message = Self.take(error) ?? "the Rust library returned no session"
            fail("SelfSync could not open its pairing port: \(message)")
            return
        }
        self.session = session
        phase = .waiting
        backgroundLimited = false
        log("listener created on port \(selfsync_rppairing_port(session))", level: .success)

        if let name = selfsync_rppairing_service_name(session) {
            log("Bonjour service instance: \(String(cString: name))")
        }
        let textCount = selfsync_rppairing_txt_count(session)
        log("TXT records: \(textCount)")
        for index in 0..<textCount {
            guard let key = selfsync_rppairing_txt_key(session, index),
                  let value = selfsync_rppairing_txt_value(session, index) else { continue }
            log("TXT \(String(cString: key))=\(String(cString: value))")
        }

        guard publish(session) else {
            selfsync_rppairing_free(session)
            self.session = nil
            return
        }

        beginBackground()
        deadline = Timer.scheduledTimer(withTimeInterval: Self.timeout, repeats: false) { _ in
            MainActor.assumeIsolated {
                OnDevicePairing.shared.cancel(
                    reason: "Pairing timed out after \(Int(Self.timeout)) s. Try again when you are ready to pair from Settings."
                )
            }
        }

        log("waiting: Settings › Privacy & Security › Developer Mode › Pair with \(Self.hostName)")
        log("the six-digit code will appear here when the phone asks for it")

        DispatchQueue.global(qos: .userInitiated).async {
            var bytes: UnsafeMutablePointer<UInt8>?
            var length = 0
            var device: UnsafeMutablePointer<CChar>?
            var failure: UnsafeMutablePointer<CChar>?
            let status = selfsync_rppairing_accept(session, { pin, _ in
                guard let pin else { return }
                let code = String(cString: pin)
                DispatchQueue.main.async {
                    OnDevicePairing.shared.showPin(code)
                }
            }, nil, &bytes, &length, &device, &failure)
            let data = bytes.map { Data(bytes: $0, count: length) }
            selfsync_rppairing_bytes_free(bytes, length)
            let name = Self.take(device)
            let message = Self.take(failure)
            DispatchQueue.main.async {
                OnDevicePairing.shared.finished(status: status, data: data, device: name, message: message)
            }
        }
    }

    /// Stops a pairing in progress. `reason` is shown as the failure; nil returns to idle.
    func cancel(reason: String? = nil) {
        guard let session else { return }
        log(reason.map { "stopping pairing: \($0)" } ?? "cancelling pairing", level: .warning)
        selfsync_rppairing_cancel(session)
        stopAdvertising()
        endBackground(success: false)
        phase = reason.map(Phase.failed) ?? .idle
        if let deadline {
            deadline.invalidate()
            self.deadline = nil
        }
    }

    /// Forget a finished or failed attempt so the walkthrough starts clean.
    func reset() {
        guard !isActive else { return }
        phase = .idle
    }

    private func showPin(_ pin: String) {
        guard isActive else { return }
        phase = .pin(pin)
        log("phone requested the pairing code; PIN shown on screen: \(pin)", level: .success)

        if #available(iOS 26.0, *), let task = continued as? BGContinuedProcessingTask {
            task.updateTitle("Pairing code \(pin)", subtitle: "Enter it on this \(Self.deviceKind) to pair with \(Self.hostName)")
            task.progress.completedUnitCount = 1
        }
        if UIApplication.shared.applicationState != .active {
            notify("\(Self.hostName) pairing code: \(pin)",
                   body: "Enter this code on your \(Self.deviceKind) to finish pairing.")
        }
    }

    private func finished(status: Int32, data: Data?, device: String?, message: String?) {
        if let session { selfsync_rppairing_free(session) }
        session = nil
        stopAdvertising()
        deadline?.invalidate()
        deadline = nil
        log("Rust pairing result: status=\(status) bytes=\(data?.count ?? 0) device=\(device ?? "-")")

        switch status {
        case 0:
            guard let data else {
                fail("Pairing finished but the Rust library returned no bytes.")
                return
            }
            do {
                let saved = try PairingStore.save(data, deviceName: device)
                stored = saved
                phase = .paired(device: device ?? "this \(Self.deviceKind)")
                log("saved \(data.count) bytes to \(saved.url.path)", level: .success)
                log("pairing complete; the file is ready for the next session", level: .success)
                if UIApplication.shared.applicationState != .active {
                    notify("Paired with \(Self.hostName)", body: "Return to SelfSync to finish setting up.")
                }
                endBackground(success: true)
            } catch {
                fail("Pairing finished, but SelfSync could not save the pairing file: \(error.localizedDescription)")
            }
        case 2:
            log("pairing cancelled (status 2)")
            endBackground(success: false)
        default:
            fail(message.map { "Pairing failed: \($0)" } ?? "Pairing failed with no message from the Rust library.")
        }
    }

    private func fail(_ message: String) {
        log(message, level: .error)
        if let session { selfsync_rppairing_cancel(session) }
        stopAdvertising()
        phase = .failed(message)
        endBackground(success: false)
        deadline?.invalidate()
        deadline = nil
    }

    static var deviceKind: String {
        UIDevice.current.userInterfaceIdiom == .pad ? "iPad" : "iPhone"
    }

    nonisolated private static func take(_ string: UnsafeMutablePointer<CChar>?) -> String? {
        guard let string else { return nil }
        defer { selfsync_rppairing_string_free(string) }
        return String(cString: string)
    }

    // MARK: Advertising

    private func publish(_ session: OpaquePointer) -> Bool {
        var txt = TXTRecordRef()
        TXTRecordCreate(&txt, 0, nil)
        defer { TXTRecordDeallocate(&txt) }

        for index in 0..<selfsync_rppairing_txt_count(session) {
            guard let key = selfsync_rppairing_txt_key(session, index),
                  let value = selfsync_rppairing_txt_value(session, index) else { continue }
            let status = TXTRecordSetValue(&txt, key, UInt8(clamping: strlen(value)), value)
            if status != kDNSServiceErr_NoError {
                log("TXTRecordSetValue failed for \(String(cString: key)): \(status)", level: .error)
            }
        }

        var ref: DNSServiceRef?
        let port = selfsync_rppairing_port(session).bigEndian
        let status = DNSServiceRegister(
            &ref, 0, 0,
            selfsync_rppairing_service_name(session),
            "_remotepairing-pairable-host._tcp",
            nil, nil,
            port,
            TXTRecordGetLength(&txt), TXTRecordGetBytesPtr(&txt),
            { _, _, error, _, _, _, _ in
                guard error != kDNSServiceErr_NoError else { return }
                DispatchQueue.main.async {
                    OnDevicePairing.shared.advertisingFailed(error)
                }
            },
            nil
        )

        guard status == kDNSServiceErr_NoError, let ref else {
            advertisingFailed(status)
            return false
        }
        DNSServiceSetDispatchQueue(ref, .main)
        registration = ref
        log("DNSServiceRegister ok (port \(selfsync_rppairing_port(session)))", level: .success)
        return true
    }

    private func advertisingFailed(_ error: DNSServiceErrorType) {
        guard isActive || phase == .waiting else { return }
        log("DNSServiceRegister failed: error=\(error)", level: .error)
        if error == kDNSServiceErr_PolicyDenied {
            fail("SelfSync needs Local Network access to pair. Allow it in Settings › Apps › SelfSync, then try again.")
        } else {
            fail("SelfSync could not announce itself on the local network (DNSService error \(error)). Check that Wi-Fi is on, then try again.")
        }
    }

    private func stopAdvertising() {
        if let registration { DNSServiceRefDeallocate(registration) }
        registration = nil
    }

    // MARK: Background

    /// The permitted "<bundle id>.pairing.*" identifier from Info.plist, made concrete.
    private var taskIdentifier: String? {
        let permitted = Bundle.main.object(forInfoDictionaryKey: "BGTaskSchedulerPermittedIdentifiers") as? [String] ?? []
        guard let wildcard = permitted.first(where: { $0.hasSuffix(".pairing.*") }) else { return nil }
        return String(wildcard.dropLast()) + "session"
    }

    private func beginBackground() {
        grace = UIApplication.shared.beginBackgroundTask(withName: "SelfSync pairing") {
            MainActor.assumeIsolated {
                let pairing = OnDevicePairing.shared
                if pairing.continued == nil && pairing.isActive {
                    pairing.cancel(
                        reason: "iOS stopped SelfSync in the background before pairing finished. Try again and pair from Settings straight away."
                    )
                }
                pairing.endGrace()
            }
        }
        log("background grace task started (id \(grace.rawValue))")

        if #available(iOS 26.0, *) {
            submitContinued()
        } else {
            backgroundLimited = true
            log("BGContinuedProcessingTask needs iOS 26; only the grace period is available", level: .warning)
        }
    }

    @available(iOS 26.0, *)
    private func submitContinued() {
        guard let identifier = taskIdentifier else {
            backgroundLimited = true
            log("no BGTaskSchedulerPermittedIdentifiers entry ending in .pairing.*", level: .warning)
            return
        }
        log("BG task identifier: \(identifier)")

        if registered != identifier {
            let ok = BGTaskScheduler.shared.register(forTaskWithIdentifier: identifier, using: .main) { task in
                guard let task = task as? BGContinuedProcessingTask else {
                    task.setTaskCompleted(success: false)
                    return
                }
                MainActor.assumeIsolated { OnDevicePairing.shared.attach(task) }
            }
            log("BGTaskScheduler.register -> \(ok)\(ok ? "" : " (check Info.plist and the signed bundle id)")",
                level: ok ? .info : .error)
            guard ok else {
                backgroundLimited = true
                return
            }
            registered = identifier
        }

        let request = BGContinuedProcessingTaskRequest(
            identifier: identifier,
            title: "Pairing with \(Self.hostName)",
            subtitle: "Settings › Privacy & Security › Developer Mode"
        )
        request.strategy = .fail
        do {
            try BGTaskScheduler.shared.submit(request)
            log("continued-processing task submitted", level: .success)
        } catch {
            backgroundLimited = true
            log("continued-processing task refused: \(error)", level: .warning)
        }
    }

    @available(iOS 26.0, *)
    private func attach(_ task: BGContinuedProcessingTask) {
        guard isActive else {
            task.setTaskCompleted(success: false)
            return
        }
        continued = task
        task.progress.totalUnitCount = 2
        if case .pin(let pin) = phase {
            task.updateTitle("Pairing code \(pin)", subtitle: "Enter it on this \(Self.deviceKind) to pair with \(Self.hostName)")
            task.progress.completedUnitCount = 1
        }
        task.expirationHandler = {
            DispatchQueue.main.async {
                OnDevicePairing.shared.continued = nil
                OnDevicePairing.shared.cancel(reason: "iOS stopped the pairing in the background. Try again.")
            }
        }
        log("continued-processing task running", level: .success)
    }

    private func endBackground(success: Bool) {
        if #available(iOS 26.0, *), let task = continued as? BGContinuedProcessingTask {
            task.progress.completedUnitCount = task.progress.totalUnitCount
            task.setTaskCompleted(success: success)
        }
        continued = nil
        endGrace()
    }

    private func endGrace() {
        guard grace != .invalid else { return }
        UIApplication.shared.endBackgroundTask(grace)
        log("background grace task ended")
        grace = .invalid
    }

    // MARK: Notifications

    private func requestNotifications() {
        UNUserNotificationCenter.current().requestAuthorization(options: [.alert, .sound]) { granted, error in
            DispatchQueue.main.async {
                if let error {
                    OnDevicePairing.shared.logStore.log("notification permission error: \(error)", level: .warning)
                } else {
                    OnDevicePairing.shared.logStore.log("notification permission granted=\(granted)")
                }
            }
        }
    }

    private func notify(_ title: String, body: String) {
        let content = UNMutableNotificationContent()
        content.title = title
        content.body = body
        content.sound = .default
        UNUserNotificationCenter.current().add(
            UNNotificationRequest(identifier: "selfsync.pairing.\(UUID().uuidString)", content: content, trigger: nil)
        )
    }
}
