// SPDX-License-Identifier: GPL-2.0-or-later
//
// ImportQueue: processes picked audio files sequentially through the
// existing selfsync_run_push_v2 FFI, one sync session per song.
// Holds the SessionLock for the whole queue so other action buttons are
// disabled while any song is being imported.
//
// States: queued → converting → uploading → done / failed / needsFinishing.

import AVFoundation
import Foundation

@MainActor
final class ImportQueue: ObservableObject {
    static let shared = ImportQueue()
    private init() {}

    /// Items waiting to be or currently being processed.
    @Published private(set) var items: [ImportItem] = []

    /// Whether the queue is actively processing (SessionLock held).
    @Published private(set) var isProcessing = false

    /// Whether processing is paused awaiting a retry.
    @Published private(set) var isPaused = false

    /// Reason shown when paused.
    @Published private(set) var pauseReason = ""

    /// Index of the item currently being processed, if any.
    @Published private(set) var currentItemIndex: Int?

    /// Number of duplicates skipped when building the queue.
    @Published private(set) var skippedCount = 0

    /// Human-readable progress, e.g. "3 of 24".
    var progressText: String {
        guard !items.isEmpty, let idx = currentItemIndex else {
            return "\(items.count) items"
        }
        return "\(min(idx + 1, items.count)) of \(items.count)"
    }

    /// Counts for the end summary.
    var addedCount: Int { items.filter { $0.status == .done }.count }
    var failedCount: Int { items.filter { $0.status == .failed }.count }

    private var cancelled = false

    // MARK: - Queue setup

    /// Replace the queue with new items, filtering out exact duplicates already
    /// in library.json (same filename + size + duration). Duplicates are logged
    /// as "skipped duplicate" and counted separately.
    func setItems(_ newItems: [ImportItem]) {
        items = []
        currentItemIndex = nil
        cancelled = false
        isPaused = false
        pauseReason = ""
        skippedCount = 0

        var skipped = 0
        for item in newItems {
            if isDuplicate(item) {
                LogStore.shared.log("skipped duplicate: \(item.fileName)", level: .info)
                skipped += 1
                continue
            }
            items.append(item)
        }
        skippedCount = skipped
        if skipped > 0 {
            LogStore.shared.log("skipped \(skipped) duplicate file(s) already in library")
        }
    }

    /// Add more items to the end of the queue (duplicate-checked).
    func appendItems(_ newItems: [ImportItem]) {
        var skipped = 0
        for item in newItems {
            if isDuplicate(item) {
                LogStore.shared.log("skipped duplicate: \(item.fileName)", level: .info)
                skipped += 1
                continue
            }
            items.append(item)
        }
        skippedCount += skipped
        if skipped > 0 {
            LogStore.shared.log("skipped \(skipped) duplicate file(s) already in library")
        }
    }

    private func isDuplicate(_ item: ImportItem) -> Bool {
        LibraryStore.shared.tracks.contains { track in
            track.sourceFileName == item.fileName
                && track.bytes == item.fileSize
                && track.durationMs == item.durationMs
        }
    }

    // MARK: - Processing

    /// Start processing the queue sequentially. Holds SessionLock until the
    /// queue finishes, is paused, or is cancelled.
    func start() {
        guard !isProcessing, !items.isEmpty else { return }
        guard SessionLock.shared.acquire() else {
            LogStore.shared.log("Import queue refused: another operation is running", level: .error)
            return
        }
        cancelled = false
        isPaused = false
        isProcessing = true
        LogStore.shared.log("Import queue: starting \(items.count) item(s)", level: .success)
        Task {
            await runNext()
        }
    }

    /// Pause processing and wait for the user to retry.
    func pause(reason: String) {
        isPaused = true
        pauseReason = reason
        isProcessing = false
        LogStore.shared.log("Import queue: paused — \(reason)", level: .warning)
    }

    /// Resume after a pause (e.g. "Connection lost, retry").
    func resume() {
        guard isPaused, !cancelled else { return }
        isPaused = false
        pauseReason = ""
        isProcessing = true
        Task {
            await runNext()
        }
    }

    /// Cancel after the current song finishes. If paused, stops immediately.
    func cancel() {
        cancelled = true
        if isPaused {
            isPaused = false
            pauseReason = ""
            finishProcessing()
        }
        LogStore.shared.log("Import queue: cancel requested — will stop after current song", level: .info)
    }

    private func runNext() async {
        // Find the next non-terminal item.
        guard let index = items.firstIndex(where: {
            $0.status == .queued
        }) else {
            // Queue drained.
            finishProcessing()
            return
        }

        if cancelled {
            finishProcessing()
            return
        }

        currentItemIndex = index
        await processItem(at: index)
    }

    private func processItem(at index: Int) async {
        var item = items[index]

        // Converting step: ensure ALAC 16-bit stereo 44.1 kHz.
        item.status = .converting
        items[index] = item
        LogStore.shared.log("Import: converting \(item.fileName)", level: .info)

        let pushURL: URL
        do {
            pushURL = try await prepareALAC(url: item.sourceURL)
        } catch {
            item.status = .failed
            item.errorMessage = error.localizedDescription
            items[index] = item
            LogStore.shared.log("Import: conversion failed for \(item.fileName): \(error.localizedDescription)", level: .error)
            await runNext()
            return
        }

        // Uploading step: run push v2.
        item.status = .uploading
        items[index] = item
        LogStore.shared.log("Import: uploading \(item.fileName)", level: .info)

        let result = await runPushV2(
            fileURL: pushURL,
            title: item.title,
            artist: item.artist,
            album: item.album,
            durationMs: item.durationMs,
            sourceFormat: item.sourceFormat,
            fileExtension: pushURL.pathExtension
        )

        // Clean up the converted temp file if we created one (different from source).
        if pushURL.path != item.sourceURL.path {
            try? FileManager.default.removeItem(at: pushURL)
        }

        switch result {
        case .success(let importResult):
            item.status = .done
            item.result = importResult
            items[index] = item

            // Add to library.json with PIDs.
            let track = Track(
                trackPID: importResult.trackPID,
                albumPID: importResult.albumPID,
                artistPID: importResult.artistPID,
                assetID: importResult.assetID,
                title: item.title,
                artist: item.artist,
                album: item.album,
                durationMs: item.durationMs,
                format: "ALAC",
                sourceFileName: item.fileName,
                bytes: item.fileSize,
                status: .complete
            )
            LibraryStore.shared.add(track)
            LogStore.shared.log(
                "Import: added “\(item.fileName)” to library (trackPID=\(importResult.trackPID))",
                level: .success
            )

            // Delete the source import copy after success.
            try? FileManager.default.removeItem(at: item.sourceURL)
            await runNext()

        case .failure(let error):
            // If a push failed after metadata was sent, pending-assets.plist exists.
            if PendingAssetsStore.exists {
                item.status = .needsFinishing
                items[index] = item
                LogStore.shared.log(
                    "Import: \(item.fileName) needs finishing (pending assets)", level: .warning
                )
                await runNext()
                return
            }

            // Connection-level failure (no usable result JSON) → pause and retry.
            // Keep the item queued so runNext() picks it up again on resume.
            if case .noResultJSON = error {
                item.status = .queued
                items[index] = item
                pause(reason: "Connection lost, retry")
                return
            }

            // Any other failure → mark failed and continue.
            item.status = .failed
            item.errorMessage = error.localizedDescription
            items[index] = item
            LogStore.shared.log("Import: \(item.fileName) failed — \(error.localizedDescription)", level: .error)
            await runNext()
        }
    }

    private func finishProcessing() {
        isProcessing = false
        isPaused = false
        currentItemIndex = nil
        SessionLock.shared.release()
        LogStore.shared.log(
            "Import queue: complete — \(addedCount) added, \(skippedCount) skipped, \(failedCount) failed",
            level: .success
        )
    }

    // MARK: - Conversion

    /// Inspect the codec and convert to ALAC 16-bit stereo 44.1 kHz if needed.
    /// Returns the URL to push (the source if already ALAC, or a converted file).
    private func prepareALAC(url: URL) async throws -> URL {
        guard let codec = await PickerCoordinator.shared.inspectAudioCodec(url: url) else {
            throw ImportError.couldNotInspectCodec
        }

        let kAppleLosslessFormatFlag_16BitSourceData: UInt32 = 1
        let alacFlags16Bit = (codec.formatFlags & kAppleLosslessFormatFlag_16BitSourceData) == kAppleLosslessFormatFlag_16BitSourceData
        let isALAC = codec.formatID == 0x616C6163
            && codec.channels == 2
            && codec.sampleRate == 44100.0
            && alacFlags16Bit

        if isALAC {
            return url
        }

        guard let convertedURL = await PickerCoordinator.shared.convertToALAC(at: url) else {
            throw ImportError.conversionFailed
        }
        guard let convertedCodec = await PickerCoordinator.shared.inspectAudioCodec(url: convertedURL) else {
            throw ImportError.couldNotInspectConverted
        }
        let convertedAlac16Bit = (convertedCodec.formatFlags & kAppleLosslessFormatFlag_16BitSourceData) == kAppleLosslessFormatFlag_16BitSourceData
        let convertedIsALAC = convertedCodec.formatID == 0x616C6163
            && convertedCodec.channels == 2
            && convertedCodec.sampleRate == 44100.0
            && convertedAlac16Bit
        guard convertedIsALAC else {
            throw ImportError.conversionNotALAC
        }
        return convertedURL
    }

    /// Wrap the callback-based runPushV2 in a continuation.
    private func runPushV2(
        fileURL: URL,
        title: String,
        artist: String,
        album: String,
        durationMs: Int64,
        sourceFormat: String,
        fileExtension: String
    ) async -> Result<ImportResult, PushError> {
        await withCheckedContinuation { continuation in
            PushController.shared.runPushV2(
                fileURL: fileURL,
                title: title,
                artist: artist,
                album: album,
                durationMs: durationMs,
                audioFormat: sourceFormat,
                fileExtension: fileExtension
            ) { result in
                continuation.resume(returning: result.map { json in
                    ImportResult(
                        trackPID: json.trackPID,
                        albumPID: json.albumPID,
                        artistPID: json.artistPID,
                        assetID: json.assetID,
                        anchorBefore: json.anchorBefore,
                        anchorAfter: json.anchorAfter
                    )
                })
            }
        }
    }
}

enum ImportError: LocalizedError {
    case couldNotInspectCodec
    case conversionFailed
    case couldNotInspectConverted
    case conversionNotALAC

    var errorDescription: String? {
        switch self {
        case .couldNotInspectCodec: return "could not inspect audio codec"
        case .conversionFailed: return "conversion to ALAC failed"
        case .couldNotInspectConverted: return "could not inspect converted output"
        case .conversionNotALAC: return "converted output is not ALAC 16-bit stereo 44.1 kHz"
        }
    }
}
