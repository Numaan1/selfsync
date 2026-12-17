// SPDX-License-Identifier: GPL-2.0-or-later
//
// Add flow: choose songs or folder -> preview list -> "Add N songs to Music" ->
// import queue (one push v2 session per song, sequential) -> end summary.
// Uses the additive `selfsync_run_push_v2` FFI. No .fileImporter anywhere.

import AVFoundation
import PhotosUI
import SwiftUI
import UIKit

struct AddView: View {
    @StateObject private var logs = LogStore.shared
    @StateObject private var library = LibraryStore.shared
    @StateObject private var queue = ImportQueue.shared

    @State private var phase: AddPhase = .idle
    @State private var pickedItems: [ImportItem] = []
    @State private var coverTargetID: UUID?
    @State private var showCoverSourceDialog = false
    @State private var showCoverPhotoPicker = false
    @State private var showCoverFilePicker = false
    @State private var photoPickerItem: PhotosPickerItem?

    var body: some View {
        NavigationStack {
            Group {
                switch phase {
                case .idle:
                    idleView
                case .items:
                    itemsView
                case .queue:
                    queueView
                case .summary:
                    summaryView
                }
            }
            .confirmationDialog("Choose cover", isPresented: $showCoverSourceDialog, titleVisibility: .visible) {
                Button("Photo Library") {
                    DispatchQueue.main.asyncAfter(deadline: .now() + 0.3) { showCoverPhotoPicker = true }
                }
                Button("Files") {
                    DispatchQueue.main.asyncAfter(deadline: .now() + 0.3) { showCoverFilePicker = true }
                }
                Button("Cancel", role: .cancel) { coverTargetID = nil }
            } message: {
                Text("Pick a cover image for this song")
            }
            .photosPicker(isPresented: $showCoverPhotoPicker, selection: $photoPickerItem, matching: .images)
            .sheet(isPresented: $showCoverFilePicker) {
                DocumentPicker(
                    contentTypes: [.image],
                    allowsMultipleSelection: false,
                    onPick: { urls in
                        showCoverFilePicker = false
                        if let url = urls.first { loadCoverFile(url) }
                        else { coverTargetID = nil }
                    },
                    onCancel: {
                        showCoverFilePicker = false
                        coverTargetID = nil
                    }
                )
            }
            .onChange(of: photoPickerItem) { _, newItem in
                guard let newItem, let target = coverTargetID else { return }
                Task { @MainActor in
                    if let data = try? await newItem.loadTransferable(type: Data.self) {
                        applyCoverData(data, to: target)
                    } else {
                        logs.log("Cover: could not read selected photo", level: .error)
                        coverTargetID = nil
                    }
                    photoPickerItem = nil
                }
            }
            .navigationTitle("Add to Music")
            .toolbar {
                ToolbarItem(placement: .topBarLeading) {
                    if phase == .idle || phase == .items {
                        Button("Cancel") { phase = .idle; pickedItems = [] }
                    }
                }
            }
        }
    }

    // MARK: - Idle

    private var idleView: some View {
        ContentUnavailableView(
            "Add music",
            systemImage: "plus.music.note",
            description: Text("Choose songs or a folder to import into SelfSync.")
        )
        .overlay(alignment: .bottom) {
            VStack(spacing: 10) {
                Button {
                    logs.log("picker: requested")
                    AudioPicker.presentFiles(multiple: true) { urls in
                        Task { @MainActor in
                            await handlePickedFiles(urls)
                        }
                    }
                } label: {
                    Label("Choose songs", systemImage: "music.note")
                        .frame(maxWidth: .infinity)
                }
                .buttonStyle(.borderedProminent)
                .disabled(SessionLock.shared.anyRunning || queue.isProcessing)

                Button {
                    logs.log("picker: requested")
                    AudioPicker.presentFolder { urls in
                        Task { @MainActor in
                            await handlePickedFiles(urls)
                        }
                    }
                } label: {
                    Label("Choose folder", systemImage: "folder")
                        .frame(maxWidth: .infinity)
                }
                .buttonStyle(.bordered)
                .disabled(SessionLock.shared.anyRunning || queue.isProcessing)
            }
            .padding()
        }
    }

    // MARK: - Items (preview)

    private var itemsView: some View {
        VStack(spacing: 0) {
            List {
                ForEach(pickedItems) { item in
                    PickedItemRow(
                        item: item,
                        onChooseCover: {
                            coverTargetID = item.id
                            showCoverSourceDialog = true
                        },
                        onRemoveCover: {
                            if let idx = pickedItems.firstIndex(where: { $0.id == item.id }) {
                                CoverArtwork.delete(pickedItems[idx].coverPath)
                                pickedItems[idx].coverPath = nil
                                logs.log("Cover: removed for \(pickedItems[idx].fileName)", level: .info)
                            }
                        }
                    )
                }
                .onDelete { indexSet in
                    pickedItems.remove(atOffsets: indexSet)
                }
            }

            VStack(alignment: .leading, spacing: 8) {
                HStack {
                    Text("\(pickedItems.count) song\(pickedItems.count == 1 ? "" : "s")")
                        .font(.headline)
                    Spacer()
                    Text("Est. ALAC: \(estimatedALACSizeText)")
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                }

                if let free = freeSpaceBytes(), let total = estimatedTotalALACSize() {
                    let fits = total <= Int64(free)
                    HStack {
                        Image(systemName: fits ? "checkmark.circle" : "exclamationmark.triangle")
                            .foregroundStyle(fits ? .green : .orange)
                        Text("Free space: \(ByteCountFormatter.string(fromByteCount: free, countStyle: .file))")
                            .foregroundStyle(.secondary)
                        if !fits {
                            Text("— not enough free space")
                                .font(.caption)
                                .foregroundStyle(.orange)
                        }
                    }
                }
            }
            .padding()

            Button {
                startQueue()
            } label: {
                Label("Add \(pickedItems.count) song\(pickedItems.count == 1 ? "" : "s") to Music",
                      systemImage: "plus")
                    .frame(maxWidth: .infinity)
            }
            .buttonStyle(.borderedProminent)
            .controlSize(.large)
            .disabled(SessionLock.shared.anyRunning || queue.isProcessing || pickedItems.isEmpty)
            .padding(.horizontal)
        }
    }

    // MARK: - Queue

    private var queueView: some View {
        VStack(spacing: 20) {
            Text(queue.progressText)
                .font(.headline)

            if let idx = queue.currentItemIndex, idx < queue.items.count {
                let item = queue.items[idx]
                VStack(alignment: .leading, spacing: 6) {
                    Text(item.fileName)
                        .font(.subheadline.weight(.medium))
                        .lineLimit(1)
                    Text(item.status.displayName)
                        .font(.caption)
                        .foregroundStyle(item.status.symbolColor)
                }
            }

            if !queue.pauseReason.isEmpty {
                VStack(spacing: 8) {
                    Text(queue.pauseReason)
                        .font(.subheadline)
                        .foregroundStyle(.orange)
                    Button {
                        queue.resume()
                    } label: {
                        Label("Retry", systemImage: "arrow.clockwise")
                            .frame(maxWidth: .infinity)
                    }
                    .buttonStyle(.bordered)
                    .disabled(SessionLock.shared.anyRunning)
                }
                .padding()
                .background(Color.orange.opacity(0.10))
                .clipShape(RoundedRectangle(cornerRadius: 10))
            }

            ProgressView()
                .controlSize(.regular)

            Button {
                queue.cancel()
            } label: {
                Label("Cancel after current song", systemImage: "stop.circle")
                    .frame(maxWidth: .infinity)
            }
            .buttonStyle(.bordered)
            .tint(.red)
        }
        .padding()
    }

    // MARK: - Summary

    private var summaryView: some View {
        VStack(spacing: 20) {
            Image(systemName: "checkmark.circle.fill")
                .font(.system(size: 60))
                .foregroundStyle(.green)

            Text("Import complete")
                .font(.title2.weight(.semibold))

            VStack(alignment: .leading, spacing: 8) {
                HStack {
                    Text("Added")
                    Spacer()
                    Text("\(queue.addedCount)").foregroundStyle(.green)
                }
                HStack {
                    Text("Skipped")
                    Spacer()
                    Text("\(queue.skippedCount)").foregroundStyle(.secondary)
                }
                HStack {
                    Text("Failed")
                    Spacer()
                    Text("\(queue.failedCount)").foregroundStyle(.red)
                }
                HStack {
                    Text("Needs finishing")
                    Spacer()
                    Text("\(queue.needsFinishingCount)").foregroundStyle(.orange)
                }
                HStack {
                    Text("Awaiting confirmation")
                    Spacer()
                    Text("\(queue.awaitingConfirmationCount)").foregroundStyle(.yellow)
                }
                HStack {
                    Text("Verified")
                    Spacer()
                    Text("\(queue.verifiedCount)").foregroundStyle(.green)
                }
                HStack {
                    Text("Unverified")
                    Spacer()
                    Text("\(queue.unverifiedCount)").foregroundStyle(.orange)
                }
            }
            .padding()
            .background(Color(.secondarySystemGroupedBackground))
            .clipShape(RoundedRectangle(cornerRadius: 10))

            Button {
                UIPasteboard.general.string = summaryText()
            } label: {
                Label("Copy details", systemImage: "doc.on.doc")
                    .frame(maxWidth: .infinity)
            }
            .buttonStyle(.bordered)

            Button {
                phase = .idle
                pickedItems = []
            } label: {
                Label("Done", systemImage: "checkmark")
                    .frame(maxWidth: .infinity)
            }
            .buttonStyle(.borderedProminent)
        }
        .padding()
    }

    // MARK: - Actions

    private func handlePickedFiles(_ urls: [URL]) async {
        guard !urls.isEmpty else {
            logs.log("picker: cancelled")
            return
        }

        var items: [ImportItem] = []
        for url in urls {
            do {
                let item = try await makeImportItem(from: url)
                items.append(item)
            } catch {
                logs.log("Import: could not inspect \(url.lastPathComponent): \(error.localizedDescription)", level: .error)
            }
        }

        pickedItems = items
        phase = .items
    }

    private func makeImportItem(from url: URL) async throws -> ImportItem {
        let fileName = url.lastPathComponent
        let fileSize = Int64((try? url.resourceValues(forKeys: [.fileSizeKey]).fileSize) ?? 0)

        let asset = AVURLAsset(url: url)
        var title = url.deletingPathExtension().lastPathComponent
        var artist = ""
        var album = ""
        var durationMs: Int64 = 0
        var sourceFormat = "Unknown"

        if let metadata = try? await asset.load(.metadata) {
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
        }
        if let duration = try? await asset.load(.duration) {
            durationMs = Int64(CMTimeGetSeconds(duration) * 1000)
        }

        if let codec = await inspectAudioCodec(url: url) {
            sourceFormat = PushController.codecName(for: codec.formatID)
        }

        let estimatedALACSize = estimateALACSize(fileSize: fileSize, sourceFormat: sourceFormat, url: url)
        let itemID = UUID()
        let coverPath = await CoverArtwork.embeddedCoverPath(from: url, id: itemID)

        return ImportItem(
            id: itemID,
            sourceURL: url,
            fileName: fileName,
            title: title,
            artist: artist,
            album: album,
            durationMs: durationMs,
            fileSize: fileSize,
            sourceFormat: sourceFormat,
            estimatedALACSize: estimatedALACSize,
            coverPath: coverPath,
            status: .queued
        )
    }

    private func loadCoverFile(_ url: URL) {
        guard let target = coverTargetID else { return }
        let didStart = url.startAccessingSecurityScopedResource()
        defer { if didStart { url.stopAccessingSecurityScopedResource() } }
        guard let data = try? Data(contentsOf: url) else {
            logs.log("Cover: could not read \(url.lastPathComponent)", level: .error)
            coverTargetID = nil
            return
        }
        applyCoverData(data, to: target)
    }

    private func applyCoverData(_ data: Data, to id: UUID) {
        defer { coverTargetID = nil }
        guard let idx = pickedItems.firstIndex(where: { $0.id == id }) else { return }
        guard let path = CoverArtwork.saveProcessed(data: data, id: id) else {
            logs.log("Cover: unsupported image for \(pickedItems[idx].fileName) — not used", level: .error)
            return
        }
        CoverArtwork.delete(pickedItems[idx].coverPath)
        pickedItems[idx].coverPath = path
        logs.log("Cover: JPEG saved for \(pickedItems[idx].fileName) (max 1000 px, q0.85)", level: .success)
    }

    private func inspectAudioCodec(url: URL) async -> (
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

    private func estimateALACSize(fileSize: Int64, sourceFormat: String, url: URL) -> Int64 {
        if sourceFormat == "ALAC" {
            return fileSize
        }
        // ALAC is typically ~60-70% of lossy source, ~same for lossless
        return Int64(Double(fileSize) * 0.7)
    }

    private var estimatedALACSizeText: String {
        let total = estimatedTotalALACSize() ?? 0
        return ByteCountFormatter.string(fromByteCount: total, countStyle: .file)
    }

    private func estimatedTotalALACSize() -> Int64? {
        pickedItems.reduce(0) { $0 + $1.estimatedALACSize }
    }

    private func freeSpaceBytes() -> Int64? {
        do {
            let attrs = try FileManager.default.attributesOfFileSystem(forPath: NSHomeDirectory())
            return attrs[.systemFreeSize] as? Int64
        } catch {
            return nil
        }
    }

    private func startQueue() {
        guard LibraryIdentityStore.exists else {
            logs.log("Add: run Init first — no library identity.", level: .error)
            return
        }
        queue.setItems(pickedItems)
        if queue.items.isEmpty {
            // All items were duplicates; nothing to process.
            phase = .summary
            return
        }
        queue.start()
        phase = .queue

        // Observe queue completion to show summary.
        Task {
            while queue.isProcessing || queue.isPaused {
                try? await Task.sleep(nanoseconds: 500_000_000) // 0.5s
            }
            await MainActor.run {
                phase = .summary
            }
        }
    }

    private func summaryText() -> String {
        var lines: [String] = []
        lines.append("SelfSync import summary")
        lines.append("Added: \(queue.addedCount)")
        lines.append("Skipped: \(queue.skippedCount)")
        lines.append("Awaiting confirmation: \(queue.awaitingConfirmationCount) (\(queue.verifiedCount) verified, \(queue.unverifiedCount) unverified)")
        lines.append("Failed: \(queue.failedCount)")
        lines.append("")
        for item in queue.items where item.status == .done {
            if let r = item.result {
                lines.append("\(item.fileName) — trackPID=\(r.trackPID) albumPID=\(r.albumPID) artistPID=\(r.artistPID) (\(r.verificationStatus ?? "not_attempted"))")
            }
        }
        for item in queue.items where item.status == .failed {
            lines.append("\(item.fileName) — FAILED: \(item.errorMessage ?? "unknown")")
        }
        for item in queue.items where item.status == .needsFinishing {
            lines.append("\(item.fileName) — needs finishing")
        }
        for item in queue.items where item.status == .awaitingConfirmation {
            lines.append("\(item.fileName) — awaiting confirmation (sync_status=\(item.result?.syncStatus ?? "unknown"), verification=\(item.result?.verificationStatus ?? "not_attempted"))")
        }
        return lines.joined(separator: "\n")
    }
}

enum AddPhase {
    case idle, items, queue, summary
}

/// A single picked item row in the preview list, with swipe-to-remove.
struct PickedItemRow: View {
    let item: ImportItem
    let onChooseCover: () -> Void
    let onRemoveCover: () -> Void

    var body: some View {
        HStack(spacing: 12) {
            Group {
                if let path = item.coverPath, let image = UIImage(contentsOfFile: path) {
                    Image(uiImage: image)
                        .resizable()
                        .scaledToFill()
                } else {
                    Image(systemName: "music.note")
                        .foregroundStyle(.secondary)
                        .font(.title3)
                }
            }
            .frame(width: 52, height: 52)
            .background(Color(.secondarySystemFill))
            .clipShape(RoundedRectangle(cornerRadius: 6))

            VStack(alignment: .leading, spacing: 2) {
                Text(item.title.isEmpty ? item.fileName : item.title)
                    .font(.body)
                    .lineLimit(1)
                if !item.artist.isEmpty || !item.album.isEmpty {
                    Text("\(item.artist) • \(item.album)")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                }
                Text(formatDuration(item.durationMs) + " • \(item.sourceFormat) • \(ByteCountFormatter.string(fromByteCount: item.fileSize, countStyle: .file))")
                    .font(.caption2)
                    .foregroundStyle(.secondary)
            }
            Spacer()
            VStack(alignment: .trailing, spacing: 4) {
                Button(item.coverPath == nil ? "Choose cover" : "Change cover", action: onChooseCover)
                    .font(.caption)
                    .buttonStyle(.bordered)
                    .controlSize(.small)
                if item.coverPath != nil {
                    Button("Remove cover", role: .destructive, action: onRemoveCover)
                        .font(.caption)
                        .buttonStyle(.bordered)
                        .controlSize(.small)
                }
            }
        }
    }

    private func formatDuration(_ ms: Int64) -> String {
        let totalSeconds = Int(ms / 1000)
        let minutes = totalSeconds / 60
        let seconds = totalSeconds % 60
        return String(format: "%d:%02d", minutes, seconds)
    }
}
