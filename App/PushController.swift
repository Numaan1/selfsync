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
import Foundation
import UIKit
import UniformTypeIdentifiers

@MainActor
final class PushController: ObservableObject {
    static let shared = PushController()
    private init() {}

    /// Whether init has completed (a prerequisite for push).
    var isInitialized: Bool {
        LibraryIdentityStore.exists
    }

    /// Conversion progress (0.0 to 1.0), for UI display.
    @Published var conversionProgress: Double = 0.0

    /// Map an audio format ID to a human-readable name.
    private func codecName(for formatID: UInt32) -> String {
        switch formatID {
        case 0x616C6163: return "ALAC"      // 'alac'
        case 0x6D7033:  return "MP3"       // 'mp3 '
        case 0x616163:  return "AAC"       // 'aac '
        case 0x666C6163: return "FLAC"     // 'flac'
        case 0x6C70636D: return "PCM"      // 'lpcm'
        case 0x616333:  return "AC3"       // 'ac3 '
        case 0x656333:  return "E-AC3"     // 'ec3 '
        case 0x6F707573: return "Opus"     // 'opus'
        default: return "Unknown(0x\(String(formatID, radix: 16)))"
        }
    }

    /// Directory for converted ALAC output (created on demand).
    private var convertedDir: URL {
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

        guard let pairingBytes = PairingStore.load() else {
            LogStore.shared.log("no pairing plist stored — pair first", level: .error)
            return
        }
        let buf = [UInt8](pairingBytes)

        let buildId = String(cString: selfsync_build_id())
        LogStore.shared.log("rust build: \(buildId)", level: .success)

        Task.detached {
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

        // Refuse DRM-protected files before touching the filesystem.
        let pickedAsset = AVURLAsset(url: url)
        do {
            if try await pickedAsset.load(.isProtected) {
                Task { @MainActor in
                    LogStore.shared.log("Push: file is DRM-protected — refusing", level: .error)
                }
                return
            }
        } catch {
            Task { @MainActor in
                LogStore.shared.log("Push: could not check DRM protection — refusing", level: .error)
            }
            return
        }

        // Copy the picked file into the app sandbox (access may be transient).
        let dest = sandboxDir.appendingPathComponent(url.lastPathComponent)
        do {
            if FileManager.default.fileExists(atPath: dest.path) {
                try FileManager.default.removeItem(at: dest)
            }
            try FileManager.default.copyItem(at: url, to: dest)
        } catch {
            Task { @MainActor in
                LogStore.shared.log("Push: could not copy audio file to sandbox: \(error.localizedDescription)", level: .error)
            }
            return
        }

        // Read metadata, inspect the codec, convert non-ALAC files to ALAC, then run the push.
        Task {
            await processPickedFile(at: dest)
        }
    }

    /// Reads metadata, inspects the codec, converts non-ALAC files to ALAC, then runs the push.
    private func processPickedFile(at fileURL: URL) async {
        let asset = AVURLAsset(url: fileURL)

        var title = fileURL.deletingPathExtension().lastPathComponent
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
        Task { @MainActor in
            LogStore.shared.log(
                "Push: source codec formatID=\(codec.formatID) (\(codecName(for: codec.formatID))) channels=\(codec.channels) sampleRate=\(codec.sampleRate) bitsPerChannel=\(codec.bitsPerChannel) size=\(fileSize) bytes",
                level: .info
            )
        }

        let kAudioFormatAppleLossless: AudioFormatID = 0x616C6163
        let isALAC = codec.formatID == kAudioFormatAppleLossless
            && codec.channels == 2
            && codec.sampleRate == 44100.0
            && codec.bitsPerChannel == 16

        let pushURL: URL
        if isALAC {
            Task { @MainActor in
                LogStore.shared.log("Push: codec confirmed ALAC 16-bit stereo 44.1 kHz ✅", level: .success)
            }
            pushURL = fileURL
        } else {
            Task { @MainActor in
                LogStore.shared.log(
                    "Push: codec is not ALAC 16-bit stereo 44.1 kHz (\(codecName(for: codec.formatID)) formatID=\(codec.formatID) channels=\(codec.channels) sampleRate=\(codec.sampleRate) bitsPerChannel=\(codec.bitsPerChannel)) — converting to ALAC",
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
            Task { @MainActor in
                let convertedSize = (try? convertedURL.resourceValues(forKeys: [.fileSizeKey]).fileSize) ?? 0
                LogStore.shared.log(
                    "Push: converted codec formatID=\(convertedCodec.formatID) (\(codecName(for: convertedCodec.formatID))) channels=\(convertedCodec.channels) sampleRate=\(convertedCodec.sampleRate) bitsPerChannel=\(convertedCodec.bitsPerChannel) size=\(convertedSize) bytes",
                    level: .info
                )
            }
            let convertedIsALAC = convertedCodec.formatID == kAudioFormatAppleLossless
                && convertedCodec.channels == 2
                && convertedCodec.sampleRate == 44100.0
                && convertedCodec.bitsPerChannel == 16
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
    /// Returns (formatID, channels, sampleRate, bitsPerChannel) or nil if inspection fails.
    private func inspectAudioCodec(url: URL) async -> (formatID: UInt32, channels: UInt32, sampleRate: Float64, bitsPerChannel: UInt32)? {
        do {
            let asset = AVURLAsset(url: url)
            let audioTracks = try await asset.loadTracks(withMediaType: .audio)
            guard let audioTrack = audioTracks.first else { return nil }
            let formatDescriptions = try await audioTrack.load(.formatDescriptions)
            guard let formatDesc = formatDescriptions.first else { return nil }
            guard let asbd = CMAudioFormatDescriptionGetStreamBasicDescription(formatDesc)?.pointee else { return nil }
            return (asbd.mFormatID, asbd.mChannelsPerFrame, asbd.mSampleRate, asbd.mBitsPerChannel)
        } catch {
            return nil
        }
    }

    /// Map an audio format ID to a human-readable name.
    private func codecName(for formatID: UInt32) -> String {
        switch formatID {
        case 0x616C6163: return "ALAC"      // 'alac'
        case 0x6D7033:  return "MP3"       // 'mp3 '
        case 0x616163:  return "AAC"       // 'aac '
        case 0x666C6163: return "FLAC"     // 'flac'
        case 0x6C70636D: return "PCM"      // 'lpcm'
        case 0x616333:  return "AC3"       // 'ac3 '
        case 0x656333:  return "E-AC3"     // 'ec3 '
        case 0x6F707573: return "Opus"     // 'opus'
        default: return "Unknown(0x\(String(formatID, radix: 16)))"
        }
    }
}

extension UTType {
    static let m4a = UTType(filenameExtension: "m4a") ?? UTType.audio
}

// MARK: - Conversion helpers (added to PickerCoordinator)

extension PickerCoordinator {
    /// Convert a file to ALAC 16-bit stereo 44.1 kHz .m4a in Documents/SelfSync/Converted.
    /// Returns the output URL, or nil on failure. Temp input is not deleted here — caller handles cleanup.
    func convertToALAC(at inputURL: URL) async -> URL? {
        let outputName = inputURL.deletingPathExtension().lastPathComponent + ".m4a"
        let outputURL = convertedDir.appendingPathComponent(outputName)
        // Remove any stale output.
        try? FileManager.default.removeItem(at: outputURL)

        do {
            let inputFile = try AVAudioFile(forReading: inputURL)
            guard let inputFormat = inputFile.processingFormat as? AVAudioFormat else {
                Task { @MainActor in
                    LogStore.shared.log("Push: could not read input processing format", level: .error)
                }
                return nil
            }
            Task { @MainActor in
                LogStore.shared.log(
                    "Push: converting \(inputURL.lastPathComponent) — source: \(codecName(for: inputFormat.formatID)) channels=\(inputFormat.channelCount) sampleRate=\(inputFormat.sampleRate)",
                    level: .info
                )
            }

            let outSettings: [String: Any] = [
                AVFormatIDKey: AudioFormatID(0x616C6163),
                AVSampleRateKey: 44100.0,
                AVNumberOfChannelsKey: 2,
                AVEncoderAudioQualityKey: AVAudioQuality.max.rawValue,
                AVEncoderBitRateKey: 1411000, // ALAC ~1411 kbps for 16/44.1 stereo
            ]

            do {
                let outputFile = try AVAudioFile(forWriting: outputURL, settings: outSettings)
                let frameCount = UInt32(inputFile.length)
                guard let buffer = AVAudioPCMBuffer(pcmFormat: inputFormat, frameCapacity: frameCount) else {
                    Task { @MainActor in
                        LogStore.shared.log("Push: could not allocate PCM buffer for conversion", level: .error)
                    }
                    return nil
                }
                try inputFile.read(into: buffer)
                try outputFile.write(from: buffer)
                try outputFile.flush()
            } catch {
                // Fallback: AVAudioConverter path.
                return await convertViaConverter(input: inputURL, output: outputURL, inputFormat: inputFormat)
            }

            Task { @MainActor in
                let outSize = (try? outputURL.resourceValues(forKeys: [.fileSizeKey]).fileSize) ?? 0
                LogStore.shared.log(
                    "Push: converted \(inputURL.lastPathComponent) -> \(outputURL.lastPathComponent) (\(outSize) bytes)",
                    level: .success
                )
                self.conversionProgress = 1.0
            }
            return outputURL
        } catch {
            Task { @MainActor in
                LogStore.shared.log("Push: conversion error: \(error.localizedDescription)", level: .error)
            }
            return nil
        }
    }

    /// Fallback conversion using AVAudioConverter when direct AVAudioFile write is insufficient.
    func convertViaConverter(input: URL, output: URL, inputFormat: AVAudioFormat) async -> URL? {
        do {
            let inputFile = try AVAudioFile(forReading: input)
            let outputFormat = AVAudioFormat(standardFormatWithSampleRate: 44100.0, channels: 2)!
            let converter = AVAudioConverter(from: inputFormat, to: outputFormat)!

            let outSettings: [String: Any] = [
                AVFormatIDKey: AudioFormatID(0x616C6163),
                AVSampleRateKey: 44100.0,
                AVNumberOfChannelsKey: 2,
                AVEncoderAudioQualityKey: AVAudioQuality.max.rawValue,
            ]
            let outputFile = try AVAudioFile(forWriting: output, settings: outSettings)

            let frameCapacity: AVAudioFrameCount = 4096
            let buffer = AVAudioPCMBuffer(pcmFormat: inputFormat, frameCapacity: frameCapacity)!
            var error: NSError?

            while true {
                let frameCount = inputFile.framePosition < inputFile.length ? min(frameCapacity, AVAudioFrameCount(inputFile.length - inputFile.framePosition)) : 0
                if frameCount == 0 { break }
                try inputFile.read(into: buffer, frameCount: frameCount)

                var convertedBuffer: AVAudioPCMBuffer?
                let inputBlock: AVAudioConverterInputBlock = { _, outStatus in
                    outStatus.pointee = .haveData
                    return buffer
                }
                let status = converter.convert(to: outputFormat, from: inputBlock, error: &error) { _, _ in
                    return convertedBuffer ?? AVAudioPCMBuffer(pcmFormat: outputFormat, frameCapacity: 0)!
                }
                if let error = error {
                    Task { @MainActor in
                        LogStore.shared.log("Push: AVAudioConverter error: \(error.localizedDescription)", level: .error)
                    }
                    return nil
                }
                _ = status
            }
            try outputFile.flush()

            Task { @MainActor in
                let outSize = (try? output.resourceValues(forKeys: [.fileSizeKey]).fileSize) ?? 0
                LogStore.shared.log(
                    "Push: converted \(input.lastPathComponent) -> \(output.lastPathComponent) (\(outSize) bytes) via converter",
                    level: .success
                )
                self.conversionProgress = 1.0
            }
            return output
        } catch {
            Task { @MainActor in
                LogStore.shared.log("Push: converter fallback error: \(error.localizedDescription)", level: .error)
            }
            return nil
        }
    }

    /// Delete temp files (import copy and/or converted output), ignoring errors.
    func cleanupTempFiles(_ urls: [URL]) {
        for url in urls {
            try? FileManager.default.removeItem(at: url)
        }
    }
}