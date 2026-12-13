// SPDX-License-Identifier: GPL-2.0-or-later
//
// Settings: connection checklist, build id, storage usage, dev-mode toggle,
// and the hidden Developer tab unlock (tap build version 7 times).

import SwiftUI

struct SettingsView: View {
    @StateObject private var connection = ConnectionMonitor.shared
    @StateObject private var pairing = OnDevicePairing.shared
    @StateObject private var library = LibraryStore.shared
    @AppStorage("showDevTab") private var showDevTab = false
    @AppStorage("devTapCount") private var devTapCount = 0

    @State private var showingClearConfirm = false
    @State private var storageUsed = ""

    var body: some View {
        NavigationStack {
            List {
                // Connection checklist
                Section("Connection") {
                    HStack {
                        Image(systemName: wifiOn ? "wifi" : "wifi.slash")
                            .foregroundStyle(wifiOn ? .green : .red)
                        Text("Wi-Fi on")
                        Spacer()
                        Text(wifiOn ? "On" : "Off")
                            .foregroundStyle(.secondary)
                    }
                    HStack {
                        Image(systemName: connection.vpnActive ? "vpn" : "vpn.slash")
                            .foregroundStyle(connection.vpnActive ? .green : .red)
                        Text("LocalDevVPN on")
                        Spacer()
                        Text(connection.vpnActive ? "On" : "Off")
                            .foregroundStyle(.secondary)
                    }
                    HStack {
                        Image(systemName: PairingStore.exists ? "checkmark.seal" : "exclamationmark.triangle")
                            .foregroundStyle(PairingStore.exists ? .green : .orange)
                        Text("SelfSync paired")
                        Spacer()
                        Text(PairingStore.exists ? "Paired" : "Not paired")
                            .foregroundStyle(.secondary)
                    }
                }

                // Build id
                Section("About") {
                    HStack {
                        Text("Build id")
                        Spacer()
                        Text(String(cString: selfsync_build_id()))
                            .font(.caption.monospacedDigit())
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                            .minimumScaleFactor(0.75)
                    }

                    // Hidden dev tap: build version label
                    Button {
                        devTapCount += 1
                        if devTapCount >= 7 {
                            showDevTab = true
                            devTapCount = 0
                        }
                    } label: {
                        Text("Build version")
                            .foregroundStyle(.secondary)
                    }
                    .buttonStyle(.plain)

                    // Dev tab visibility switch
                    Toggle("Show Developer tab", isOn: $showDevTab)
                        .foregroundStyle(.primary)
                }

                // Storage
                Section("Storage") {
                    HStack {
                        Text("Used by SelfSync")
                        Spacer()
                        Text(storageUsed.isEmpty ? "…" : storageUsed)
                            .foregroundStyle(.secondary)
                    }
                    .onAppear { storageUsed = formatStorageUsed() }

                    Button("Clear temporary files") {
                        showingClearConfirm = true
                    }
                    .foregroundStyle(.red)
                    .alert("Clear temporary files?", isPresented: $showingClearConfirm) {
                        Button("Cancel", role: .cancel) {}
                        Button("Clear", role: .destructive) {
                            clearTemporaryFiles()
                            storageUsed = formatStorageUsed()
                        }
                    } message: {
                        Text("Deletes files in Imports/ and Converted/ that are not referenced by pending-assets.plist.")
                    }
                }
            }
            .navigationTitle("Settings")
        }
    }

    private var wifiOn: Bool {
        connection.state == .wifiWithVPN || connection.state == .wifiWithoutVPN
    }

    private func formatStorageUsed() -> String {
        let dirs: [URL] = [
            PushController.convertedDir,
            PushController.importsDir
        ]
        var total: Int64 = 0
        for dir in dirs {
            if let enumerator = FileManager.default.enumerator(at: dir, includingPropertiesForKeys: [.fileSizeKey]) {
                for case let url as URL in enumerator {
                    if let size = try? url.resourceValues(forKeys: [.fileSizeKey]).fileSize {
                        total += Int64(size)
                    }
                }
            }
        }
        return ByteCountFormatter.string(fromByteCount: total, countStyle: .file)
    }

    private func clearTemporaryFiles() {
        // Get asset file paths referenced by pending-assets.plist.
        let referenced = PendingAssetsStore.referencedFilePaths()

        let dirs: [URL] = [
            PushController.convertedDir,
            PushController.importsDir
        ]
        for dir in dirs {
            guard let enumerator = FileManager.default.enumerator(
                at: dir,
                includingPropertiesForKeys: [.fileSizeKey, .pathKey]
            ) else { continue }
            for case let url as URL in enumerator {
                let relPath = url.path.replacingOccurrences(of: NSHomeDirectory(), with: "")
                if !referenced.contains(where: { url.path.hasPrefix($0) || relPath.hasPrefix($0) }) {
                    try? FileManager.default.removeItem(at: url)
                }
            }
        }
    }
}

// MARK: - PendingAssetsStore extension for referenced paths

extension PendingAssetsStore {
    /// File paths referenced by pending-assets.plist, resolved relative to Documents.
    static func referencedFilePaths() -> [String] {
        guard let data = try? Data(contentsOf: fileURL),
              let plist = try? PropertyListSerialization.propertyList(from: data, options: [], format: nil),
              let dict = plist as? [String: Any] else {
            return []
        }
        var paths: [String] = []
        for (_, value) in dict {
            if let assetDict = value as? [String: Any],
               let filePath = assetDict["FilePath"] as? String {
                paths.append(resolveRelativePath(filePath).path)
            }
        }
        return paths
    }
}
