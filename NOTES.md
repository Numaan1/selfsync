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
ROOT CAUSE (device log, build 7b931b5): after the permanent-path fix, a 22 MB push gets through tunnel, anchor 17→18, FinishedSyncingMetadata, AFC upload + read-back + rename + FileComplete — then SyncFinished NEVER comes, even after 170 s. Phone sends `IdleExit` at ~59.9 s, then closes the channel. The old 10 s fixed read timeout was far too short for a large file move, and the wait loop `break`s on the first read timeout instead of retrying until the overall deadline. Also: the manifest lists stale pending assets (left alone correctly). Per rustunes pending_completion.rs, SyncFinished is the only terminal (§13.2) and foreign assets are declined with FileError.
RESEARCH (from device log + rustunes pending_completion.rs, docs/02 not available locally — marked UNSURE):
1. **IdleExit**: Phone sends `IdleExit` at ~59.9 s after FileComplete, then closes the channel. Appears to be the phone ending the ATC session when SyncFinished will not come. UNSURE what triggers it — docs do not cover it.
2. **15 s Ping cadence**: Phone sends `Ping` every ~15 s (0.0 s, 14.9 s, 29.9 s, 44.9 s in device log); host replies `Pong`. UNSURE if this is a documented interval or observed behavior. Ping is NOT progress — it's a keep-alive; answering it does not reset the SyncFinished wait.
3. **Stale AssetParts=4 entry blocking SyncFinished**: Manifest lists stale entries including one with AssetParts=4 (Genius only, no audio). `manifest_entry_matches` ignores AssetParts entirely — matches only on AssetID + AssetType + IsDownload. Stale entries are "left alone" in code. BUT the phone might internally wait for ALL manifest entries to resolve before sending SyncFinished — UNSURE; code ignores AssetParts, phone behavior unverified.
4. **Answering/ignoring messages**: rustunes pending_completion.rs: telemetry (Progress, SyncAllowed, InstalledAssets, AssetMetrics) tolerated; foreign assets declined with `FileError` (ErrorCode 16); own asset gets `FileComplete`; then wait for `SyncFinished`. UNSURE whether phone requires FileError for ALL foreign assets before SyncFinished.
Fixes:
- Rust `push.rs` `wait_for_sync_finished`: max 90 s after FileComplete (not scaled by file size — SyncFinished never comes even after 170 s); ANY message keeps session alive and is logged (command + elapsed seconds); `IdleExit` or channel close → `UploadedAwaitingConfirmation` (not failure, not needs-finishing); `Ping` answered but NOT progress; on timeout returns `UploadedAwaitingConfirmation` (asset id + path) — keeps pending-assets.plist entry and temp files; read-only AFC stats (permanent path size + Airlock/Media/<AssetID> size) logged.
- Rust `push.rs` `run_push` / `run_finish_pending`: persist `asset_path` in pending-assets.plist before FinishedSyncingMetadata; on awaiting confirmation skip pending-asset removal / re-handshake / read-back (keep everything for Finish pending resume).
- Rust `push.rs` `reconcile_pending_assets`: returns `Vec<String>` of asset IDs NOT in manifest ("no longer pending on phone"); `run_finish_pending` REFUSES with clear message if any stale IDs exist ("keeping record and files: <ids>").
- Rust `lib.rs`: `PushFlowResult.sync_status` + `verification_status`; FFI JSON gains `status: "uploaded_awaiting_confirmation"` + `sync_status` + `asset_path` + `verification_status` on awaiting-confirmation outcome.
- Swift `PushResultJSON` / `ImportResult`: new optional `syncStatus` + `verificationStatus` fields.
- Swift `ImportStatus`: new `awaitingConfirmation` case ("Uploaded, waiting for the phone to confirm", yellow), counted separately in end summary.
- Swift `ImportQueue`: awaiting-confirmation items NOT added to library.json, source/temp files kept, queue continues; `awaitingConfirmationCount`/`verifiedCount`/`unverifiedCount` published; `isDuplicate` checks title+artist+duration against library.json AND queue items; `setItems`/`appendItems` accept `override: Bool = false` to bypass duplicate check for re-queueing failed/unverified items.
- Swift `PushController.runPushV2`: accepts milestone "uploaded awaiting confirmation" as success (FFI returns 0).
- Swift `AddView`: summary shows awaiting confirmation / verified / unverified counts; `summaryText()` lists them.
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
CI passed on run 49460671806 (commit da92e5e, first attempt). On failure: gh run watch --exit-status; gh run view --log-failed | tail -80; max 5 attempts.
files changed: Rust/selfsync-connection/src/push.rs, Rust/selfsync-connection/src/lib.rs, App/PushController.swift, App/Models/ImportItem.swift, App/Models/ImportQueue.swift, App/Views/AddView.swift
commit hash: da92e5e
CI run ID: 49460671806
artifact download: gh run download 49460671806 --name SelfSync-unsigned-ipa
test on device: Dev tab -> Diagnose then Dev tab -> Push one file (regression); Add tab -> Choose songs/Choose folder -> preview -> Add N songs to Music -> queue per song -> end summary added/skipped/awaiting confirmation/verified/unverified/needs finishing/failed; for awaiting-confirmation item, Dev tab -> Finish pending to resume (Finish pending REFUSES if any pending asset is no longer in manifest — 'no longer pending on phone'); picker logs "picker: requested/presented/picked N file(s)" (no duplicates); buttons disabled during queue, re-enabled after; Diagnose AFC listing shows Music/Fnn folders and Airlock/Media staged files; do not print pairing data or the Ready blob; do not claim anything works on the device.
