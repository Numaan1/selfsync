// SPDX-License-Identifier: GPL-2.0-or-later
//
// PushServiceProtocol: protocol for the push v2 operation, so tests can
// inject a mock instead of calling the real FFI. PushController conforms
// to this protocol; its runPushV2 already has the required signature.

import Foundation

protocol PushServiceProtocol: AnyObject, Sendable {
    func runPushV2(
        fileURL: URL,
        title: String,
        artist: String,
        album: String,
        durationMs: Int64,
        audioFormat: String,
        fileExtension: String,
        coverPath: String?,
        completion: @escaping (Result<PushResultJSON, PushError>) -> Void
    )
}
