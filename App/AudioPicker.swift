// SPDX-License-Identifier: GPL-2.0-or-later
//
// AudioPicker: UIKit UIDocumentPickerViewController helper, extracted from
// the Dev tab path (which is left untouched). Presents from the topmost
// view controller and retains its delegate in a static property until a
// callback fires. All callbacks fire on the main actor.
//
// Presentation is one-per-tap: while a picker is on screen, further taps
// are ignored with "picker: ignored duplicate". The delegate callback is
// single-shot: it is cleared after it fires so the same delegate object
// cannot deliver two callbacks for one presentation.
//
// Log lines (also written to LogStore):
//   picker: requested
//   picker: presented
//   picker: picked N file(s)
//   picker: cancelled
//   picker: ignored duplicate
//   picker: copy failed <error>

import Foundation
import UIKit
import UniformTypeIdentifiers

/// Audio extensions recognized when enumerating a chosen folder.
private let audioExtensions: Set<String> = [
    "mp3", "m4a", "aac", "wav", "aif", "aiff", "caf", "flac", "alac",
]

@MainActor
enum AudioPicker {
    /// Whether a picker is currently on screen. Used to ignore duplicate taps.
    private static var isPresenting = false

    /// Present a file picker for one or more audio files.
    /// - Parameter multiple: when true, allows multiple selection.
    /// - Parameter onPick: called on the main actor with the chosen file URLs
    ///   (sandbox copies, asCopy: true).
    static func presentFiles(multiple: Bool, onPick: @escaping ([URL]) -> Void) {
        if isPresenting {
            logs.log("picker: ignored duplicate")
            return
        }
        logs.log("picker: requested")
        isPresenting = true
        AudioPickerDelegate.shared.onPickFiles = onPick
        AudioPickerDelegate.shared.onPickFolder = nil

        let picker = UIDocumentPickerViewController(
            forOpeningContentTypes: [UTType.audio],
            asCopy: true
        )
        picker.allowsMultipleSelection = multiple
        picker.shouldShowFileExtensions = true
        picker.delegate = AudioPickerDelegate.shared

        present(picker)
    }

    /// Present a folder picker. The chosen folder is accessed via its
    /// security-scoped URL, enumerated recursively for audio files, and each
    /// file is copied into Documents/SelfSync/Imports with a sanitized unique
    /// name.
    /// - Parameter onPick: called on the main actor with the URLs of the
    ///   files that were copied into Imports.
    static func presentFolder(onPick: @escaping ([URL]) -> Void) {
        if isPresenting {
            logs.log("picker: ignored duplicate")
            return
        }
        logs.log("picker: requested")
        isPresenting = true
        AudioPickerDelegate.shared.onPickFiles = nil
        AudioPickerDelegate.shared.onPickFolder = onPick

        let picker = UIDocumentPickerViewController(
            forOpeningContentTypes: [UTType.folder],
            asCopy: false
        )
        picker.allowsMultipleSelection = false
        picker.shouldShowFileExtensions = true
        picker.delegate = AudioPickerDelegate.shared

        present(picker)
    }

    /// Mark the picker as dismissed so a new presentation can occur.
    static func pickerDidDismiss() {
        isPresenting = false
    }

    // MARK: - Private

    private static func present(_ picker: UIDocumentPickerViewController) {
        guard let root = topmostViewController() else {
            logs.log("picker: presented failed — no view controller", level: .error)
            isPresenting = false
            return
        }
        logs.log("picker: presented")
        root.present(picker, animated: true)
    }

    /// Walk `presentedViewController` from the key window's root to find the
    /// topmost view controller.
    private static func topmostViewController() -> UIViewController? {
        guard let keyWindow = UIApplication.shared.connectedScenes
            .compactMap({ $0 as? UIWindowScene })
            .flatMap({ $0.windows })
            .first(where: { $0.isKeyWindow }) else {
            return UIApplication.shared.windows.first?.rootViewController
        }
        var vc: UIViewController? = keyWindow.rootViewController
        while let presented = vc?.presentedViewController {
            vc = presented
        }
        return vc
    }

    /// Sanitize a filename component: strip path separators and dangerous
    /// characters, collapse whitespace. Falls back to "import" if empty.
    private static func sanitizeFileName(_ name: String) -> String {
        let bad: Set<Character> = ["/", "\\", ":", "*", "?", "\"", "<", ">", "|", "\0"]
        let cleaned = name.filter { !bad.contains($0) }
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .replacingOccurrences(of: "\\s+", with: "_", options: .regularExpression)
        return cleaned.isEmpty ? "import" : cleaned
    }

    /// Make a unique file name in `dir` for `baseName` (without extension),
    /// appending " (1)", " (2)", … before the extension as needed.
    private static func uniqueURL(in dir: URL, baseName: String, ext: String) -> URL {
        let candidate = dir.appendingPathComponent("\(baseName).\(ext)")
        guard FileManager.default.fileExists(atPath: candidate.path) else {
            return candidate
        }
        var index = 1
        while true {
            let numbered = dir.appendingPathComponent("\(baseName) (\(index)).\(ext)")
            if !FileManager.default.fileExists(atPath: numbered.path) {
                return numbered
            }
            index += 1
        }
    }

    /// Free disk space in bytes for the app container, or nil.
    private static func freeDiskBytes() -> Int64? {
        do {
            let attrs = try FileManager.default.attributesOfFileSystem(
                forPath: NSHomeDirectory()
            )
            return attrs[.systemFreeSize] as? Int64
        } catch {
            return nil
        }
    }

    /// The shared delegate, retained as a static property until a callback
    /// fires (so ARC doesn't deallocate it while the picker is on screen).
    private final class AudioPickerDelegate: NSObject, UIDocumentPickerDelegate {
        static let shared = AudioPickerDelegate()
        private override init() {}

        var onPickFiles: (([URL]) -> Void)?
        var onPickFolder: (([URL]) -> Void)?

        private var pendingFolderURL: URL? // security-scoped folder URL

        func documentPicker(_ controller: UIDocumentPickerViewController, didPickDocumentsAt urls: [URL]) {
            controller.dismiss(animated: true)

            // Single-shot: clear the callback so it can't fire twice.
            defer {
                onPickFiles = nil
                onPickFolder = nil
                AudioPicker.pickerDidDismiss()
            }

            // Folder path: enumerate recursively, copy audio files into Imports.
            if let onPickFolder = self.onPickFolder, let folderURL = urls.first {
                Task { @MainActor in
                    self.handleFolderPicked(folderURL, onPick: onPickFolder)
                }
                return
            }

            // Files path.
            if let onPickFiles = self.onPickFiles, !urls.isEmpty {
                Task { @MainActor in
                    logs.log("picker: picked \(urls.count) file(s)")
                    onPickFiles(urls)
                }
                return
            }

            Task { @MainActor in
                logs.log("picker: cancelled")
            }
        }

        func documentPickerWasCancelled(_ controller: UIDocumentPickerViewController) {
            controller.dismiss(animated: true)

            // Single-shot: clear the callback so it can't fire twice.
            defer {
                onPickFiles = nil
                onPickFolder = nil
                AudioPicker.pickerDidDismiss()
            }

            Task { @MainActor in
                logs.log("picker: cancelled")
            }
        }

        // MARK: - Folder handling

        private func handleFolderPicked(_ folderURL: URL, onPick: @escaping ([URL]) -> Void) {
            guard folderURL.startAccessingSecurityScopedResource() else {
                logs.log("picker: copy failed — could not access folder", level: .error)
                onPick([])
                return
            }
            defer { folderURL.stopAccessingSecurityScopedResource() }

            let fileManager = FileManager.default
            let importsDir = PushController.importsDir

            // Enumerate audio files recursively.
            var audioURLs: [URL] = []
            let enumOptions: FileManager.DirectoryEnumerationOptions = [
                .skipsPackageDescendants, .skipsHiddenFiles,
            ]
            guard let enumerator = fileManager.enumerator(
                at: folderURL,
                includingPropertiesForKeys: [.fileSizeKey, .isRegularFileKey],
                options: enumOptions
            ) else {
                logs.log("picker: copy failed — could not enumerate folder", level: .error)
                onPick([])
                return
            }
            for case let fileURL as URL in enumerator {
                guard let resourceValues = try? fileURL.resourceValues(
                    forKeys: [.isRegularFileKey, .fileSizeKey]
                ),
                resourceValues.isRegularFile == true else { continue }
                let ext = fileURL.pathExtension.lowercased()
                guard audioExtensions.contains(ext) else { continue }
                audioURLs.append(fileURL)
            }

            // Total size check: refuse if > 10 GB.
            let maxTotalBytes: Int64 = 10 * 1024 * 1024 * 1024
            var totalSize: Int64 = 0
            for url in audioURLs {
                totalSize += Int64((try? url.resourceValues(forKeys: [.fileSizeKey]).fileSize) ?? 0)
            }
            if totalSize > maxTotalBytes {
                logs.log(
                    "picker: copy failed — folder too large (\(ByteCountFormatter.string(fromByteCount: totalSize, countStyle: .file)) > 10 GB)",
                    level: .error
                )
                onPick([])
                return
            }

            // Free disk check: refuse if free space is too low.
            if let free = freeDiskBytes(), free < totalSize + 500 * 1024 * 1024 {
                logs.log(
                    "picker: copy failed — not enough free space (\(ByteCountFormatter.string(fromByteCount: free, countStyle: .file)) available, need \(ByteCountFormatter.string(fromByteCount: totalSize + 500 * 1024 * 1024, countStyle: .file)))",
                    level: .error
                )
                onPick([])
                return
            }

            // Copy each audio file into Imports with a sanitized unique name.
            var copiedURLs: [URL] = []
            for (index, sourceURL) in audioURLs.enumerated() {
                let ext = sourceURL.pathExtension.isEmpty ? "m4a" : sourceURL.pathExtension
                let baseName = sanitizeFileName(sourceURL.deletingPathExtension().lastPathComponent)
                let destURL = uniqueURL(in: importsDir, baseName: baseName, ext: ext)
                do {
                    if fileManager.fileExists(atPath: destURL.path) {
                        try fileManager.removeItem(at: destURL)
                    }
                    try fileManager.copyItem(at: sourceURL, to: destURL)
                    copiedURLs.append(destURL)
                } catch {
                    logs.log("picker: copy failed — \(error.localizedDescription)", level: .error)
                    continue
                }
                if (index + 1) % 25 == 0 {
                    logs.log("picker: copied \(index + 1) of \(audioURLs.count) files")
                }
            }
            logs.log("picker: copied \(copiedURLs.count) of \(audioURLs.count) audio files to Imports")
            onPick(copiedURLs)
        }
    }

    private static var logs: LogStore {
        LogStore.shared
    }
}
