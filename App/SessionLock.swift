// SPDX-License-Identifier: GPL-2.0-or-later
//
// Global lock: while ANY operation (pair, run test, init, push, diagnose,
// finish pending) runs, disable ALL action buttons and show a spinner.
// Prevents concurrent FFI calls from opening multiple ATC sessions.

import Foundation

@MainActor
final class SessionLock: ObservableObject {
    static let shared = SessionLock()
    private init() {}

    @Published private var isRunning = false

    var anyRunning: Bool { isRunning }

    func acquire() -> Bool {
        if isRunning { return false }
        isRunning = true
        return true
    }

    func release() {
        isRunning = false
    }
}
