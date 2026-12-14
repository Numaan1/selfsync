# SelfSync — current status (NOTES.md kept short)

## Current status (verified on the real iPhone, iOS 27.0.1, build e9e74d5)
Pairing, RSD tunnel via LocalDevVPN, AFC read/write (confined to SelfSyncTest), heartbeat kept open, ATC handshake works. Phone answered `RequestingSync` with `ReadyForSync`: Media anchor "0" (needs `init` before push). Read-only Diagnose lists AFC dirs, parses iTunesPrefs, handshakes to ReadyForSync, logs Media anchor — no writes.

## Code fixes this session
- **Live anchor push**: reads live Media anchor A, sends FinishedSyncingMetadata with A+1, re-handshakes. Op: update_db_info + insert_track — never insert_playlist.
- **Free-space check**: after ReadyForSync, before staging. Refuses if free < file size + 500 MB.
- **Heartbeat in push**: opened before ATC, kept open whole session.
- **PushController.swift**: AVAssetReader + AVAssetWriter (16-bit PCM 44.1 kHz stereo in, ALAC .m4a out).
- **Identity**: LibraryID minted once (getrandom CSPRNG), persisted before any phone write.
- **Diagnose (read-only)**: AFC listings, iTunesPrefs parse, heartbeat + ATC handshake, no writes.
- **Finish pending**: resumes pending assets from pending-assets.plist, FinishedSyncingMetadata, AFC upload + FileComplete per asset, SyncFinished, re-handshake. Never Reset, never deletes.
- **Pending-assets persistence**: persists before FinishedSyncingMetadata, paths relative to Documents.
- **Busy lock**: Rust SESSION_LOCK + Swift SessionLock disable buttons during operation.
- **CI commit verification**: `git rev-parse HEAD` vs `selfsync_build_id`, fails if differ.

## Open risks
- Phone requires `init` before any push (anchor "0").
- `.cig` signature requirement OPEN (rustunes docs/02 §11.5).
- CI on push via GitHub Actions.

## Push failure state after FinishedSyncingMetadata
Push fails after FinishedSyncingMetadata (anchor advanced): track row may exist without audio ("ghost track"). SelfSync stops and logs, never Reset, never deletes. No recovery — run Diagnose.

## Manifest bug — root cause (fixed)
`manifest_entry_matches` is the ONE manifest-matching function. Match: AssetID signed-decimal string == our id, AssetType == "Music", IsDownload == true. AssetParts ignored. `wait_for_manifest` reads `Params.AssetManifest.Media`.

## This session: Add tab multi-file/folder import queue (feature/add-multi-import-fixes)
Rust untouched; no FFI/protocol changes; `selfsync_run_push_v2` as-is.

Fixes:
- **LOCK**: ImportQueue does NOT hold SessionLock. Each song's push acquires/releases SessionLock independently. No double-acquire in Add flow or Finish pending.
- **STATUS**: needsFinishing only when new pending-assets.plist entries appear after a push. Pre-metadata failures are "failed - retry". cleanupPendingAssets() removes queue-added entries for pushes that never reached the phone, but skips entries belonging to .needsFinishing items (push reached the phone — metadata sent, upload done — only permanent placement failed; resume via Finish pending). Protected IDs tracked in protectedPendingAssetIDs. Never touches known real pending IDs (-7482138772736668768, 4534323996403462435). Summary: added / skipped / needs finishing / failed.
- **PICKER**: one-per-tap ("picker: ignored duplicate" if tapped while active), single-shot callback cleared after firing.
- **Tests**: Tests/ImportQueueTests.swift with mock PushServiceProtocol — two-item success queue, refused-before-sending (failed not needs-finishing), lock reentrancy, duplicate skipping.
- PushController conforms to PushServiceProtocol. LibraryStore.reset() for tests.

Files:- App/AudioPicker.swift — UIKit picker, multi-select + folder, sanitized copies to Documents/SelfSync/Imports.
- App/Views/AddView.swift — no .fileImporter. Choose songs/folder, preview list, Add N button, end summary.
- App/Models/ImportItem.swift — item model + ImportStatus enum.
- App/Models/ImportQueue.swift — sequential per-song push, SessionLock per-song, Cancel after current song, retry pause, temp cleanup.
- App/Models/PushServiceProtocol.swift — mockable push protocol.
- App/PushController.swift — conforms to PushServiceProtocol.
- App/Models/LibraryStore.swift — added reset() for tests.
- Tests/ImportQueueTests.swift — mock push tests.
- Dev tab picker untouched.

## Regression path
Dev tab -> Diagnose, then Dev tab -> Push one file.

## Next
CI passed on run 49233400983 (commit f6ae5a4). On failure: gh run watch --exit-status; gh run view --log-failed | tail -80; max 5 attempts.

files changed: App/AudioPicker.swift, App/Models/ImportItem.swift, App/Models/ImportQueue.swift, App/Models/LibraryStore.swift, App/Models/PushServiceProtocol.swift, App/PushController.swift, App/Views/AddView.swift, Tests/ImportQueueTests.swift
commit hash: f6ae5a4
CI run ID: 49233400983
artifact download: gh run download 49233400983 --name SelfSync-unsigned-ipa
test on device: Dev tab -> Diagnose then Dev tab -> Push one file (regression); Add tab -> Choose songs/Choose folder -> preview -> Add N songs to Music -> queue per song -> end summary added/skipped/needs finishing/failed; picker logs "picker: requested/presented/picked N file(s)" (no duplicates); buttons disabled during queue, re-enabled after; Diagnose from Library status card
