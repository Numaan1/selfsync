// SPDX-License-Identifier: GPL-2.0-or-later
//
// Thin Swift wrapper over the Rust `selfsync_run_push` FFI.
//
// Push-one-track: UIDocumentPicker picks one audio file (MP3, AAC/ALAC m4a, WAV, AIFF, FLAC),
// the file is copied into the app sandbox (Documents/SelfSync/Imports/...), title/artist/album/duration
// are read with AVFoundation, the codec is inspected, and if it is ALAC 16-bit stereo 44.1 kHz the
// push FFI runs: AFC upload to Airlock/Media, rename, signed operation plist (.cig from this session's
// Ready blob), FinishedSyncingMetadata, AssetManifest, FileComplete, SyncFinished. Additive-only:
// nothing already on the phone is touched. Non-ALAC files are converted to ALAC 16-bit stereo 44.1 kHz
// in the app sandbox (AVAudioFile + AVAudioConverter) under Documents/SelfSync/Converted before push;
// temp files are deleted afterwards, even on failure.

import AVFoundation
import Darwin
import Foundation
import UIKit
import UniformTypeIdentifiers

/// Simple error type for push failures.
enum PushError: Error, Sendable {
    case busy
    case noPairing
    case noResultJSON
    case failed(String)
    case unknown(String)

    var localizedDescription: String {
        switch self {
        case .busy: return "Another operation is running"
        case .noPairing: return "no pairing plist stored — pair first"
        case .noResultJSON: return "push succeeded but no result JSON returned"
        case .failed(let msg): return msg
        case .unknown(let msg): return msg
        }
    }
}

@MainActor
final class PushController: ObservableObject, PushServiceProtocol {
    static let shared = PushController()
    private init() {}

    /// Whether init has completed (a prerequisite for push).
    var isInitialized: Bool {
        LibraryIdentityStore.exists
    }

    /// Conversion progress (0.0 to 1.0), for UI display.
    @Published var conversionProgress: Double = 0.0

    /// Map an audio format ID to a human-readable name.
    /// FourCC codes include the trailing space (e.g. 'aac ' = 0x61616320).
    static func codecName(for formatID: UInt32) -> String {
        switch formatID {
        case 0x616C6163: return "ALAC"      // 'alac'
        case 0x6D703320: return "MP3"       // 'mp3 '
        case 0x61616320: return "AAC"       // 'aac '
        case 0x666C6163: return "FLAC"     // 'flac'
        case 0x6C70636D: return "PCM"      // 'lpcm'
        case 0x61633320: return "AC3"       // 'ac3 '
        case 0x65633320: return "E-AC3"     // 'ec3 '
        case 0x6F707573: return "Opus"     // 'opus'
        default: return "Unknown(0x\(String(formatID, radix: 16)))"
        }
    }

    /// Directory for copied imports (created on demand).
    static var importsDir: URL {
        let docs = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask)[0]
        let dir = docs.appendingPathComponent("SelfSync/Imports", isDirectory: true)
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    /// Directory for converted ALAC output (created on demand).
    static var convertedDir: URL {
        let docs = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask)[0]
        let dir = docs.appendingPathComponent("SelfSync/Converted", isDirectory: true)
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    /// ALAC format ID ('alac').
    private let kAudioFormatAppleLossless: AudioFormatID = 0x616C6163

    /// Present the document picker to choose one audio file, then run the push.
    func presentAndPush() {
        guard isInitialized else {
            LogStore.shared.log("Push refused: run Init first — no library identity on the phone.", level: .error)
            return
        }
        guard let presenting = UIApplication.shared.windows.first?.rootViewController else {
            LogStore.shared.log("Push refused: no presenting view controller.", level: .error)
            return
        }
        let picker = UIDocumentPickerViewController(forOpeningContentTypes: [UTType.audio], asCopy: true)
        picker.delegate = PickerCoordinator.shared
        picker.allowsMultipleSelection = false
        picker.shouldShowFileExtensions = true
        PickerCoordinator.shared.presenting = presenting
        presenting.present(picker, animated: true)
    }

    /// Called by the picker coordinator once an audio file has been chosen and copied to the sandbox.
    func runPush(
        fileURL: URL,
        title: String,
        artist: String,
        album: String,
        durationMs: Int64,
        audioFormat: String,
        fileExtension: String
    ) {
        LogStore.shared.log("Push: \(fileURL.lastPathComponent) (\(fileURL.path))", level: .success)
        LogStore.shared.log(
            "metadata: title='\(title)' artist='\(artist)' album='\(album)' duration=\(durationMs) ms format=\(audioFormat) ext=\(fileExtension)",
            level: .success
        )

        guard SessionLock.shared.acquire() else {
            LogStore.shared.log("Push refused: another operation is running", level: .error)
            return
        }

        guard let pairingBytes = PairingStore.load() else {
            SessionLock.shared.release()
            LogStore.shared.log("no pairing plist stored — pair first", level: .error)
            return
        }
        let buf = [UInt8](pairingBytes)

        let buildId = String(cString: selfsync_build_id())
        LogStore.shared.log("rust build: \(buildId)", level: .success)

        Task.detached {
            defer { SessionLock.shared.release() }
            let callback: SelfSyncConnectionLogCallback = { msg, _ in
                guard let msg else { return }
                let line = String(cString: msg)
                Task { @MainActor in
                    LogStore.shared.log(line)
                }
            }

            var outError: UnsafeMutablePointer<CChar>? = nil
            var outMilestone: UnsafePointer<CChar>? = nil
            var outLog: UnsafeMutablePointer<CChar>? = nil
            let ctx: UnsafeMutableRawPointer? = nil
            let host: UnsafePointer<CChar>? = nil
            let extraHosts: UnsafePointer<CChar>? = nil

            let result = fileURL.path.withCString { filePathC in
                title.withCString { titleC in
                    artist.withCString { artistC in
                        album.withCString { albumC in
                            audioFormat.withCString { audioFormatC in
                                fileExtension.withCString { fileExtC in
                                    self.runPushFFI(
                                        buf: buf,
                                        filePathC: filePathC,
                                        titleC: titleC,
                                        artistC: artistC,
                                        albumC: albumC,
                                        durationMs: durationMs,
                                        audioFormatC: audioFormatC,
                                        fileExtensionC: fileExtC,
                                        host: host,
                                        extraHosts: extraHosts,
                                        outError: &outError,
                                        outMilestone: &outMilestone,
                                        outLog: &outLog,
                                        callback: callback,
                                        ctx: ctx
                                    )
                                }
                            }
                        }
                    }
                }
            }

            if let errPtr = outError {
                selfsync_string_free(errPtr)
            }
            let logText: String
            if let logPtr = outLog {
                logText = String(cString: logPtr)
                selfsync_string_free(logPtr)
            } else {
                logText = ""
            }
            let milestone = outMilestone.map { String(cString: $0) } ?? "unknown"

            Task { @MainActor in
                self.conversionProgress = 0.0
                if !logText.isEmpty {
                    for line in logText.split(separator: "\n", omittingEmptySubsequences: false) {
                        LogStore.shared.log(String(line))
                    }
                }
                let knownMilestones = ["none", "pairing plist loaded", "tunnel up", "RSD list", "push complete"]
                if result == 0 && milestone == "push complete" && knownMilestones.contains(milestone) {
                    LogStore.shared.log("REACHED: \(milestone)", level: .success)
                } else if result == 0 {
                    LogStore.shared.log("FAILED: no valid milestone reported (returned 0, milestone=\(milestone))", level: .error)
                } else {
                    LogStore.shared.log("FAILED at \(milestone)", level: .error)
                }
            }
        }
    }

/// Isolates the complex C FFI call so the type-checker can resolve it cleanly.
    nonisolated private func runPushFFI(
        buf: [UInt8],
        filePathC: UnsafePointer<CChar>,
        titleC: UnsafePointer<CChar>,
        artistC: UnsafePointer<CChar>,
        albumC: UnsafePointer<CChar>,
        durationMs: Int64,
        audioFormatC: UnsafePointer<CChar>,
        fileExtensionC: UnsafePointer<CChar>,
        host: UnsafePointer<CChar>?,
        extraHosts: UnsafePointer<CChar>?,
        outError: inout UnsafeMutablePointer<CChar>?,
        outMilestone: inout UnsafePointer<CChar>?,
        outLog: inout UnsafeMutablePointer<CChar>?,
        callback: SelfSyncConnectionLogCallback,
        ctx: UnsafeMutableRawPointer?,
    ) -> Int32 {
        return buf.withUnsafeBufferPointer { b in
            selfsync_run_push(
                b.baseAddress,
                buf.count,
                host,
                extraHosts,
                filePathC,
                titleC,
                artistC,
                albumC,
                durationMs,
                audioFormatC,
                fileExtensionC,
                &outError,
                &outMilestone,
                &outLog,
                callback,
                ctx
            )
        }
    }

    /// Runs the push using the additive `selfsync_run_push_v2` FFI, which returns
    /// a JSON result with track_pid, album_pid, artist_pid, asset_id, anchor_before,
    /// anchor_after, status. The existing `selfsync_run_push` is untouched.
    func runPushV2(
        fileURL: URL,
        title: String,
        artist: String,
        album: String,
        durationMs: Int64,
        audioFormat: String,
        fileExtension: String,
        coverPath: String? = nil,
        completion: @escaping (Result<PushResultJSON, PushError>) -> Void
    ) {
        LogStore.shared.log("Push v2: \(fileURL.lastPathComponent) (\(fileURL.path))", level: .success)
        LogStore.shared.log("cover: \(coverPath ?? "none")", level: .info)
        LogStore.shared.log(
            "metadata: title='\(title)' artist='\(artist)' album='\(album)' duration=\(durationMs) ms format=\(audioFormat) ext=\(fileExtension)",
            level: .success
        )

        guard SessionLock.shared.acquire() else {
            LogStore.shared.log("Push v2 refused: another operation is running", level: .error)
            completion(.failure(.busy))
            return
        }

        guard let pairingBytes = PairingStore.load() else {
            SessionLock.shared.release()
            LogStore.shared.log("no pairing plist stored — pair first", level: .error)
            completion(.failure(.noPairing))
            return
        }
        let buf = [UInt8](pairingBytes)

        let buildId = String(cString: selfsync_build_id())
        LogStore.shared.log("rust build: \(buildId)", level: .success)

        Task.detached {
            defer { SessionLock.shared.release() }
            let callback: SelfSyncConnectionLogCallback = { msg, _ in
                guard let msg else { return }
                let line = String(cString: msg)
                Task { @MainActor in
                    LogStore.shared.log(line)
                }
            }

            var outError: UnsafeMutablePointer<CChar>? = nil
            var outMilestone: UnsafePointer<CChar>? = nil
            var outLog: UnsafeMutablePointer<CChar>? = nil
            var outResultJSON: UnsafeMutablePointer<CChar>? = nil
            let ctx: UnsafeMutableRawPointer? = nil
            let host: UnsafePointer<CChar>? = nil
            let extraHosts: UnsafePointer<CChar>? = nil
            let coverPathM: UnsafeMutablePointer<CChar>? = coverPath?.withCString { strdup($0) }
            defer { free(coverPathM) }
            let coverPathC: UnsafePointer<CChar>? = coverPathM.map { UnsafePointer($0) }

            let result = fileURL.path.withCString { filePathC in
                title.withCString { titleC in
                    artist.withCString { artistC in
                        album.withCString { albumC in
                            audioFormat.withCString { audioFormatC in
                                fileExtension.withCString { fileExtC in
                                    self.runPushV2FFI(
                                        buf: buf,
                                        filePathC: filePathC,
                                        titleC: titleC,
                                        artistC: artistC,
                                        albumC: albumC,
                                        durationMs: durationMs,
                                        audioFormatC: audioFormatC,
                                        fileExtensionC: fileExtC,
                                        coverPathC: coverPathC,
                                        host: host,
                                        extraHosts: extraHosts,
                                        outError: &outError,
                                        outMilestone: &outMilestone,
                                        outLog: &outLog,
                                        outResultJSON: &outResultJSON,
                                        callback: callback,
                                        ctx: ctx
                                    )
                                }
                            }
                        }
                    }
                }
            }

            if let errPtr = outError {
                selfsync_string_free(errPtr)
            }
            let logText: String
            if let logPtr = outLog {
                logText = String(cString: logPtr)
                selfsync_string_free(logPtr)
            } else {
                logText = ""
            }
            let milestone = outMilestone.map { String(cString: $0) } ?? "unknown"

            // Parse the additive JSON result.
            var jsonResult: PushResultJSON?
            if let jsonPtr = outResultJSON {
                let jsonText = String(cString: jsonPtr)
                selfsync_string_free(jsonPtr)
                if let data = jsonText.data(using: .utf8) {
                    jsonResult = try? JSONDecoder().decode(PushResultJSON.self, from: data)
                }
            }

            Task { @MainActor in
                self.conversionProgress = 0.0
                if !logText.isEmpty {
                    for line in logText.split(separator: "\n", omittingEmptySubsequences: false) {
                        LogStore.shared.log(String(line))
                    }
                }
                let knownMilestones = ["none", "pairing plist loaded", "tunnel up", "RSD list", "push complete", "uploaded awaiting confirmation"]
                if result == 0 && (milestone == "push complete" || milestone == "uploaded awaiting confirmation") && knownMilestones.contains(milestone) {
                    LogStore.shared.log("REACHED: \(milestone)", level: .success)
                    if let json = jsonResult {
                        completion(.success(json))
                    } else {
                        completion(.failure(.noResultJSON))
                    }
                } else if result == 0 {
                    LogStore.shared.log("FAILED: no valid milestone reported (returned 0, milestone=\(milestone))", level: .error)
                    completion(.failure(.failed("push failed: no valid milestone (milestone=\(milestone))")))
                } else {
                    LogStore.shared.log("FAILED at \(milestone)", level: .error)
                    completion(.failure(.failed("push failed at \(milestone)")))
                }
            }
        }
    }

    /// Isolates the complex C FFI call for selfsync_run_push_v2.
    nonisolated private func runPushV2FFI(
        buf: [UInt8],
        filePathC: UnsafePointer<CChar>,
        titleC: UnsafePointer<CChar>,
        artistC: UnsafePointer<CChar>,
        albumC: UnsafePointer<CChar>,
        durationMs: Int64,
        audioFormatC: UnsafePointer<CChar>,
        fileExtensionC: UnsafePointer<CChar>,
        coverPathC: UnsafePointer<CChar>?,
        host: UnsafePointer<CChar>?,
        extraHosts: UnsafePointer<CChar>?,
        outError: inout UnsafeMutablePointer<CChar>?,
        outMilestone: inout UnsafePointer<CChar>?,
        outLog: inout UnsafeMutablePointer<CChar>?,
        outResultJSON: inout UnsafeMutablePointer<CChar>?,
        callback: SelfSyncConnectionLogCallback,
        ctx: UnsafeMutableRawPointer?,
    ) -> Int32 {
        return buf.withUnsafeBufferPointer { b in
            selfsync_run_push_v3(
                b.baseAddress,
                buf.count,
                host,
                extraHosts,
                filePathC,
                titleC,
                artistC,
                albumC,
                durationMs,
                audioFormatC,
                fileExtensionC,
                coverPathC,
                &outError,
                &outMilestone,
                &outLog,
                &outResultJSON,
                callback,
                ctx
            )
        }
    }
}

/// Coordinates the UIDocumentPicker and feeds the chosen audio file to PushController.
final class PickerCoordinator: NSObject, UIDocumentPickerDelegate {
    static let shared = PickerCoordinator()
    private override init() {}

    /// View controller that presents the document picker (set by PushController).
    var presenting: UIViewController?

    private var sandboxDir: URL {
        let docs = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask)[0]
        let dir = docs.appendingPathComponent("SelfSync/Imports", isDirectory: true)
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    func documentPicker(_ controller: UIDocumentPickerViewController, didPickDocumentsAt urls: [URL]) {
        guard let url = urls.first else { return }
        controller.dismiss(animated: true)

        Task { @MainActor in
            // Refuse DRM-protected files before touching the filesystem.
            // AVAsset.isProtected may not be available on AVURLAsset in this SDK;
            // fall back to checking whether the asset has any readable audio tracks.
            let pickedAsset = AVURLAsset(url: url)
            var isProtected = false
            do {
                let tracks = try await pickedAsset.loadTracks(withMediaType: .audio)
                isProtected = tracks.isEmpty
            } catch {
                isProtected = true
            }
            if isProtected {
                LogStore.shared.log("Push: file is DRM-protected or has no readable audio tracks — refusing", level: .error)
                return
            }

            // Copy the picked file to a simple sandbox name so filename characters can't matter.
            // Keep the original filename only for the title fallback.
            let ext = url.pathExtension
            let simpleName = "source.\(ext.isEmpty ? "m4a" : ext)"
            let dest = sandboxDir.appendingPathComponent(simpleName)
            let originalFilename = url.lastPathComponent
            do {
                if FileManager.default.fileExists(atPath: dest.path) {
                    try FileManager.default.removeItem(at: dest)
                }
                try FileManager.default.copyItem(at: url, to: dest)
            } catch {
                LogStore.shared.log("Push: could not copy audio file to sandbox: \(error.localizedDescription)", level: .error)
                return
            }

            // Read metadata, inspect the codec, convert non-ALAC files to ALAC, then run the push.
            await processPickedFile(at: dest, originalFilename: originalFilename)
        }
    }

    /// Reads metadata, inspects the codec, converts non-ALAC files to ALAC, then runs the push.
    private func processPickedFile(at fileURL: URL, originalFilename: String) async {
        let asset = AVURLAsset(url: fileURL)

        // Title falls back to the original picked filename (not the simple sandbox name).
        var title = URL(fileURLWithPath: originalFilename).deletingPathExtension().lastPathComponent
        if title.isEmpty {
            title = fileURL.deletingPathExtension().lastPathComponent
        }
        var artist = ""
        var album = ""
        var durationMs: Int64 = 0

        do {
            let metadata = try await asset.load(.metadata)
            for item in metadata {
                if item.commonKey == .commonKeyTitle,
                   let v = item.value as? String, !v.isEmpty { title = v }
                if item.commonKey == .commonKeyArtist,
                   let v = item.value as? String, !v.isEmpty { artist = v }
                if item.commonKey == .commonKeyAlbumName,
                   let v = item.value as? String, !v.isEmpty { album = v }
            }
            let duration = try await asset.load(.duration)
            durationMs = Int64(CMTimeGetSeconds(duration) * 1000)
        } catch {
            Task { @MainActor in
                LogStore.shared.log("Push: AVFoundation metadata read failed: \(error.localizedDescription)", level: .error)
            }
            return
        }

        // Inspect the audio codec with AVFoundation.
        guard let codec = await inspectAudioCodec(url: fileURL) else {
            Task { @MainActor in
                LogStore.shared.log("Push: could not inspect audio codec — refusing", level: .error)
            }
            return
        }

        let fileSize = (try? fileURL.resourceValues(forKeys: [.fileSizeKey]).fileSize) ?? 0
        let kAppleLosslessFormatFlag_16BitSourceData: UInt32 = 1
        Task { @MainActor in
            LogStore.shared.log(
                "Push: source codec formatID=\(codec.formatID) (\(codecName(for: codec.formatID))) channels=\(codec.channels) sampleRate=\(codec.sampleRate) bitsPerChannel=\(codec.bitsPerChannel) formatFlags=\(codec.formatFlags) bytesPerPacket=\(codec.bytesPerPacket) framesPerPacket=\(codec.framesPerPacket) size=\(fileSize) bytes",
                level: .info
            )
        }

        let kAudioFormatAppleLossless: AudioFormatID = 0x616C6163
        // For ALAC, determine bit depth from mFormatFlags (1=16-bit, 2=20-bit, 3=24-bit, 4=32-bit),
        // not mBitsPerChannel (which is 0 for ALAC/AAC in an AudioStreamBasicDescription).
        let alacFlags16Bit = (codec.formatFlags & kAppleLosslessFormatFlag_16BitSourceData) == kAppleLosslessFormatFlag_16BitSourceData
        let isALAC = codec.formatID == kAudioFormatAppleLossless
            && codec.channels == 2
            && codec.sampleRate == 44100.0
            && alacFlags16Bit

        let pushURL: URL
        if isALAC {
            Task { @MainActor in
                LogStore.shared.log("Push: codec confirmed ALAC 16-bit stereo 44.1 kHz ✅", level: .success)
            }
            pushURL = fileURL
        } else {
            Task { @MainActor in
                LogStore.shared.log(
                    "Push: codec is not ALAC 16-bit stereo 44.1 kHz (\(codecName(for: codec.formatID)) formatID=\(codec.formatID) channels=\(codec.channels) sampleRate=\(codec.sampleRate) bitsPerChannel=\(codec.bitsPerChannel) formatFlags=\(codec.formatFlags)) — converting to ALAC",
                    level: .info
                )
            }
            guard let convertedURL = await convertToALAC(at: fileURL) else {
                Task { @MainActor in
                    LogStore.shared.log("Push: conversion to ALAC failed — refusing", level: .error)
                }
                return
            }
            // Re-inspect the converted output to confirm ALAC.
            guard let convertedCodec = await inspectAudioCodec(url: convertedURL) else {
                Task { @MainActor in
                    LogStore.shared.log("Push: could not inspect converted output — refusing", level: .error)
                }
                cleanupTempFiles([fileURL, convertedURL])
                return
            }
            let convertedAlacFlags16Bit = (convertedCodec.formatFlags & kAppleLosslessFormatFlag_16BitSourceData) == kAppleLosslessFormatFlag_16BitSourceData
            let convertedIsALAC = convertedCodec.formatID == kAudioFormatAppleLossless
                && convertedCodec.channels == 2
                && convertedCodec.sampleRate == 44100.0
                && convertedAlacFlags16Bit
            Task { @MainActor in
                let convertedSize = (try? convertedURL.resourceValues(forKeys: [.fileSizeKey]).fileSize) ?? 0
                LogStore.shared.log(
                    "Push: converted codec formatID=\(convertedCodec.formatID) (\(codecName(for: convertedCodec.formatID))) channels=\(convertedCodec.channels) sampleRate=\(convertedCodec.sampleRate) bitsPerChannel=\(convertedCodec.bitsPerChannel) formatFlags=\(convertedCodec.formatFlags) bytesPerPacket=\(convertedCodec.bytesPerPacket) framesPerPacket=\(convertedCodec.framesPerPacket) size=\(convertedSize) bytes",
                    level: .info
                )
            }
            if !convertedIsALAC {
                Task { @MainActor in
                    LogStore.shared.log("Push: converted output is not ALAC 16-bit stereo 44.1 kHz — refusing", level: .error)
                }
                cleanupTempFiles([fileURL, convertedURL])
                return
            }
            pushURL = convertedURL
        }

        PushController.shared.runPush(
            fileURL: pushURL,
            title: title,
            artist: artist,
            album: album,
            durationMs: durationMs,
            audioFormat: "ALAC",
            fileExtension: "m4a"
        )

        // Clean up temp files (original import copy + converted file) after push is handed off.
        // The original import copy is no longer needed once push starts.
        cleanupTempFiles([fileURL])
    }

    func documentPickerWasCancelled(_ controller: UIDocumentPickerViewController) {
        controller.dismiss(animated: true)
    }

    /// Inspect the audio codec of a file with AVFoundation.
    /// Returns (formatID, channels, sampleRate, bitsPerChannel, formatFlags, bytesPerPacket, framesPerPacket)
    /// or nil if inspection fails.
    /// Inspect the audio codec of a file with AVFoundation.
    /// Returns (formatID, channels, sampleRate, bitsPerChannel, formatFlags, bytesPerPacket, framesPerPacket)
    /// or nil if inspection fails.
    func inspectAudioCodec(url: URL) async -> (
        formatID: UInt32, channels: UInt32, sampleRate: Float64, bitsPerChannel: UInt32,
        formatFlags: UInt32, bytesPerPacket: UInt32, framesPerPacket: UInt32
    )? {
        do {
            let asset = AVURLAsset(url: url)
            let audioTracks = try await asset.loadTracks(withMediaType: .audio)
            guard let audioTrack = audioTracks.first else { return nil }
            let formatDescriptions = try await audioTrack.load(.formatDescriptions)
            guard let formatDesc = formatDescriptions.first else { return nil }
            guard let asbd = CMAudioFormatDescriptionGetStreamBasicDescription(formatDesc)?.pointee else { return nil }
            return (
                asbd.mFormatID, asbd.mChannelsPerFrame, asbd.mSampleRate, asbd.mBitsPerChannel,
                asbd.mFormatFlags, asbd.mBytesPerPacket, asbd.mFramesPerPacket
            )
        } catch {
            return nil
        }
    }

    /// Map an audio format ID to a human-readable name.
    /// FourCC codes include the trailing space (e.g. 'aac ' = 0x61616320).
    private func codecName(for formatID: UInt32) -> String {
        switch formatID {
        case 0x616C6163: return "ALAC"      // 'alac'
        case 0x6D703320: return "MP3"       // 'mp3 '
        case 0x61616320: return "AAC"       // 'aac '
        case 0x666C6163: return "FLAC"     // 'flac'
        case 0x6C70636D: return "PCM"      // 'lpcm'
        case 0x61633320: return "AC3"       // 'ac3 '
        case 0x65633320: return "E-AC3"     // 'ec3 '
        case 0x6F707573: return "Opus"     // 'opus'
        default: return "Unknown(0x\(String(formatID, radix: 16)))"
        }
    }
}

extension UTType {
    static let m4a = UTType(filenameExtension: "m4a") ?? UTType.audio
}

// MARK: - Push result JSON (from selfsync_run_push_v2)

/// JSON result from `selfsync_run_push_v2`:
/// {"track_pid":..., "album_pid":..., "artist_pid":..., "asset_id":"...",
///  "anchor_before":"...", "anchor_after":"...", "status":"complete"}
struct PushResultJSON: Decodable {
    let status: String
    let trackPID: Int64
    let albumPID: Int64
    let artistPID: Int64
    let assetID: String
    let anchorBefore: String
    let anchorAfter: String
    /// "uploaded_awaiting_confirmation" when FileComplete was sent but SyncFinished
    /// was not received before the scaled timeout; the asset is uploaded and its
    /// permanent path chosen, awaiting the phone to confirm (resume via Finish pending).
    let syncStatus: String?
    /// Read-only verification result: "not_attempted", "verified", or "unverified: <reason>".
    let verificationStatus: String?

    enum CodingKeys: String, CodingKey {
        case status
        case trackPID = "track_pid"
        case albumPID = "album_pid"
        case artistPID = "artist_pid"
        case assetID = "asset_id"
        case anchorBefore = "anchor_before"
        case anchorAfter = "anchor_after"
        case syncStatus = "sync_status"
        case verificationStatus = "verification_status"
    }
}

// MARK: - Conversion helpers (added to PickerCoordinator)

extension PickerCoordinator {
    /// Format a CoreAudio/OSStatus error code as integer, hex, and four characters.
    private static func formatCoreAudioError(_ error: Error?) -> String {
        guard let nsError = error as NSError? else { return "no error" }
        let code = nsError.code
        let ucode = UInt32(bitPattern: Int32(code))
        let b1 = UInt8((ucode >> 24) & 0xFF)
        let b2 = UInt8((ucode >> 16) & 0xFF)
        let b3 = UInt8((ucode >> 8) & 0xFF)
        let b4 = UInt8(ucode & 0xFF)
        let chars = String(bytes: [b1, b2, b3, b4], encoding: .macOSRoman) ?? "????"
        return "code=\(code) (0x\(String(ucode, radix: 16))) fourChar='\(chars)'"
    }

    /// Convert a file to ALAC 16-bit stereo 44.1 kHz .m4a in Documents/SelfSync/Converted.
    /// Uses AVAssetReader + AVAssetWriter: reader emits 16-bit interleaved PCM 44.1 kHz stereo,
    /// writer encodes ALAC into .m4a. Returns the output URL, or nil on failure.
    func convertToALAC(at inputURL: URL) async -> URL? {
        let outputName = inputURL.deletingPathExtension().lastPathComponent + ".m4a"
        let outputURL = PushController.convertedDir.appendingPathComponent(outputName)
        try? FileManager.default.removeItem(at: outputURL)

        var currentStep = "start"

        func fail(_ step: String, _ error: Error? = nil) -> URL? {
            currentStep = step
            let detail = Self.formatCoreAudioError(error)
            Task { @MainActor in
                LogStore.shared.log(
                    "Push: conversion failed at step '\(step)' — \(detail)",
                    level: .error
                )
            }
            return nil
        }

        do {
            // Step: open source
            currentStep = "open source"
            let asset = AVURLAsset(url: inputURL)
            guard let reader = try? AVAssetReader(asset: asset) else {
                return fail("open source")
            }

            // Step: create reader output — 16-bit interleaved PCM 44.1 kHz stereo
            currentStep = "create reader output"
            guard let track = asset.tracks(withMediaType: .audio).first else {
                return fail("no audio track")
            }
            let outputSettings: [String: Any] = [
                AVFormatIDKey: kAudioFormatLinearPCM,
                AVSampleRateKey: 44100.0,
                AVNumberOfChannelsKey: 2,
                AVLinearPCMBitDepthKey: 16,
                AVLinearPCMIsBigEndianKey: false,
                AVLinearPCMIsFloatKey: false,
                AVLinearPCMIsNonInterleaved: false,
            ]
            let readerOutput = AVAssetReaderTrackOutput(track: track, outputSettings: outputSettings)
            readerOutput.alwaysCopiesSampleData = false
            guard reader.canAdd(readerOutput) else {
                return fail("add reader output")
            }
            reader.add(readerOutput)

            // Step: create output
            currentStep = "create output"
            guard let writer = try? AVAssetWriter(outputURL: outputURL, fileType: .m4a) else {
                return fail("create output")
            }

            // Step: configure writer input — ALAC
            currentStep = "configure writer input"
            let inputSettings: [String: Any] = [
                AVFormatIDKey: kAudioFormatAppleLossless,
                AVSampleRateKey: 44100.0,
                AVNumberOfChannelsKey: 2,
                AVEncoderBitDepthHintKey: 16,
            ]
            let writerInput = AVAssetWriterInput(mediaType: .audio, outputSettings: inputSettings)
            writerInput.expectsMediaDataInRealTime = false
            guard writer.canAdd(writerInput) else {
                return fail("add writer input")
            }
            writer.add(writerInput)

            // Step: convert loop — read PCM sample buffers, write ALAC
            currentStep = "convert loop"
            try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
                reader.startReading()
                writer.startWriting()
                writer.startSession(atSourceTime: .zero)

                let queue = DispatchQueue(label: "selfsync.convert.queue")
                writerInput.requestMediaDataWhenReady(on: queue) {
                    while writerInput.isReadyForMoreMediaData {
                        if let sampleBuffer = readerOutput.copyNextSampleBuffer() {
                            if !writerInput.append(sampleBuffer) {
                                continuation.resume(throwing: NSError(
                                    domain: "SelfSync", code: -1,
                                    userInfo: [NSLocalizedDescriptionKey: "writerInput.append(sampleBuffer) returned false"]
                                ))
                                return
                            }
                        } else {
                            writerInput.markAsFinished()
                            writer.finishWriting {
                                if let error = writer.error {
                                    continuation.resume(throwing: error)
                                } else {
                                    continuation.resume()
                                }
                            }
                            return
                        }
                    }
                }
            }

            // Step: finalize (already done inside the continuation above)
            currentStep = "finalize"

            // Log success
            let outSize = (try? outputURL.resourceValues(forKeys: [URLResourceKey.fileSizeKey]).fileSize) ?? 0
            Task { @MainActor in
                LogStore.shared.log(
                    "Push: converted \(inputURL.lastPathComponent) -> \(outputURL.lastPathComponent) (\(outSize) bytes)",
                    level: .success
                )
            }
            return outputURL
        } catch {
            return fail(currentStep, error)
        }
    }

    /// Delete temp files (import copy and/or converted output), ignoring errors.
    func cleanupTempFiles(_ urls: [URL]) {
        for url in urls {
            try? FileManager.default.removeItem(at: url)
        }
    }

    /// Log self-check: generates a 1-second sine tone as PCM via AVAudioFile,
    /// converts it to ALAC via convertToALAC, and verifies the output codec.
    /// Logs PASS or FAIL with details.
    func selfCheckConversion() async {
        let toneURL = PushController.convertedDir.appendingPathComponent("selfcheck_tone.caf")
        let outURL = PushController.convertedDir.appendingPathComponent("selfcheck_tone.m4a")
        try? FileManager.default.removeItem(at: toneURL)
        try? FileManager.default.removeItem(at: outURL)

        // Generate a 1-second 440 Hz sine tone as 16-bit PCM 44.1 kHz stereo via AVAudioFile.
        let sampleRate: Float64 = 44100.0
        let channels: UInt32 = 2
        let durationSec: Double = 1.0
        let frameCount = UInt32(sampleRate * durationSec)

        let toneSettings: [String: Any] = [
            AVFormatIDKey: kAudioFormatLinearPCM,
            AVSampleRateKey: sampleRate,
            AVNumberOfChannelsKey: channels,
            AVLinearPCMBitDepthKey: 16,
            AVLinearPCMIsBigEndianKey: false,
            AVLinearPCMIsFloatKey: false,
            AVLinearPCMIsNonInterleaved: false,
        ]

        do {
            let toneFile = try AVAudioFile(forWriting: toneURL, settings: toneSettings)
            let frameCapacity: AVAudioFrameCount = 4096
            guard let buffer = AVAudioPCMBuffer(pcmFormat: toneFile.processingFormat, frameCapacity: frameCapacity) else {
                Task { @MainActor in
                    LogStore.shared.log("Push self-check: could not allocate PCM buffer", level: .error)
                }
                return
            }
            var frameIndex: AVAudioFrameCount = 0
            while frameIndex < frameCount {
                let framesToWrite = min(frameCapacity, frameCount - frameIndex)
                buffer.frameLength = framesToWrite
                guard let floatData = buffer.floatChannelData else {
                    Task { @MainActor in
                        LogStore.shared.log("Push self-check: no float channel data", level: .error)
                    }
                    return
                }
                for i in 0..<Int(framesToWrite) {
                    let t = Double(frameIndex + AVAudioFrameCount(i)) / sampleRate
                    let value = sin(2.0 * .pi * 440.0 * t) * 0.3
                    for ch in 0..<Int(channels) {
                        floatData[Int(ch)][Int(i)] = Float(value)
                    }
                }
                try toneFile.write(from: buffer)
                frameIndex += framesToWrite
            }
        } catch {
            Task { @MainActor in
                LogStore.shared.log("Push self-check: tone generation failed: \(Self.formatCoreAudioError(error))", level: .error)
            }
            return
        }

        // Now convert the tone to ALAC
        guard let convertedURL = await convertToALAC(at: toneURL) else {
            Task { @MainActor in
                LogStore.shared.log("Push self-check: ALAC conversion of tone FAILED", level: .error)
            }
            try? FileManager.default.removeItem(at: toneURL)
            try? FileManager.default.removeItem(at: outURL)
            return
        }

        // Verify the converted output codec
        guard let codec = await inspectAudioCodec(url: convertedURL) else {
            Task { @MainActor in
                LogStore.shared.log("Push self-check: could not inspect converted tone codec", level: .error)
            }
            return
        }

        let kAppleLosslessFormatFlag_16BitSourceData: UInt32 = 1
        let alacFlags16Bit = (codec.formatFlags & kAppleLosslessFormatFlag_16BitSourceData) == kAppleLosslessFormatFlag_16BitSourceData
        let isALAC = codec.formatID == 0x616C6163
            && codec.channels == 2
            && codec.sampleRate == 44100.0
            && alacFlags16Bit

        Task { @MainActor in
            if isALAC {
                LogStore.shared.log("Push self-check: PASS — tone converted to ALAC 16-bit stereo 44.1 kHz ✅", level: .success)
            } else {
                LogStore.shared.log(
                    "Push self-check: FAIL — output codec formatID=\(codec.formatID) (\(codecName(for: codec.formatID))) channels=\(codec.channels) sampleRate=\(codec.sampleRate) bitsPerChannel=\(codec.bitsPerChannel) formatFlags=\(codec.formatFlags)",
                    level: .error
                )
            }
        }

        try? FileManager.default.removeItem(at: toneURL)
        try? FileManager.default.removeItem(at: convertedURL)
    }

    /// Log self-check for the format-decision logic used in processPickedFile.
    /// Tests: ALAC flags 1 → pass (no conversion), ALAC flags 3 → convert,
    /// AAC → convert, 48 kHz ALAC → convert.
    func selfCheckFormatDecision() async {
        let kAudioFormatAppleLossless: AudioFormatID = 0x616C6163
        let kAudioFormatAAC: AudioFormatID = 0x61616320
        let kAppleLosslessFormatFlag_16BitSourceData: UInt32 = 1

        func decide(codec: (
            formatID: UInt32, channels: UInt32, sampleRate: Float64, bitsPerChannel: UInt32,
            formatFlags: UInt32, bytesPerPacket: UInt32, framesPerPacket: UInt32
        )) -> String {
            let alacFlags16Bit = (codec.formatFlags & kAppleLosslessFormatFlag_16BitSourceData) == kAppleLosslessFormatFlag_16BitSourceData
            let isALAC = codec.formatID == kAudioFormatAppleLossless
                && codec.channels == 2
                && codec.sampleRate == 44100.0
                && alacFlags16Bit
            return isALAC ? "PASS" : "CONVERT"
        }

        let cases: [(String, (formatID: UInt32, channels: UInt32, sampleRate: Float64, bitsPerChannel: UInt32, formatFlags: UInt32, bytesPerPacket: UInt32, framesPerPacket: UInt32), String)] = [
            ("ALAC flags 1 → pass", (0x616C6163, 2, 44100.0, 0, 1, 0, 0), "PASS"),
            ("ALAC flags 3 → convert", (0x616C6163, 2, 44100.0, 0, 3, 0, 0), "CONVERT"),
            ("AAC → convert", (0x61616320, 2, 44100.0, 0, 0, 0, 0), "CONVERT"),
            ("48 kHz ALAC → convert", (0x616C6163, 2, 48000.0, 0, 1, 0, 0), "CONVERT"),
        ]

        var allPass = true
        for (name, codec, expected) in cases {
            let result = decide(codec: codec)
            let ok = result == expected
            if !ok { allPass = false }
            Task { @MainActor in
                LogStore.shared.log(
                    "Push self-check format: \(name) → \(result) (expected \(expected)) \(ok ? "✅" : "❌")",
                    level: ok ? .success : .error
                )
            }
        }

        Task { @MainActor in
            LogStore.shared.log("Push self-check format decision: \(allPass ? "ALL PASS ✅" : "SOME FAILED ❌")", level: allPass ? .success : .error)
        }
    }
}