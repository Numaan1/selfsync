// SPDX-License-Identifier: GPL-2.0-or-later
//
// Add flow: audio picker -> preview card -> "Add to Music" button ->
// progress screen with a stepper -> success/failure result.
// Uses the additive `selfsync_run_push_v2` FFI for the push result JSON.

import AVFoundation
import SwiftUI
import UniformTypeIdentifiers
import UIKit

struct AddView: View {
    @StateObject private var logs = LogStore.shared
    @StateObject private var library = LibraryStore.shared
    @StateObject private var pairing = OnDevicePairing.shared
    @StateObject private var pushController = PushController.shared

    @State private var phase: AddPhase = .idle
    @State private var pickedURL: URL?
    @State private var originalFilename = ""
    @State private var title = ""
    @State private var artist = ""
    @State private var album = ""
    @State private var durationMs: Int64 = 0
    @State private var fileSize: Int64 = 0
    @State private var sourceFormat = ""
    @State private var convertedSize: Int64 = 0
    @State private var currentStep = ""
    @State private var stepIndex = 0
    @State private var pushResult: PushResultJSON?
    @State private var pushError: PushError?
    @State private var showingDocumentPicker = false

    let stepLabels = ["Preparing", "Connecting", "Sending info", "Uploading", "Finishing"]

    var body: some View {
        NavigationStack {
            Group {
                switch phase {
                case .idle:
                    idleView
                case .preview:
                    previewView
                case .progress:
                    progressView
                case .result:
                    resultView
                }
            }
            .navigationTitle("Add to Music")
            .toolbar {
                ToolbarItem(placement: .topBarLeading) {
                    if phase == .idle || phase == .preview {
                        Button("Cancel") { phase = .idle }
                    }
                }
            }
        }
        .fileImporter(
            isPresented: $showingDocumentPicker,
            allowedContentTypes: [
                UTType.audio,
                UTType(filenameExtension: "mp3")!,
                UTType(filenameExtension: "m4a")!,
                UTType(filenameExtension: "wav")!,
                UTType(filenameExtension: "aiff")!,
                UTType(filenameExtension: "flac")!,
            ],
            allowsMultipleSelection: false
        ) { result in
            handlePickedFiles(result)
        }
        .onChange(of: showingDocumentPicker) { _, isPresented in
            if isPresented {
                logs.log("picker: presented")
            }
        }
    }

    // MARK: - Idle

    private var idleView: some View {
        ContentUnavailableView(
            "Add music",
            systemImage: "plus.music.note",
            description: Text("Pick an audio file from the Files app to import it into SelfSync.")
        )
        .overlay(alignment: .bottom) {
            Button {
                logs.log("picker: requested")
                showingDocumentPicker = true
            } label: {
                Label("Choose audio file", systemImage: "folder.badge.plus")
                    .frame(maxWidth: .infinity)
            }
            .buttonStyle(.borderedProminent)
            .padding()
        }
    }

    // MARK: - Preview

    private var previewView: some View {
        VStack(spacing: 20) {
            Image(systemName: "music.note")
                .font(.system(size: 60))
                .foregroundStyle(Color.accentColor)

            VStack(alignment: .leading, spacing: 8) {
                Text(title.isEmpty ? originalFilename : title)
                    .font(.title2.weight(.semibold))
                if !artist.isEmpty {
                    Text(artist)
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                }
                if !album.isEmpty {
                    Text(album)
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                }
            }

            Divider()

            VStack(alignment: .leading, spacing: 6) {
                HStack {
                    Text("Duration")
                    Spacer()
                    Text(formatDuration(durationMs))
                        .foregroundStyle(.secondary)
                }
                HStack {
                    Text("Source format")
                    Spacer()
                    Text(sourceFormat)
                        .foregroundStyle(.secondary)
                }
                HStack {
                    Text("File size")
                    Spacer()
                    Text(ByteCountFormatter.string(fromByteCount: fileSize, countStyle: .file))
                        .foregroundStyle(.secondary)
                }
            }

            // ALAC conversion notice + estimated size
            VStack(alignment: .leading, spacing: 6) {
                HStack {
                    Image(systemName: "arrow.right.circle")
                        .foregroundStyle(.green)
                    Text("Will be converted to ALAC 16-bit stereo 44.1 kHz")
                        .font(.subheadline.weight(.medium))
                }
                if convertedSize > 0 {
                    Text("About \(ByteCountFormatter.string(fromByteCount: convertedSize, countStyle: .file)) after conversion")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                if let free = freeSpaceBytes() {
                    Text("Free space: \(ByteCountFormatter.string(fromByteCount: free, countStyle: .file))")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            }
            .padding()
            .background(Color.green.opacity(0.10))
            .clipShape(RoundedRectangle(cornerRadius: 10))

            Spacer(minLength: 20)

            Button {
                startPush()
            } label: {
                Label("Add to Music", systemImage: "plus")
                    .frame(maxWidth: .infinity)
            }
            .buttonStyle(.borderedProminent)
            .controlSize(.large)
            .disabled(SessionLock.shared.anyRunning)
            .padding(.horizontal)
        }
        .padding()
    }

    // MARK: - Progress

    private var progressView: some View {
        VStack(spacing: 20) {
            Text("Adding “\(title.isEmpty ? originalFilename : title)”")
                .font(.headline)

            // Stepper
            VStack(spacing: 8) {
                ForEach(Array(stepLabels.enumerated()), id: \.offset) { index, label in
                    HStack {
                        Image(systemName: stepIcon(for: index))
                            .foregroundStyle(stepColor(for: index))
                        Text(label)
                        Spacer()
                        if index < stepIndex {
                            Image(systemName: "checkmark.circle.fill")
                                .foregroundStyle(.green)
                        }
                    }
                    .font(.subheadline)
                }
            }
            .padding()

            if !currentStep.isEmpty {
                Text(currentStep)
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }

            ProgressView()
                .controlSize(.regular)
        }
        .padding()
    }

    // MARK: - Result

    private var resultView: some View {
        Group {
            if pushError != nil {
                failureView
            } else if let result = pushResult {
                successView(result: result)
            } else {
                ContentUnavailableView("Unknown result", systemImage: "questionmark.circle")
            }
        }
    }

    private func successView(result: PushResultJSON) -> some View {
        VStack(spacing: 20) {
            Image(systemName: "checkmark.circle.fill")
                .font(.system(size: 60))
                .foregroundStyle(.green)

            Text("Added to Music")
                .font(.title2.weight(.semibold))
            Text(title.isEmpty ? originalFilename : title)
                .font(.subheadline)
                .foregroundStyle(.secondary)

            VStack(alignment: .leading, spacing: 6) {
                HStack {
                    Text("Track PID")
                    Spacer()
                    Text("\(result.trackPID)").foregroundStyle(.secondary)
                }
                HStack {
                    Text("Album PID")
                    Spacer()
                    Text("\(result.albumPID)").foregroundStyle(.secondary)
                }
                HStack {
                    Text("Artist PID")
                    Spacer()
                    Text("\(result.artistPID)").foregroundStyle(.secondary)
                }
                HStack {
                    Text("Anchor before")
                    Spacer()
                    Text(result.anchorBefore).foregroundStyle(.secondary)
                }
                HStack {
                    Text("Anchor after")
                    Spacer()
                    Text(result.anchorAfter).foregroundStyle(.secondary)
                }
            }
            .padding()
            .background(Color(.secondarySystemGroupedBackground))
            .clipShape(RoundedRectangle(cornerRadius: 10))

            Button {
                openMusic()
            } label: {
                Label("Open Music", systemImage: "music.note")
                    .frame(maxWidth: .infinity)
            }
            .buttonStyle(.borderedProminent)
        }
        .padding()
    }

    private var failureView: some View {
        VStack(spacing: 20) {
            Image(systemName: "exclamationmark.circle.fill")
                .font(.system(size: 60))
                .foregroundStyle(.red)

            Text("Could not add track")
                .font(.title2.weight(.semibold))
            Text(pushError?.localizedDescription ?? "Unknown error")
                .font(.subheadline)
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)

            Button {
                UIPasteboard.general.string = pushError?.localizedDescription ?? ""
            } label: {
                Label("Copy details", systemImage: "doc.on.doc")
                    .frame(maxWidth: .infinity)
            }
            .buttonStyle(.bordered)
        }
        .padding()
    }

    // MARK: - Actions

    private func startPush() {
        guard LibraryIdentityStore.exists else {
            logs.log("Add: run Init first — no library identity.", level: .error)
            return
        }
        guard let pickedURL else { return }

        phase = .progress
        stepIndex = 0
        currentStep = "Preparing file…"

        // Simulate step progression based on log milestones.
        // We can't hook into real protocol step events without touching Rust,
        // so we advance the stepper from the log as lines arrive.
        observeLogForSteps()

        PushController.shared.runPushV2(
            fileURL: pickedURL,
            title: title,
            artist: artist,
            album: album,
            durationMs: durationMs,
            audioFormat: "ALAC",
            fileExtension: "m4a"
        ) { result in
            Task { @MainActor in
                self.stepIndex = self.stepLabels.count - 1
                self.currentStep = "Done"
                switch result {
                case .success(let json):
                    self.pushResult = json
                    self.phase = .result
                    Haptics.success()
                    // Add to local library store.
                    let track = Track(
                        trackPID: json.trackPID,
                        albumPID: json.albumPID,
                        artistPID: json.artistPID,
                        assetID: json.assetID,
                        title: self.title.isEmpty ? self.originalFilename : self.title,
                        artist: self.artist,
                        album: self.album,
                        durationMs: self.durationMs,
                        format: "ALAC",
                        sourceFileName: self.originalFilename,
                        bytes: self.fileSize,
                        status: .complete
                    )
                    self.library.add(track)
                    self.logs.log("Added “\(track.title)” to library (trackPID=\(json.trackPID))", level: .success)
                case .failure(let error):
                    self.pushError = error
                    self.phase = .result
                    Haptics.error()
                }
            }
        }
    }

    private func observeLogForSteps() {
        // Advance the stepper based on log milestone lines.
        // Derive step from existing log milestones in Swift.
        var lastLogCount = logs.entries.count
        Timer.scheduledTimer(withTimeInterval: 0.5, repeats: true) { timer in
            guard self.phase == .progress else {
                timer.invalidate()
                return
            }
            let newEntries = Array(self.logs.entries.suffix(from: lastLogCount))
            lastLogCount = self.logs.entries.count
            for entry in newEntries {
                let line = entry.line.lowercased()
                if line.contains("pairing plist loaded") {
                    self.stepIndex = 1
                    self.currentStep = "Connecting…"
                } else if line.contains("tunnel up") || line.contains("rsd list") {
                    self.stepIndex = 2
                    self.currentStep = "Sending info…"
                } else if line.contains("push") || line.contains("afc open") || line.contains("upload") {
                    self.stepIndex = 3
                    self.currentStep = "Uploading…"
                } else if line.contains("push complete") || line.contains("finished") {
                    self.stepIndex = 4
                    self.currentStep = "Finishing…"
                }
            }
        }
    }

    private func handlePickedFiles(_ result: Result<[URL], Error>) {
        switch result {
        case .failure(let error):
            logs.log("picker: error \(error.localizedDescription)")
            return
        case .success(let urls):
            guard let url = urls.first else {
                logs.log("picker: cancelled")
                return
            }
        }

        guard case .success(let urls) = result, let url = urls.first else { return }

        let isSecurityScoped = url.startAccessingSecurityScopedResource()
        defer { if isSecurityScoped { url.stopAccessingSecurityScopedResource() } }

        // Copy the picked file to the sandbox while security-scoped access is active,
        // mirroring PushController.PickerCoordinator's behavior.
        let importsDir = PushController.importsDir
        let dest = importsDir.appendingPathComponent(url.lastPathComponent)
        do {
            if FileManager.default.fileExists(atPath: dest.path) {
                try FileManager.default.removeItem(at: dest)
            }
            try FileManager.default.copyItem(at: url, to: dest)
        } catch {
            logs.log("picker: copy failed \(error.localizedDescription)")
            return
        }

        let fileSizeBytes: Int64
        do {
            fileSizeBytes = try dest.resourceValues(forKeys: [.fileSizeKey]).fileSize ?? Int64(0)
        } catch {
            logs.log("picker: error \(error.localizedDescription)")
            return
        }

        logs.log("picker: picked \(url.lastPathComponent) (\(fileSizeBytes) bytes)")

        originalFilename = url.lastPathComponent
        fileSize = fileSizeBytes

        Task {
            await inspectAndPrepare(url: dest)
            await MainActor.run {
                phase = .preview
            }
        }
    }

    private func inspectAndPrepare(url: URL) async {
        let asset = AVURLAsset(url: url)

        // Refuse DRM-protected files.
        do {
            let tracks = try await asset.loadTracks(withMediaType: .audio)
            if tracks.isEmpty {
                await MainActor.run {
                    logs.log("Add: file is DRM-protected or has no readable audio tracks", level: .error)
                    phase = .idle
                }
                return
            }
        } catch {
            await MainActor.run {
                logs.log("Add: could not read audio tracks: \(error.localizedDescription)", level: .error)
                phase = .idle
            }
            return
        }

        do {
            let metadata = try await asset.load(.metadata)
            for item in metadata {
                if item.commonKey == .commonKeyTitle, let v = item.value as? String, !v.isEmpty {
                    title = v
                }
                if item.commonKey == .commonKeyArtist, let v = item.value as? String, !v.isEmpty {
                    artist = v
                }
                if item.commonKey == .commonKeyAlbumName, let v = item.value as? String, !v.isEmpty {
                    album = v
                }
            }
            let duration = try await asset.load(.duration)
            durationMs = Int64(CMTimeGetSeconds(duration) * 1000)
        } catch {
            await MainActor.run {
                logs.log("Add: metadata read failed: \(error.localizedDescription)", level: .error)
                phase = .idle
            }
            return
        }

        // Inspect codec.
        if let codec = await inspectAudioCodec(url: url) {
            sourceFormat = PushController.codecName(for: codec.formatID)
            let isALAC = codec.formatID == 0x616C6163
                && codec.channels == 2
                && codec.sampleRate == 44100.0
            if !isALAC {
                // Estimate converted size (ALAC is typically ~60-70% of source for lossy, ~same for lossless)
                convertedSize = Int64(Double(fileSize) * 0.7)
            } else {
                convertedSize = fileSize
            }
        }

        pickedURL = url
    }

    private func inspectAudioCodec(url: URL) async -> (formatID: UInt32, channels: UInt32, sampleRate: Float64, bitsPerChannel: UInt32, formatFlags: UInt32, bytesPerPacket: UInt32, framesPerPacket: UInt32)? {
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

    private func freeSpaceBytes() -> Int64? {
        do {
            let attrs = try FileManager.default.attributesOfFileSystem(forPath: NSHomeDirectory())
            return attrs[.systemFreeSize] as? Int64
        } catch {
            return nil
        }
    }

    private func formatDuration(_ ms: Int64) -> String {
        let totalSeconds = Int(ms / 1000)
        let minutes = totalSeconds / 60
        let seconds = totalSeconds % 60
        return String(format: "%d:%02d", minutes, seconds)
    }

    private func stepIcon(for index: Int) -> String {
        if index < stepIndex { return "checkmark.circle.fill" }
        if index == stepIndex { return "circle.dashed" }
        return "circle"
    }

    private func stepColor(for index: Int) -> Color {
        if index < stepIndex { return .green }
        if index == stepIndex { return Color.accentColor }
        return .secondary
    }

    private func openMusic() {
        // "Open Music" — attempt to open the Music app.
        if let musicURL = URL(string: "music://") {
            UIApplication.shared.open(musicURL)
        }
    }
}

enum AddPhase {
    case idle, preview, progress, result
}

// MARK: - Haptics

enum Haptics {
    static func success() {
        let generator = UINotificationFeedbackGenerator()
        generator.notificationOccurred(.success)
    }
    static func error() {
        let generator = UINotificationFeedbackGenerator()
        generator.notificationOccurred(.error)
    }
}
