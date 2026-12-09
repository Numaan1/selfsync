// SPDX-License-Identifier: GPL-2.0-or-later
//
// Thin Swift wrapper over the Rust `selfsync_run_push` FFI.
//
// Push-one-track: UIDocumentPicker picks one audio file (MP3, AAC/ALAC m4a, WAV, AIFF, FLAC),
// the file is copied into the app sandbox (Documents/SelfSync/Imports/...), title/artist/album/duration
// are read with AVFoundation, the codec is inspected, and if it is not ALAC 16-bit stereo 44.1 kHz the
// file is converted to ALAC 16-bit stereo 44.1 kHz in the app sandbox (AVAudioFile + AVAudioConverter),
// the output is verified with the codec inspector, the temp file is deleted, and the push FFI runs:
// AFC upload to Airlock/Media, rename, signed operation plist (.cig from this session's Ready blob),
// FinishedSyncingMetadata, AssetManifest, FileComplete, SyncFinished. Additive-only: nothing already
// on the phone is touched.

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
    /// Reads metadata, inspects the codec, converts non-ALAC files to ALAC 16-bit stereo 44.1 kHz,
    /// then runs the push FFI on the (possibly converted) file.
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

        // Read metadata and inspect the codec with AVFoundation.
        Task {
            await processPickedFile(at: dest)
        }
    }

    /// Reads metadata, inspects the codec, converts non-ALAC files to ALAC, then runs the push.
    private func processPickedFile(at fileURL: URL) async {
        let asset = AVURLAsset(url: fileURL)

        // Refuse DRM-protected files (FairPlay).
        let isProtected = await asset.isProtected
        if isProtected {
            Task { @MainActor in
                LogStore.shared.log("Push: refused — file is DRM-protected and cannot be converted", level: .error)
            }
            return
        }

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
                "Push: source codec formatID=\(codec.formatID) channels=\(codec.channels) sampleRate=\(codec.sampleRate) bitsPerChannel=\(codec.bitsPerChannel) size=\(fileSize) bytes",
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
                    "Push: codec is not ALAC 16-bit stereo 44.1 kHz (formatID=\(codec.formatID) channels=\(codec.channels) sampleRate=\(codec.sampleRate) bitsPerChannel=\(codec.bitsPerChannel)) — converting to ALAC",
                    level: .info
                )
            }

            guard let convertedURL = await convertToALAC(at: fileURL) else {
                Task { @MainActor in
                    LogStore.shared.log("Push: ALAC conversion failed — refusing", level: .error)
                }
                return
            }

            // Verify the converted file with the codec inspector.
            guard let convertedCodec = await inspectAudioCodec(url: convertedURL) else {
                Task { @MainActor in
                    LogStore.shared.log("Push: could not inspect converted file codec — refusing", level: .error)
                }
                return
            }

            let convertedSize = (try? convertedURL.resourceValues(forKeys: [.fileSizeKey]).fileSize) ?? 0
            Task { @MainActor in
                LogStore.shared.log(
                    "Push: converted file codec formatID=\(convertedCodec.formatID) channels=\(convertedCodec.channels) sampleRate=\(convertedCodec.sampleRate) bitsPerChannel=\(convertedCodec.bitsPerChannel) size=\(convertedSize) bytes",
                    level: .info
                )
            }

            guard convertedCodec.formatID == kAudioFormatAppleLossless
                && convertedCodec.channels == 2
                && convertedCodec.sampleRate == 44100.0
                && convertedCodec.bitsPerChannel == 16 else
            {
                Task { @MainActor in
                    LogStore.shared.log("Push: converted file is not ALAC 16-bit stereo 44.1 kHz — refusing", level: .error)
                }
                return
            }

            Task { @MainActor in
                LogStore.shared.log("Push: converted file confirmed ALAC 16-bit stereo 44.1 kHz ✅", level: .success)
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

        // Delete the temp converted file if it differs from the original.
        if pushURL != fileURL {
            try? FileManager.default.removeItem(at: pushURL)
        }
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

    /// Convert an audio file to ALAC 16-bit stereo 44.1 kHz in the app sandbox.
    /// Returns the output file URL or nil if conversion fails.
    private func convertToALAC(at inputURL: URL) async -> URL? {
        let asset = AVURLAsset(url: inputURL)

        guard let outputFormat = AVAudioFormat(
            commonFormat: .pcmFormatInt16,
            sampleRate: 44100.0,
            channels: 2,
            interleaved: true
        ) else {
            Task { @MainActor in
                LogStore.shared.log("Push: could not create ALAC output format", level: .error)
            }
            return nil
        }

        let outputURL = sandboxDir.appendingPathComponent(
            inputURL.deletingPathExtension().lastPathComponent + ".m4a"
        )

        do {
            try FileManager.default.createDirectory(at: sandboxDir, withIntermediateDirectories: true)
        } catch {
            Task { @MainActor in
                LogStore.shared.log("Push: could not create imports directory: \(error.localizedDescription)", level: .error)
            }
            return nil
        }

        do {
            try? FileManager.default.removeItem(at: outputURL)
        } catch {}

        guard let inputFormat = AVAudioFormat(
            commonFormat: .pcmFormatFloat32,
            sampleRate: 44100.0,
            channels: 2,
            interleaved: true
        ) else {
            Task { @MainActor in
                LogStore.shared.log("Push: could not create input format", level: .error)
            }
            return nil
        }

        guard let converter = AVAudioConverter(from: inputFormat, to: outputFormat) else {
            Task { @MainActor in
                LogStore.shared.log("Push: could not create audio converter", level: .error)
            }
            return nil
        }

        guard let inputFile = try? AVAudioFile(forReading: inputURL) else {
            Task { @MainActor in
                LogStore.shared.log("Push: could not open input file for reading", level: .error)
            }
            return nil
        }

        guard let outputFile = try? AVAudioFile(
            forWriting: outputURL,
            settings: outputFormat.settings
        ) else {
            Task { @MainActor in
                LogStore.shared.log("Push: could not create output file for writing", level: .error)
            }
            return nil
        }

        let frameCount: UInt32 = 4096
        guard let buffer = AVAudioPCMBuffer(pcmFormat: inputFormat, frameCapacity: frameCount) else {
            Task { @MainActor in
                LogStore.shared.log("Push: could not create input buffer", level: .error)
            }
            return nil
        }

        guard let outputBuffer = AVAudioPCMBuffer(pcmFormat: outputFormat, frameCapacity: outputFormat.sampleRate * 2) else {
            Task { @MainActor in
                LogStore.shared.log("Push: could not create output buffer", level: .error)
            }
            return nil
        }

        converter.outputSampleRate = outputFormat.sampleRate

        var error: NSError?
        var done = false

        while !done {
            var inputBuffer = AVAudioPCMBuffer(pcmFormat: inputFormat, frameCapacity: frameCount)
            var status = AVAudioConverterStatus.processing

            inputBuffer.frameLength = frameCount
            let inputError = inputFile.read(into: inputBuffer)

            if inputError == false || inputBuffer.frameLength == 0 {
                done = true
                inputBuffer.frameLength = 0
            }

            let convertStatus = converter.convert(to: outputBuffer, from: inputBuffer, error: &error)

            if let error = error {
                Task { @MainActor in
                    LogStore.shared.log("Push: conversion error: \(error.localizedDescription)", level: .error)
                }
                return nil
            }

            switch convertStatus {
            case .haveData:
                do {
                    try outputFile.write(from: outputBuffer)
                } catch {
                    Task { @MainActor in
                        LogStore.shared.log("Push: output write error: \(error.localizedDescription)", level: .error)
                    }
                    return nil
                }
            case .error:
                Task { @MainActor in
                    LogStore.shared.log("Push: converter error status", level: .error)
                }
                return nil
            case .endOfStream:
                done = true
            case .reset:
                break
            @unknown default:
                break
            }

            Task { @MainActor in
                // Approximate progress based on processed frames
                self.conversionProgress = min(Double(inputBuffer.frameLength) / Double(inputFile.length), 1.0)
            }
        }

        return outputURL
    }
}

extension UTType {
    static let m4a = UTType(filenameExtension: "m4a") ?? UTType.audio
}