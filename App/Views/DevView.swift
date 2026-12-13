// SPDX-License-Identifier: GPL-2.0-or-later
//
// Dev tab — everything that exists today, with unchanged behavior.
// Pair, Run test, Init, Push one file, Diagnose, Finish pending,
// the full timestamped log, Copy log, plus a new Share log (ShareLink
// exporting the log text as .txt). All buttons disabled while any
// operation runs (shared SessionLock).

import SwiftUI
import UIKit
import AVFoundation
import UniformTypeIdentifiers

struct DevView: View {
    @StateObject private var logs = LogStore.shared
    @StateObject private var pairing = OnDevicePairing.shared
    @StateObject private var connectionTest = ConnectionTest.shared
    @StateObject private var initController = InitController.shared
    @StateObject private var pushController = PushController.shared
    @StateObject private var diagnoseController = DiagnoseController.shared
    @StateObject private var finishController = FinishController.shared

    @State private var copied = false
    @State private var showingDocumentPicker = false

    private var logFileURL: URL {
        let url = FileManager.default.temporaryDirectory.appendingPathComponent("SelfSyncLog.txt")
        try? logs.text.write(to: url, atomically: true, encoding: .utf8)
        return url
    }

    var body: some View {
        NavigationStack {
            List {
                // Pairing section
                Section("Pairing") {
                    if case .pin(let pin) = pairing.phase {
                        pinCard(pin)
                    }
                    HStack {
                        Button {
                            if pairing.isActive {
                                pairing.cancel()
                            } else {
                                pairing.start()
                            }
                        } label: {
                            Label(pairing.isActive ? "Cancel pairing" : "Pair this iPhone",
                                  systemImage: pairing.isActive ? "xmark.circle" : "link.badge.plus")
                                .frame(maxWidth: .infinity)
                        }
                        .buttonStyle(.borderedProminent)
                        .tint(pairing.isActive ? .red : .accentColor)
                        .disabled(SessionLock.shared.anyRunning)

                        Button {
                            connectionTest.run()
                        } label: {
                            Label("Run test", systemImage: "play.circle")
                                .frame(maxWidth: .infinity)
                        }
                        .buttonStyle(.bordered)
                        .disabled(pairing.stored == nil || SessionLock.shared.anyRunning)
                    }
                }

                // Actions section
                Section("Actions") {
                    HStack {
                        Button {
                            initController.run()
                        } label: {
                            Label("Init iPhone", systemImage: "star.fill")
                                .frame(maxWidth: .infinity)
                        }
                        .buttonStyle(.borderedProminent)
                        .tint(.purple)
                        .disabled(pairing.stored == nil || initController.isInitialized || SessionLock.shared.anyRunning)

                        Button {
                            showingDocumentPicker = true
                        } label: {
                            Label("Push one MP3", systemImage: "music.note")
                                .frame(maxWidth: .infinity)
                        }
                        .buttonStyle(.bordered)
                        .disabled(!initController.isInitialized || SessionLock.shared.anyRunning)

                        Button {
                            finishController.run()
                        } label: {
                            Label("Finish pending", systemImage: "arrow.clockwise")
                                .frame(maxWidth: .infinity)
                        }
                        .buttonStyle(.bordered)
                        .tint(.orange)
                        .disabled(!initController.isInitialized ||
                                  !finishController.hasPendingAssets ||
                                  finishController.isRunning ||
                                  SessionLock.shared.anyRunning)

                        Button {
                            diagnoseController.run()
                        } label: {
                            Label("Diagnose", systemImage: "stethoscope")
                                .frame(maxWidth: .infinity)
                        }
                        .buttonStyle(.bordered)
                        .tint(.teal)
                        .disabled(pairing.stored == nil || diagnoseController.isRunning || SessionLock.shared.anyRunning)
                    }

                    if initController.isInitialized, let identity = initController.identity {
                        VStack(alignment: .leading, spacing: 4) {
                            Text("Library identity (kept forever):")
                                .font(.caption.weight(.semibold))
                                .foregroundStyle(.secondary)
                            Text("LibraryID \(identity.libraryID)")
                                .font(.caption2.monospacedDigit())
                                .foregroundStyle(.secondary)
                            Label("Warning: deleting this app loses the library identity. Any pushed tracks become orphaned — never delete the app after init.",
                                  systemImage: "exclamationmark.triangle")
                                .font(.caption2)
                                .foregroundStyle(.orange)
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(8)
                        .background(Color.orange.opacity(0.10))
                        .clipShape(RoundedRectangle(cornerRadius: 8))
                    }

                    if case .failed = pairing.phase {
                        Button("Back to idle") { pairing.reset() }
                            .font(.footnote)
                    }
                }

                // Log section
                Section("Log") {
                    HStack {
                        Button {
                            copyLog()
                        } label: {
                            Label(copied ? "Copied" : "Copy log", systemImage: "doc.on.doc")
                                .font(.caption)
                        }
                        .buttonStyle(.bordered)

                        ShareLink(item: logFileURL) {
                            Label("Share log", systemImage: "square.and.arrow.up")
                                .font(.caption)
                        }

                        Button("Clear") { logs.clear() }
                            .font(.caption)
                            .buttonStyle(.borderless)
                    }

                    ScrollViewReader { proxy in
                        ScrollView {
                            LazyVStack(alignment: .leading, spacing: 2) {
                                ForEach(logs.entries) { entry in
                                    Text(entry.line)
                                        .font(.system(.caption2, design: .monospaced))
                                        .foregroundStyle(color(for: entry.level))
                                        .textSelection(.enabled)
                                        .frame(maxWidth: .infinity, alignment: .leading)
                                        .id(entry.id)
                                }
                            }
                            .padding(8)
                        }
                        .background(Color(.secondarySystemGroupedBackground))
                        .clipShape(RoundedRectangle(cornerRadius: 10))
                        .onChange(of: logs.entries.count) { _, _ in
                            guard let last = logs.entries.last else { return }
                            withAnimation { proxy.scrollTo(last.id, anchor: .bottom) }
                        }
                        .onAppear {
                            guard let last = logs.entries.last else { return }
                            proxy.scrollTo(last.id, anchor: .bottom)
                        }
                        .frame(maxHeight: 300)
                    }

                    // Build stamp footer (from Rust, baked at compile time).
                    Text("rust build: \(String(cString: selfsync_build_id()))")
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(.top, 4)
                }
            }
            .navigationTitle("Developer")
        }
        .onAppear {
            pairing.refreshStoredState()
            PendingAssetsStore.mergeLegacyAndSeed()
        }
        .sheet(isPresented: $showingDocumentPicker) {
            DocumentPicker(
                contentTypes: [
                    UTType.audio,
                    UTType.mp3,
                    UTType.mpeg4Audio,
                    UTType.wav,
                    UTType.aiff,
                ],
                allowsMultipleSelection: false,
                onPick: { urls in
                    Task { @MainActor in
                        handleDevPickedURLs(urls)
                    }
                },
                onCancel: {
                    logs.log("picker: cancelled")
                }
            )
        }
    }

    /// Processes a picked URL from the document picker: copies to Imports dir,
    /// reads metadata, inspects codec, converts non-ALAC files, then runs push.
    /// Mirrors PickerCoordinator.documentPicker behavior.
    private func handleDevPickedURLs(_ urls: [URL]) {
        guard let url = urls.first else {
            logs.log("picker: cancelled")
            return
        }

        let isSecurityScoped = url.startAccessingSecurityScopedResource()
        defer { if isSecurityScoped { url.stopAccessingSecurityScopedResource() } }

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
            fileSizeBytes = try Int64(dest.resourceValues(forKeys: [.fileSizeKey]).fileSize ?? 0)
        } catch {
            logs.log("picker: error \(error.localizedDescription)")
            return
        }

        logs.log("picker: picked \(url.lastPathComponent) (\(fileSizeBytes) bytes)")

        // Read metadata and inspect codec (same as PickerCoordinator.processPickedFile)
        Task {
            await processDevPickedFile(at: dest, originalFilename: url.lastPathComponent)
        }
    }

    private func processDevPickedFile(at fileURL: URL, originalFilename: String) async {
        let asset = AVURLAsset(url: fileURL)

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
                logs.log("Dev push: AVFoundation metadata read failed: \(error.localizedDescription)", level: .error)
            }
            return
        }

        guard let codec = await PickerCoordinator.shared.inspectAudioCodec(url: fileURL) else {
            Task { @MainActor in
                logs.log("Dev push: could not inspect audio codec — refusing", level: .error)
            }
            return
        }

        let fileSize = (try? fileURL.resourceValues(forKeys: [.fileSizeKey]).fileSize) ?? 0
        let kAppleLosslessFormatFlag_16BitSourceData: UInt32 = 1
        let alacFlags16Bit = (codec.formatFlags & kAppleLosslessFormatFlag_16BitSourceData) == kAppleLosslessFormatFlag_16BitSourceData
        let isALAC = codec.formatID == 0x616C6163
            && codec.channels == 2
            && codec.sampleRate == 44100.0
            && alacFlags16Bit

        let pushURL: URL
        if isALAC {
            Task { @MainActor in
                logs.log("Dev push: codec confirmed ALAC 16-bit stereo 44.1 kHz ✅", level: .success)
            }
            pushURL = fileURL
        } else {
            Task { @MainActor in
                logs.log("Dev push: codec is not ALAC — converting", level: .info)
            }
            guard let convertedURL = await PickerCoordinator.shared.convertToALAC(at: fileURL) else {
                Task { @MainActor in
                    logs.log("Dev push: conversion to ALAC failed — refusing", level: .error)
                }
                return
            }
            pushURL = convertedURL
        }

        Task { @MainActor in
            PushController.shared.runPush(
                fileURL: pushURL,
                title: title,
                artist: artist,
                album: album,
                durationMs: durationMs,
                audioFormat: "ALAC",
                fileExtension: "m4a"
            )
        }
    }

    private var statusCard: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 8) {
                Circle()
                    .fill(statusColor)
                    .frame(width: 10, height: 10)
                Text(statusTitle)
                    .font(.headline)
            }
            Text(statusDetail)
                .font(.subheadline)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)

            if pairing.backgroundLimited {
                Label(
                    "iOS refused the continued-processing task. Keep SelfSync in the app switcher and pair promptly; the background grace period is short.",
                    systemImage: "exclamationmark.triangle"
                )
                .font(.caption)
                .foregroundStyle(.orange)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding()
        .background(Color(.secondarySystemGroupedBackground))
        .clipShape(RoundedRectangle(cornerRadius: 12))
    }

    private var statusTitle: String {
        switch pairing.phase {
        case .idle: return "Not paired"
        case .waiting: return "Waiting for Settings"
        case .pin: return "Enter the code on this iPhone"
        case .paired(let device): return "Paired with \(device)"
        case .failed: return "Pairing failed"
        }
    }

    private var statusDetail: String {
        switch pairing.phase {
        case .idle:
            if let stored = pairing.stored {
                return "A pairing file is already stored at \(stored.url.path). Pair again to replace it."
            }
            return "Tap Pair this iPhone, then pair from Settings › Privacy & Security › Developer Mode."
        case .waiting:
            return "Open Settings › Privacy & Security › Developer Mode, tap Pair with \(OnDevicePairing.hostName), and keep SelfSync running."
        case .pin:
            return "The phone asked for a code. Type the six digits shown below into Settings."
        case .paired:
            if let stored = pairing.stored {
                return "Saved to \(stored.url.path). Tap Run test to verify the connection layer."
            }
            return "The pairing file is saved."
        case .failed(let message):
            return message
        }
    }

    private var statusColor: Color {
        switch pairing.phase {
        case .idle: return .secondary
        case .waiting: return .orange
        case .pin: return .blue
        case .paired: return .green
        case .failed: return .red
        }
    }

    private func pinCard(_ pin: String) -> some View {
        VStack(spacing: 8) {
            Text("Pairing code")
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)
                .textCase(.uppercase)
            Text(pin)
                .font(.system(size: 46, weight: .bold, design: .monospaced))
                .tracking(6)
                .textSelection(.enabled)
            Text("Settings › Privacy & Security › Developer Mode › Pair with \(OnDevicePairing.hostName)")
                .font(.caption)
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
        }
        .frame(maxWidth: .infinity)
        .padding()
        .background(Color.blue.opacity(0.12))
        .clipShape(RoundedRectangle(cornerRadius: 12))
    }

    private func color(for level: LogStore.Level) -> Color {
        switch level {
        case .info: return .primary
        case .warning: return .orange
        case .error: return .red
        case .success: return .green
        }
    }

    private func copyLog() {
        UIPasteboard.general.string = logs.text
        copied = true
        logs.log("copied \(logs.entries.count) log lines to the clipboard")
        DispatchQueue.main.asyncAfter(deadline: .now() + 2) {
            copied = false
        }
    }
}
