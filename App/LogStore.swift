import Foundation
import SwiftUI

/// Shared, timestamped log shown on screen and copied by the user.
///
/// It is its own type on purpose: the AFC/ATC steps in the next session must use the
/// same log, so nothing about it may depend on the pairing screen.
@MainActor
final class LogStore: ObservableObject {
    enum Level: String {
        case info = "INFO"
        case warning = "WARN"
        case error = "ERROR"
        case success = "OK"
    }

    struct Entry: Identifiable {
        let id = UUID()
        let timestamp: String
        let level: Level
        let message: String

        var line: String { "\(timestamp) \(level.rawValue) \(message)" }
    }

    static let shared = LogStore()

    @Published private(set) var entries: [Entry] = []

    /// Keep the UI responsive and the copy buffer bounded.
    private let limit = 4_000
    private let formatter: DateFormatter

    private init() {
        let formatter = DateFormatter()
        formatter.locale = Locale(identifier: "en_US_POSIX")
        formatter.dateFormat = "HH:mm:ss.SSS"
        self.formatter = formatter
    }

    var text: String {
        entries.map(\.line).joined(separator: "\n")
    }

    func log(_ message: String, level: Level = .info) {
        let entry = Entry(timestamp: formatter.string(from: Date()), level: level, message: message)
        entries.append(entry)
        NSLog("[SelfSync] %@ %@", level.rawValue, message)
        if entries.count > limit {
            entries.removeFirst(entries.count - limit)
        }
    }

    func clear() {
        entries.removeAll()
    }
}
