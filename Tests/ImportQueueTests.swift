// SPDX-License-Identifier: GPL-2.0-or-later
//
// Unit tests for ImportQueue.
// These run on macOS CI where AVFoundation is available.
// The queue is tested with an injected mock PushServiceProtocol so no
// real FFI or phone interaction occurs.

import XCTest
import AVFoundation
@testable import SelfSync

final class ImportQueueTests: XCTestCase {

    /// Mock push service: returns canned results in order.
    final class MockPushService: PushServiceProtocol {
        var callCount = 0
        var results: [Result<PushResultJSON, PushError>] = []
        var resultIndex = 0

        func runPushV2(
            fileURL: URL,
            title: String,
            artist: String,
            album: String,
            durationMs: Int64,
            audioFormat: String,
            fileExtension: String,
            coverPath: String?,
            completion: @escaping (Result<PushResultJSON, PushError>) -> Void
        ) {
            callCount += 1
            let result: Result<PushResultJSON, PushError>
            if resultIndex < results.count {
                result = results[resultIndex]
                resultIndex += 1
            } else {
                result = .failure(.failed("no more mock results"))
            }
            // Deliver asynchronously on the main actor, like the real FFI.
            DispatchQueue.main.async {
                completion(result)
            }
        }
    }

    /// Creates a 1-second silent ALAC 16-bit stereo 44.1 kHz .m4a file.
    private func createTestALACFile() -> URL {
        let url = FileManager.default.temporaryDirectory
            .appendingPathComponent("test_\(UUID().uuidString).m4a")
        let settings: [String: Any] = [
            AVFormatIDKey: kAudioFormatAppleLossless,
            AVSampleRateKey: 44100.0,
            AVNumberOfChannelsKey: 2,
            AVEncoderBitDepthHintKey: 16,
        ]
        let file = try! AVAudioFile(forWriting: url, settings: settings)
        let buffer = AVAudioPCMBuffer(
            pcmFormat: file.processingFormat,
            frameCapacity: 4410
        )!
        buffer.frameLength = 4410
        try! file.write(from: buffer)
        try? file.write(from: buffer)
        return url
    }

    /// Creates an ImportItem for a given file URL.
    private func makeItem(url: URL) -> ImportItem {
        let size = Int64((try? url.resourceValues(forKeys: [.fileSizeKey]).fileSize) ?? 0)
        return ImportItem(
            sourceURL: url,
            fileName: url.lastPathComponent,
            title: url.deletingPathExtension().lastPathComponent,
            artist: "Test Artist",
            album: "Test Album",
            durationMs: 1000,
            fileSize: size,
            sourceFormat: "ALAC",
            estimatedALACSize: size,
            status: .queued
        )
    }

    /// Resets shared singletons between tests.
    private func resetSingletons() {
        LibraryStore.shared.reset()
    }

    // MARK: - Two items both succeed

    func testQueueTwoItemsBothSucceed() async throws {
        resetSingletons()

        let file1 = createTestALACFile()
        let file2 = createTestALACFile()
        defer {
            try? FileManager.default.removeItem(at: file1)
            try? FileManager.default.removeItem(at: file2)
        }

        let item1 = makeItem(url: file1)
        let item2 = makeItem(url: file2)

        let json = PushResultJSON(
            status: "complete",
            trackPID: 123,
            albumPID: 456,
            artistPID: 789,
            assetID: "asset-1",
            anchorBefore: "0",
            anchorAfter: "1"
        )
        let mock = MockPushService()
        mock.results = [.success(json), .success(json)]

        let queue = ImportQueue(pushService: mock)
        queue.setItems([item1, item2])
        queue.start()

        // Wait for processing to finish.
        for _ in 0..<200 {
            if !queue.isProcessing && !queue.isPaused { break }
            try? await Task.sleep(nanoseconds: 50_000_000) // 50ms
        }

        XCTAssertFalse(queue.isProcessing, "queue should not be processing")
        XCTAssertFalse(queue.isPaused, "queue should not be paused")
        XCTAssertEqual(queue.addedCount, 2, "both items should be added")
        XCTAssertEqual(queue.failedCount, 0, "no items should fail")
        XCTAssertEqual(queue.needsFinishingCount, 0, "no items should need finishing")
        XCTAssertEqual(LibraryStore.shared.tracks.count, 2, "library should have 2 entries")
        XCTAssertFalse(SessionLock.shared.anyRunning, "SessionLock should be free after queue")
    }

    // MARK: - Push refused before sending metadata

    func testPushRefusedBeforeSendingIsFailedNotNeedsFinishing() async throws {
        resetSingletons()

        let file = createTestALACFile()
        defer { try? FileManager.default.removeItem(at: file) }

        let item = makeItem(url: file)

        let mock = MockPushService()
        mock.results = [.failure(.busy)] // lock refused before any metadata sent

        let queue = ImportQueue(pushService: mock)
        queue.setItems([item])
        queue.start()

        for _ in 0..<200 {
            if !queue.isProcessing && !queue.isPaused { break }
            try? await Task.sleep(nanoseconds: 50_000_000)
        }

        XCTAssertFalse(queue.isProcessing, "queue should not be processing")
        XCTAssertEqual(queue.items.first?.status, .failed, "refused push should be failed")
        XCTAssertEqual(queue.needsFinishingCount, 0, "refused push should NOT be needs-finishing")
        XCTAssertEqual(LibraryStore.shared.tracks.count, 0, "nothing added to library")
        XCTAssertFalse(SessionLock.shared.anyRunning, "SessionLock should be free")
    }

    // MARK: - Lock reentrancy

    func testSessionLockIsFreeAfterQueueCompletes() async throws {
        resetSingletons()

        let file = createTestALACFile()
        defer { try? FileManager.default.removeItem(at: file) }

        let item = makeItem(url: file)

        let json = PushResultJSON(
            status: "complete",
            trackPID: 1,
            albumPID: 2,
            artistPID: 3,
            assetID: "asset-x",
            anchorBefore: "0",
            anchorAfter: "1"
        )
        let mock = MockPushService()
        mock.results = [.success(json)]

        let queue = ImportQueue(pushService: mock)
        queue.setItems([item])
        queue.start()

        for _ in 0..<200 {
            if !queue.isProcessing && !queue.isPaused { break }
            try? await Task.sleep(nanoseconds: 50_000_000)
        }

        XCTAssertFalse(SessionLock.shared.anyRunning, "SessionLock must be free after queue completes")
        XCTAssertFalse(queue.isProcessing, "queue should not be processing")
    }

    // MARK: - Duplicate skipping

    func testDuplicateItemsAreSkipped() async throws {
        resetSingletons()

        let file = createTestALACFile()
        defer { try? FileManager.default.removeItem(at: file) }

        let size = Int64((try? file.resourceValues(forKeys: [.fileSizeKey]).fileSize) ?? 0)

        // Pre-populate library with an identical track.
        let existing = Track(
            trackPID: 999,
            albumPID: 999,
            artistPID: 999,
            assetID: "existing",
            title: "Existing",
            artist: "Artist",
            album: "Album",
            durationMs: 1000,
            format: "ALAC",
            sourceFileName: file.lastPathComponent,
            bytes: size,
            status: .complete
        )
        LibraryStore.shared.add(existing)

        let item = makeItem(url: file)
        let queue = ImportQueue(pushService: MockPushService())
        queue.setItems([item])

        XCTAssertEqual(queue.items.count, 0, "duplicate item should be skipped")
        XCTAssertEqual(queue.skippedCount, 1, "one item should be skipped")
        XCTAssertFalse(queue.isProcessing, "queue with no items should not start processing")
    }
}
