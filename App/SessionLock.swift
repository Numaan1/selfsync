// SPDX-License-Identifier: GPL-2.0-or-later
//
// Global lock: while ANY operation (pair, run test, init, push, diagnose,
// finish pending) runs, disable ALL action buttons and show a spinner.
// Prevents concurrent FFI calls from opening multiple ATC sessions.

import Foundation

/// Thread-safe global lock: only one FFI-driven operation may run at a time.
final class SessionLock: ObservableObject {
    static let shared = SessionLock()
    private init() {}

    private let lock = NSLock()
    @Published private var _isRunning = false

    var anyRunning: Bool { _isRunning }

    /// Try to acquire the lock. Returns true if acquired, false if already held.
    func acquire() -> Bool {
        if lock.tryLock() {
            _isRunning = true
            return true
        }
        return false
    }

    /// Release the lock.
    func release() {
        _isRunning = false
        lock.unlock()
    }
}
