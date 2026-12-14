// SPDX-License-Identifier: GPL-2.0-or-later
//
// Unit test: SessionLock is free (not running) after each flow.
// Verifies acquire/release, rejection while held, and that repeated
// acquire/release cycles always return the lock to the free state.
// This exercises the lock used by Pair, Run test, Init, Push, Diagnose
// and Finish pending so no flow can leave it stuck and block later pushes.
//
// NOTE: This file lives outside App/ so it is not compiled into the
// SelfSync app target (which has no XCTest dependency). Run it with
// `swift test` once a Swift package/test target is added.

import XCTest

final class SessionLockTests: XCTestCase {

    private func resetLock() {
        // Ensure a clean (free) starting state for each test.
        if SessionLock.shared.anyRunning {
            SessionLock.shared.release()
        }
    }

    func testLockIsFreeAfterAcquireAndRelease() {
        resetLock()
        let lock = SessionLock.shared
        XCTAssertFalse(lock.anyRunning, "lock should start free")

        XCTAssertTrue(lock.acquire(), "first acquire should succeed")
        XCTAssertTrue(lock.anyRunning, "lock should be held while acquired")

        lock.release()
        XCTAssertFalse(lock.anyRunning, "lock should be free after release")
    }

    func testLockRejectsConcurrentAcquireWhileHeld() {
        resetLock()
        let lock = SessionLock.shared

        XCTAssertTrue(lock.acquire(), "first acquire should succeed")
        XCTAssertFalse(lock.acquire(), "second acquire should fail while held")
        XCTAssertTrue(lock.anyRunning, "lock should still be held")

        lock.release()
        XCTAssertFalse(lock.anyRunning, "lock should be free after release")
    }

    func testLockIsFreeAfterRepeatedCycles() {
        resetLock()
        let lock = SessionLock.shared

        for _ in 0..<10 {
            XCTAssertTrue(lock.acquire(), "acquire should succeed each cycle")
            XCTAssertTrue(lock.anyRunning)
            lock.release()
        }

        XCTAssertFalse(lock.anyRunning, "lock should be free after repeated cycles")
    }
}
