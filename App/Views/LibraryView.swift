// SPDX-License-Identifier: GPL-2.0-or-later
//
// Library: persistent local store of tracks imported through SelfSync.
// Status card at top shows pairing, Wi-Fi vs cellular, LocalDevVPN,
// last known Media anchor and free space. Searchable list; swipe removes
// from THIS LIST only (never touches the phone); empty state.
// Entries from pending-assets.plist show "Needs finishing" with a Finish button.

import SwiftUI

struct LibraryView: View {
    @StateObject private var library = LibraryStore.shared
    @StateObject private var connection = ConnectionMonitor.shared
    @StateObject private var pairing = OnDevicePairing.shared
    @StateObject private var finishController = FinishController.shared
    @StateObject private var snapshotController = LibrarySnapshotController.shared

    @State private var searchText = ""
    @State private var showingConnectionDetail = false
    @State private var finishTrack: Track?

    var body: some View {
        NavigationStack {
            Group {
                if library.sortedTracks.isEmpty && !PendingAssetsStore.exists {
                    emptyState
                } else {
                    listContent
                }
            }
            .navigationTitle("Library")
            .searchable(text: $searchText, prompt: "Search tracks")
            .toolbar {
                ToolbarItem(placement: .topBarTrailing) {
                    Button {
                        showingConnectionDetail.toggle()
                    } label: {
                        Image(systemName: "info.circle")
                    }
                }
            }
            .onAppear {
                library.load()
                connection.start()
                PendingAssetsStore.mergeLegacyAndSeed()
            }
            .onDisappear {
                connection.stop()
            }
            .sheet(item: $finishTrack) { track in
                FinishPendingSheet(track: track)
            }
        }
    }

    private var emptyState: some View {
        ContentUnavailableView(
            "No tracks yet",
            systemImage: "music.note.list",
            description: Text("Tracks you import through SelfSync appear here. Use Add to bring music over from the Files app.")
        )
    }

    private var listContent: some View {
        List {
            // Status card
            statusCardSection

            // Needs finishing section (from pending-assets.plist)
            if !library.needsFinishing.isEmpty {
                Section("Needs finishing") {
                    ForEach(library.needsFinishing) { track in
                        TrackRow(track: track, onDelete: { library.remove($0) })
                            .swipeActions {
                                Button("Finish", systemImage: "arrow.clockwise") {
                                    finishTrack = track
                                }
                                .tint(.orange)
                            }
                    }
                }
            }

            // Uploaded, not confirmed section
            let notConfirmed = library.sortedTracks.filter { $0.status == .uploadedNotConfirmed }
            if !notConfirmed.isEmpty {
                Section("Uploaded, not confirmed") {
                    ForEach(notConfirmed) { track in
                        TrackRow(track: track, onDelete: { library.remove($0) })
                            .swipeActions {
                                Button("Recheck", systemImage: "arrow.clockwise") {
                                    snapshotController.run()
                                }
                                .tint(.yellow)
                            }
                    }
                }
            }

            // All tracks section
            Section("Tracks") {
                ForEach(filteredTracks) { track in
                    TrackRow(track: track, onDelete: { library.remove($0) })
                }
                .onDelete { indexSet in
                    for index in indexSet {
                        library.remove(filteredTracks[index])
                    }
                }
            }
        }
        .listStyle(.insetGrouped)
    }

    private var statusCardSection: some View {
        Section {
            VStack(alignment: .leading, spacing: 10) {
                // Top row: paired + network
                HStack(spacing: 12) {
                    statusItem(
                        icon: PairingStore.exists ? "checkmark.seal.fill" : "exclamationmark.triangle",
                        color: PairingStore.exists ? .green : .orange,
                        title: PairingStore.exists ? "Paired" : "Not paired",
                        subtitle: PairingStore.exists ? (pairing.stored.map { "Saved at \($0.url.lastPathComponent)" } ?? "") : "Pair in Settings"
                    )
                    Divider().frame(height: 40)
                    statusItem(
                        icon: connection.vpnActive ? "vpn.fill" : "vpn",
                        color: connection.vpnActive ? .green : .orange,
                        title: connection.vpnActive ? "LocalDevVPN" : "No VPN",
                        subtitle: connection.vpnActive ? "utun 10.7.0.x active" : "Turn on LocalDevVPN"
                    )
                    Divider().frame(height: 40)
                    statusItem(
                        icon: wifiIcon,
                        color: wifiColor,
                        title: wifiTitle,
                        subtitle: wifiSubtitle
                    )
                }

                // Anchor + free space
                HStack(spacing: 12) {
                    statusItem(
                        icon: "number.circle",
                        color: .blue,
                        title: "Media anchor",
                        subtitle: anchorText
                    )
                    Divider().frame(height: 40)
                    statusItem(
                        icon: "externaldrive",
                        color: .teal,
                        title: "Free space",
                        subtitle: freeSpaceText
                    )
                }

                // Check connection button + friendly line
                VStack(alignment: .leading, spacing: 8) {
                    Button {
                        connection.runDiagnoseCheck()
                    } label: {
                        Label(connection.diagnoseRunning ? "Checking…" : "Check connection",
                              systemImage: "stethoscope")
                            .frame(maxWidth: .infinity)
                    }
                    .buttonStyle(.borderedProminent)
                    .disabled(connection.diagnoseRunning || SessionLock.shared.anyRunning)

                    if !connection.friendlyLine.isEmpty {
                        HStack(spacing: 8) {
                            Image(systemName: friendlyLineIcon)
                                .foregroundStyle(friendlyLineColor)
                                .font(.caption)
                            Text(connection.friendlyLine)
                                .font(.caption)
                                .foregroundStyle(.secondary)
                            Spacer()
                        }
                        .padding(8)
                        .background(Color(.secondarySystemGroupedBackground))
                        .clipShape(RoundedRectangle(cornerRadius: 8))
                    }

                    if showingConnectionDetail && !connection.technicalDetails.isEmpty {
                        VStack(alignment: .leading, spacing: 6) {
                            Text("Technical details")
                                .font(.caption.weight(.semibold))
                                .foregroundStyle(.secondary)
                            Text(connection.technicalDetails)
                                .font(.system(.caption2, design: .monospaced))
                                .foregroundStyle(.secondary)
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .padding(8)
                                .background(Color(.tertiarySystemGroupedBackground))
                                .clipShape(RoundedRectangle(cornerRadius: 8))
                        }
                        .padding(.top, 4)
                    }
                }
            }
            .padding(8)
            .listRowInsets(EdgeInsets())
            .listRowBackground(Color.clear)
        }
    }

    private func statusItem(icon: String, color: Color, title: String, subtitle: String) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            HStack(spacing: 6) {
                Image(systemName: icon)
                    .foregroundStyle(color)
                    .font(.caption)
                Text(title)
                    .font(.caption.weight(.semibold))
            }
            Text(subtitle)
                .font(.caption2)
                .foregroundStyle(.secondary)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    private var wifiIcon: String {
        switch connection.state {
        case .wifiWithVPN, .wifiWithoutVPN: return "wifi"
        case .cellular: return "antenna.radiowaves.left.and.right"
        case .disconnected: return "wifi.slash"
        case .unknown: return "waveform"
        }
    }

    private var wifiColor: Color {
        switch connection.state {
        case .wifiWithVPN: return .green
        case .wifiWithoutVPN: return .orange
        case .cellular: return .red
        case .disconnected: return .red
        case .unknown: return .secondary
        }
    }

    private var wifiTitle: String {
        switch connection.state {
        case .wifiWithVPN: return "Wi-Fi"
        case .wifiWithoutVPN: return "Wi-Fi"
        case .cellular: return "Cellular"
        case .disconnected: return "Offline"
        case .unknown: return "Unknown"
        }
    }

    private var wifiSubtitle: String {
        switch connection.state {
        case .wifiWithVPN: return "VPN active"
        case .wifiWithoutVPN: return "No VPN detected"
        case .cellular: return "Use Wi-Fi instead"
        case .disconnected: return "No connection"
        case .unknown: return "Checking…"
        }
    }

    private var anchorText: String {
        if let identity = LibraryIdentityStore.load() {
            return "\(identity.databasePID)"
        }
        return "—"
    }

    private var freeSpaceText: String {
        // Free space is recorded by Diagnose; show placeholder until we parse it.
        return "—"
    }

    private var friendlyLineIcon: String {
        if connection.friendlyLine.contains("good") || connection.friendlyLine.contains("ready") {
            return "checkmark.circle.fill"
        } else if connection.friendlyLine.contains("running") {
            return "ellipsis.circle"
        } else {
            return "exclamationmark.triangle"
        }
    }

    private var friendlyLineColor: Color {
        if connection.friendlyLine.contains("good") || connection.friendlyLine.contains("ready") {
            return .green
        } else if connection.friendlyLine.contains("running") {
            return .blue
        } else {
            return .orange
        }
    }

    private var filteredTracks: [Track] {
        if searchText.isEmpty {
            return library.sortedTracks
        }
        return library.sortedTracks.filter {
            $0.title.localizedCaseInsensitiveContains(searchText) ||
            $0.artist.localizedCaseInsensitiveContains(searchText) ||
            $0.album.localizedCaseInsensitiveContains(searchText)
        }
    }
}

/// A single track row in the Library list.
struct TrackRow: View {
    let track: Track
    let onDelete: (Track) -> Void

    var body: some View {
        HStack(spacing: 12) {
            Image(systemName: track.status.symbolName)
                .foregroundStyle(track.status.symbolColor)
                .font(.title3)
            VStack(alignment: .leading, spacing: 2) {
                Text(track.title)
                    .font(.body)
                    .lineLimit(1)
                Text("\(track.artist) • \(track.album)")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                Text(formatDuration(track.durationMs) + " • \(track.format)")
                    .font(.caption2)
                    .foregroundStyle(.secondary)
            }
            Spacer()
            Text(track.status.displayName)
                .font(.caption2.weight(.medium))
                .padding(.horizontal, 6)
                .padding(.vertical, 2)
                .background(track.status.symbolColor.opacity(0.15))
                .foregroundStyle(track.status.symbolColor)
                .clipShape(Capsule())
        }
        .contentShape(Rectangle())
    }

    private func formatDuration(_ ms: Int64) -> String {
        let totalSeconds = Int(ms / 1000)
        let minutes = totalSeconds / 60
        let seconds = totalSeconds % 60
        return String(format: "%d:%02d", minutes, seconds)
    }
}

/// Sheet shown when the user taps "Finish" on a needs-finishing track.
struct FinishPendingSheet: View {
    let track: Track
    @StateObject private var finishController = FinishController.shared
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            VStack(spacing: 20) {
                Image(systemName: "arrow.clockwise")
                    .font(.system(size: 50))
                    .foregroundStyle(.orange)
                Text("Finish pending")
                    .font(.title2.weight(.semibold))
                Text("This will resume the pending asset for “\(track.title)” via the finish-pending flow.")
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
                    .multilineTextAlignment(.center)
                Button {
                    finishController.run()
                    dismiss()
                } label: {
                    Label("Finish now", systemImage: "arrow.clockwise")
                        .frame(maxWidth: .infinity)
                }
                .buttonStyle(.borderedProminent)
                .disabled(SessionLock.shared.anyRunning || finishController.isRunning)
            }
            .padding()
            .navigationTitle("Finish \(track.title)")
            .navigationBarTitleDisplayMode(.inline)
        }
    }
}
