# SelfSync — current status (NOTES.md kept short)

## Current status (verified on the real iPhone, iOS 27.0.1, build e9e74d5)
Pairing, RSD tunnel via LocalDevVPN, AFC read/write (confined to SelfSyncTest), heartbeat kept open, ATC handshake works. Phone answered `RequestingSync` with `ReadyForSync`: Media anchor "0" (needs `init` before push). Read-only Diagnose lists AFC dirs, parses iTunesPrefs, handshakes to ReadyForSync, logs Media anchor — no writes.

## Code fixes this session
- **Live anchor push**: reads live Media anchor A, sends FinishedSyncingMetadata with A+1, re-handshakes. Op: update_db_info + insert_track — never insert_playlist.
- **Free-space check**: after ReadyForSync, before staging. Refuses if free < file size + 500 MB.
- **Heartbeat in push**: opened before ATC, kept open whole session.
- **PushController.swift**: AVAssetReader + AVAssetWriter (16-bit PCM 44.1 kHz stereo in, ALAC .m4a out).
- **Identity**: LibraryID minted once (getrandom CSPRNG), persisted before any phone write.
- **Diagnose (read-only)**: AFC listings incl. `iTunes_Control/Music` (Fnn folders) and `Airlock/Media`; iTunesPrefs parse; heartbeat + ATC handshake; no writes.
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

## This session: SyncFinished timeout → "uploaded, awaiting confirmation" (feature/fix-syncfinished-timeout)
ROOT CAUSE (device log, build 7b931b5): after the permanent-path fix, a 22 MB push gets through tunnel, anchor 17→18, FinishedSyncingMetadata, AFC upload + read-back + rename + FileComplete — then times out waiting for SyncFinished after 10 s. The 10 s fixed read timeout is far too short for a large file move, and the wait loop `break`s on the first read timeout instead of retrying until the overall deadline. Also: the manifest lists stale pending assets (left alone correctly). Per rustunes pending_completion.rs, SyncFinished is the only terminal (§13.2) and foreign assets are declined with FileError.

Fixes:
- Rust `push.rs` `wait_for_sync_finished`: timeout scales with file size (60 s base + 5 s per MiB, max 10 min); ANY message (Progress etc.) resets the idle sense and is logged (command name + one-line summary, full plist for unknown commands) with elapsed seconds; on overall timeout returns `UploadedAwaitingConfirmation` (asset id + asset path) INSTEAD of failure — keeps pending-assets.plist entry and temp files; then read-only AFC stats (permanent path size + Airlock/Media/<AssetID> size) logged.
- Rust `push.rs` `run_push` / `run_finish_pending`: persist `asset_path` in pending-assets.plist before FinishedSyncingMetadata; on awaiting confirmation skip the pending-asset removal / re-handshake / read-back (keep everything for Finish pending resume).
- Rust `lib.rs`: `PushFlowResult.sync_status`; FFI JSON gains `status: "uploaded_awaiting_confirmation"` + `sync_status` + `asset_path` on the awaiting-confirmation outcome.
- Swift `PushResultJSON` / `ImportResult`: new optional `syncStatus` field.
- Swift `ImportStatus`: new `awaitingConfirmation` case shown as "Uploaded, waiting for the phone to confirm", counted separately in the end summary.
- Swift `ImportQueue`: awaiting-confirmation items are NOT added to library.json, source/temp files kept, queue continues to next item; `awaitingConfirmationCount` published.
- Swift `PushController.runPushV2`: accepts milestone "uploaded awaiting confirmation" as success (FFI returns 0).
- Swift `AddView`: summary shows "Awaiting confirmation" count; `summaryText()` lists them.
- `PushController.pushView` (queue cell) uses `status.symbolColor`/`.displayName` (yellow for awaiting confirmation).

Naming rules from rustunes docs/02 §12.3-12.4 and §13-14 marked UNSURE (docs not available locally; based on rustunes pending_completion.rs: SyncFinished is the only terminal, foreign assets declined with FileError, telemetry tolerated).

## Plan for stale pending assets (NOT yet implemented — see risks)
Pending-assets.plist currently holds stale entries from earlier SSYNC-era pushes (e.g. 4658566310197782243, 3807363381889525468, 8364261381554530780). Planned handling:
- (a) Finish them by uploading the same ALAC file for each pending id whose file we still have — Finish pending reuses the Airlock/Media/<AssetID> file if present with matching size (skip re-upload), otherwise re-uploads, then FileComplete + SyncFinished.
- (b) Protocol way to decline assets: rustunes sends `FileError` (ErrorCode 16, ErrorIsVisible false) for assets it does not intend to supply, then `FileComplete` for its own asset, then waits for SyncFinished (pending_completion.rs).
- (c) Effect on anchor: per docs/02 §14.3-14.4, abandoning after the manifest still advances the anchor; a retry uses the live anchor and identical operations/same reserved PIDs (no new PIDs).

## Regression path
Dev tab -> Diagnose, then Dev tab -> Push one file.

## Next
CI passed on run 49415046694 (commit 94fd6f4, attempt 2 — attempt 1 failed on runner capacity, not code). On failure: gh run watch --exit-status; gh run view --log-failed | tail -80; max 5 attempts.

files changed: Rust/selfsync-connection/src/push.rs, Rust/selfsync-connection/src/lib.rs, Rust/selfsync-connection/src/diagnose.rs, App/PushController.swift, App/Models/ImportItem.swift, App/Models/ImportQueue.swift, App/Views/AddView.swift
commit hash: 94fd6f4
CI run ID: 49415046694
artifact download: gh run download 49415046694 --name SelfSync-unsigned-ipa
test on device: Dev tab -> Diagnose then Dev tab -> Push one file (regression); Add tab -> Choose songs/Choose folder -> preview -> Add N songs to Music -> queue per song -> end summary added/skipped/awaiting confirmation/needs finishing/failed; for an awaiting-confirmation item, Dev tab -> Finish pending to resume; picker logs "picker: requested/presented/picked N file(s)" (no duplicates); buttons disabled during queue, re-enabled after; Diagnose from Library status card; Diagnose AFC listing shows Music/Fnn folders and Airlock/Media staged files; do not print pairing data or the Ready blob; do not claim anything works on the device.
