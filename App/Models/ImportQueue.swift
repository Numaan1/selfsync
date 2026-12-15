// SPDX-License-Identifier: GPL-2.0-or-later
//
// ImportQueue: processes picked audio files sequentially through the
// existing selfsync_run_push_v2 FFI, one sync session per song.
// The queue does NOT hold the SessionLock — each song's push acquires and
// releases the SessionLock on its own via PushController.runPushV2.
// A queueActive flag disables UI buttons for the whole queue.
//
// States: queued → converting → uploading → done / failed / needsFinishing.
//
// "needs finishing" is used ONLY when a push sent metadata to the phone
// (FinishedSyncingMetadata was sent) but the push did not complete.
// Evidence: new entries in pending-assets.plist after the failure.
// Pushes refused or failed BEFORE metadata was sent (lock refusal,
// tunnel failure, conversion error, free-space refusal) are "failed - retry",
// never "needs finishing".

import AVFoundation
import Foundation

/// Asset IDs that must never be removed from pending-assets.plist:
/// the two known real pending IDs seeded by PendingAssetsStore.mergeLegacyAndSeed().
private let knownPendingAssetIDs: Set<String> = [
    "-7482138772736668768",
    "4534323996403462435",
]

@MainActor
final class ImportQueue: ObservableObject {
    static let shared = ImportQueue()

    /// Push service used for each song. Defaults to PushController.shared;
    /// tests can inject a mock.
    var pushService: PushServiceProtocol = PushController.shared

    init(pushService: PushServiceProtocol = PushController.shared) {
        self.pushService = pushService
    }

    /// Items waiting to be or currently being processed.
    @Published private(set) var items: [ImportItem] = []

    /// Whether the queue is actively processing. Used to disable UI buttons.
    @Published private(set) var isProcessing = false

    /// Whether processing is paused awaiting a retry.
    @Published private(set) var isPaused = false

    /// Reason shown when paused.
    @Published private(set) var pauseReason = ""

    /// Index of the item currently being processed, if any.
    @Published private(set) var currentItemIndex: Int?

    /// Number of duplicates skipped when building the queue.
    @Published private(set) var skippedCount = 0

    /// Number of items that need finishing (metadata was sent, push incomplete).
    @Published private(set) var needsFinishingCount = 0

    /// Number of items uploaded but awaiting the phone's SyncFinished confirmation.
    @Published private(set) var awaitingConfirmationCount = 0

    /// Number of items verified as committed to the phone (permanent file exists, Airlock gone).
    @Published private(set) var verifiedCount = 0

    /// Number of items whose verification was inconclusive.
    @Published private(set) var unverifiedCount = 0

    /// Pending asset IDs added during this queue session that belong to items
    /// in .needsFinishing state — these must NOT be cleaned up because the push
    /// reached the phone (metadata was sent, upload done) and the asset can be
    /// resumed via Finish pending.
    @Published private(set) var protectedPendingAssetIDs: Set<String> = []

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

    /// Asset IDs present in pending-assets.plist before the queue started.
    /// Used to detect new entries added by a push that sent metadata.
    private var pendingAssetIDsBeforeQueue: Set<String> = []

    // MARK: - Queue setup

    /// Replace the queue with new items, filtering out exact duplicates already
    /// in library.json (same filename + size + duration). Duplicates are logged
    /// as "skipped duplicate" and counted separately.
    /// - Parameter override: when true, skips the duplicate check entirely,
    ///   allowing re-queue of items that previously failed or are unverified.
    func setItems(_ newItems: [ImportItem], override: Bool = false) {
        items = []
        currentItemIndex = nil
        cancelled = false
        isPaused = false
        pauseReason = ""
        skippedCount = 0
        needsFinishingCount = 0
        awaitingConfirmationCount = 0
        verifiedCount = 0
        unverifiedCount = 0
        protectedPendingAssetIDs = []

        // Snapshot pending asset IDs before we start, so we can detect
        // new entries added by a push that sent metadata.
        pendingAssetIDsBeforeQueue = pendingAssetIDs()

        var skipped = 0
        for item in newItems {
            if !override && isDuplicate(item) {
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
    /// - Parameter override: when true, skips the duplicate check entirely,
    ///   allowing re-queue of items that previously failed or are unverified.
    func appendItems(_ newItems: [ImportItem], override: Bool = false) {
        var skipped = 0
        for item in newItems {
            if !override && isDuplicate(item) {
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
        // Check against library.json (title + artist + duration match).
        if LibraryStore.shared.tracks.contains(where: { track in
            track.title.lowercased() == item.title.lowercased()
                && track.artist.lowercased() == item.artist.lowercased()
                && track.durationMs == item.durationMs
        }) {
            return true
        }
        // Check against items already in this queue (earlier push attempts).
        if items.contains(where: { existing in
            existing.title.lowercased() == item.title.lowercased()
                && existing.artist.lowercased() == item.artist.lowercased()
                && existing.durationMs == item.durationMs
        }) {
            return true
        }
        return false
    }

    /// Returns the set of asset ID strings currently in pending-assets.plist.
    private func pendingAssetIDs() -> Set<String> {
        guard let data = try? Data(contentsOf: PendingAssetsStore.fileURL),
              let plist = try? PropertyListSerialization.propertyList(
                  from: data, options: [], format: nil),
              let dict = plist as? [String: Any] else {
            return []
        }
        return Set(dict.keys.compactMap { $0 })
    }

    // MARK: - Processing

    /// Start processing the queue sequentially. Does NOT hold SessionLock;
    /// each song's push acquires and releases it independently via
    /// PushController.runPushV2. Uses isProcessing to disable UI buttons.
    func start() {
        guard !isProcessing, !items.isEmpty else { return }
        cancelled = false
        isPaused = false
        isProcessing = true
        needsFinishingCount = 0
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
            // Conversion failed before any push: "failed - retry", never needsFinishing.
            item.status = .failed
            item.errorMessage = error.localizedDescription
            items[index] = item
            LogStore.shared.log("Import: conversion failed for \(item.fileName): \(error.localizedDescription)", level: .error)
            await runNext()
            return
        }

        // Uploading step: run push v2. Acquires/releases SessionLock itself.
        item.status = .uploading
        items[index] = item
        LogStore.shared.log("Import: uploading \(item.fileName)", level: .info)

        let result = await runPushV2(
            fileURL: pushURL,
            title: item.title,
            artist: item.artist,
            album: item.album,
            durationMs: item.durationMs,
            sourceFormat: "ALAC", // prepareALAC guarantees ALAC 16-bit stereo 44.1 kHz
            fileExtension: pushURL.pathExtension
        )

        // Clean up the converted temp file if we created one (different from source).
        if pushURL.path != item.sourceURL.path {
            try? FileManager.default.removeItem(at: pushURL)
        }

        switch result {
        case .success(let importResult):
            // Push completed: metadata sent and committed. Mark done — unless the
            // phone has not yet confirmed with SyncFinished, in which case the item
            // is "uploaded, awaiting confirmation" and the pending-assets entry is
            // kept (Rust side) for Finish pending resume.
            if importResult.syncStatus == "uploaded_awaiting_confirmation" {
                item.status = .awaitingConfirmation
                item.result = importResult
                items[index] = item
                awaitingConfirmationCount += 1
                // Track verification status for the summary.
                if importResult.verificationStatus == "verified" {
                    verifiedCount += 1
                } else {
                    unverifiedCount += 1
                }
                LogStore.shared.log(
                    "Import: “\(item.fileName)” uploaded, awaiting phone confirmation (sync_status=uploaded_awaiting_confirmation, verification=\(importResult.verificationStatus ?? "not_attempted"))",
                    level: .warning
                )
                await runNext()
                return
            }
            item.status = .done
            item.result = importResult
            items[index] = item
            // Track verification status for done items too.
            if importResult.verificationStatus == "verified" {
                verifiedCount += 1
            } else if importResult.verificationStatus == "unverified" {
                unverifiedCount += 1
            }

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
            // Determine whether metadata was actually sent to the phone.
            // Only a push that reached FinishedSyncingMetadata leaves a
            // pending-assets.plist entry that wasn't there before.
            let newPendingIDs = pendingAssetIDs().subtracting(pendingAssetIDsBeforeQueue)
                .subtracting(knownPendingAssetIDs)

            if !newPendingIDs.isEmpty {
                // Metadata was sent but push incomplete → needs finishing.
                item.status = .needsFinishing
                items[index] = item
                needsFinishingCount += 1
                protectedPendingAssetIDs.formUnion(newPendingIDs)
                LogStore.shared.log(
                    "Import: \(item.fileName) needs finishing (pending assets: \(newPendingIDs.sorted().joined(separator: ",")))",
                    level: .warning
                )
                await runNext()
                return
            }

            // Metadata was NOT sent → "failed - retry", never needsFinishing.
            // Connection-level failure → pause and offer retry.
            if case .noResultJSON = error {
                item.status = .queued
                items[index] = item
                pause(reason: "Connection lost, retry")
                return
            }

            // Any other failure (lock refusal, tunnel failure, etc.) → failed.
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
        // Log pending asset IDs (ids only, no paths) for device debugging.
        let currentPending = pendingAssetIDs()
        if !currentPending.isEmpty {
            LogStore.shared.log(
                "Import queue: pending-assets.plist contains \(currentPending.count) asset(s): \(currentPending.sorted().joined(separator: ","))",
                level: .info
            )
        }
        // Clean up pending-assets.plist entries that were added by queue pushes
        // which never reached the phone (not in the known real IDs).
        cleanupPendingAssets()
        LogStore.shared.log(
            "Import queue: complete — \(addedCount) added, \(skippedCount) skipped, \(needsFinishingCount) needs finishing, \(awaitingConfirmationCount) awaiting confirmation (\(verifiedCount) verified, \(unverifiedCount) unverified), \(failedCount) failed",
            level: .success
        )
    }

    /// Remove pending-assets.plist entries that were added by this queue session
    /// for pushes that never reached the phone. Never touches the two known real
    /// pending IDs.
    private func cleanupPendingAssets() {
        guard let data = try? Data(contentsOf: PendingAssetsStore.fileURL),
              let plist = try? PropertyListSerialization.propertyList(
                  from: data, options: [], format: nil),
              var dict = plist as? [String: Any] else {
            return
        }

        var removed = false
        for key in dict.keys where !knownPendingAssetIDs.contains(key) {
            // Skip entries belonging to items that reached the phone
            // (needsFinishing) — they can be resumed via Finish pending.
            if protectedPendingAssetIDs.contains(key) {
                continue
            }
            // Only remove entries that were added during this queue session
            // (i.e., not present before the queue started).
            if !pendingAssetIDsBeforeQueue.contains(key) {
                dict.removeValue(forKey: key)
                removed = true
                LogStore.shared.log(
                    "Import queue: removed stale pending asset \(key) (push never reached the phone)",
                    level: .info
                )
            }
        }

        if removed {
            do {
                try FileManager.default.createDirectory(
                    at: PendingAssetsStore.fileURL.deletingLastPathComponent(),
                    withIntermediateDirectories: true
                )
                let outData = try PropertyListSerialization.data(
                    fromPropertyList: dict, format: .binary, options: 0
                )
                try outData.write(to: PendingAssetsStore.fileURL, options: .atomic)
            } catch {
                NSLog("[SelfSync] ImportQueue.cleanupPendingAssets failed: \(error)")
            }
        }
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
            pushService.runPushV2(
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
                        anchorAfter: json.anchorAfter,
                        syncStatus: json.syncStatus,
                        verificationStatus: json.verificationStatus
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
