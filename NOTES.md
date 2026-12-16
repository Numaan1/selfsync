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
- **ImportQueue.swift**: real codec inspection + ALAC conversion in `prepareALAC` (was a stub); watchdog (10s) around `selfsync_run_push_v2`; normal success case added to switch (was missing → queue hang); `finishProcessing` logs end summary; `SessionLock` released via `defer`.
- **PushController.swift**: `PairingStore.load()` cached once (app launch + after save); not re-read from view `onAppear`.
- **DiagnoseController.swift**: read-only library check — local pending-assets.plist / attempts.json / library.json logged; Rust diagnose adds AFC-stat of known Music paths + Fnn folder listings (F00 count only).
- **Rust push.rs**: codec guard — sniffs MP4 stsd sample entry ('alac' vs 'mp4a') after reading file; refuses if actual codec does not match declared `audio_format`, before any phone write.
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
## RESEARCH (UNSURE — docs not available locally, based on rustunes pending_completion.rs only; NOT implemented)
- (1) AssetParts 4: seen on a stale manifest entry (4658566310197782243). rustunes docs/02 §12-§14 not available locally; meaning of AssetParts=4 and host action required UNKNOWN.
- (2) Phone behavior after session ends without SyncFinished: phone sends Ping every ~15 s then IdleExit at ~60 s; UNKNOWN whether uploaded files are purged later or DB rows kept.
- (3) Clean session end: rustunes/Apple host end a session via SyncFinished (only terminal per §13.2); how to end cleanly when SyncFinished never comes UNKNOWN.
## Plan for stale pending assets (NOT yet implemented — see risks)
Pending-assets.plist holds stale entries from earlier SSYNC-era pushes. Planned: (a) Finish them by re-uploading the same ALAC file (Finish pending reuses Airlock/Media/<AssetID> if size matches), (b) Decline via FileError (ErrorCode 16) for unwanted assets, (c) Anchor advances on abandonment; retry uses live anchor + identical PIDs.
## RESEARCH (UNSURE — docs not available locally; based on rustunes pending_completion.rs only; NOT implemented)
- (a) AssetParts == 4: seen on a stale manifest entry (4658566310197782243). rustunes docs/02 §12-§14 not available locally; meaning of AssetParts=4 and host action required UNKNOWN.
- (b) Phone behavior after session ends without SyncFinished: phone sends Ping every ~15 s then IdleExit at ~60 s; UNKNOWN whether uploaded files are purged later or DB rows kept. Device diagnostics show Music/Fnn folders going empty (64 bytes) and Airlock/Media disappearing hours after upload — consistent with files being purged.
- (c) Clean session end: rustunes/Apple's host end a session via SyncFinished (only terminal per §13.2); how to end cleanly when SyncFinished never comes UNKNOWN.
- (d) FileError or empty-path FileComplete for assets the host will not supply: rustunes sends FileError (ErrorCode 16, ErrorIsVisible false) for foreign assets, then FileComplete for its own asset, then waits for SyncFinished (pending_completion.rs). Whether an empty-path FileComplete exists for declined assets UNKNOWN.

## Regression path
Dev tab -> Diagnose, then Dev tab -> Push one file.
## Next
CI passed on run 49824819024 (commit 3823662). On failure: gh run watch --exit-status; gh run view --log-failed | tail -80; max 5 attempts.
files changed: Rust/selfsync-connection/src/push.rs, Rust/selfsync-connection/src/diagnose.rs, Rust/selfsync-connection/src/lib.rs, App/Models/ImportQueue.swift, App/Pairing/PairingStore.swift, App/Pairing/OnDevicePairing.swift, App/ContentView.swift, App/Views/DevView.swift, App/DiagnoseController.swift, App/LibrarySnapshotController.swift, App/Views/LibraryView.swift, App/SelfSyncConnection.h, App/Models/ImportItem.swift, App/Models/Track.swift, project.yml
commit hash: 3823662
CI run ID: 49824819024
artifact download: gh run download 49824819024 --name SelfSync-unsigned-ipa
test on device: Dev tab -> Diagnose then Dev tab -> Push one file (regression); Add tab -> Choose songs/Choose folder -> preview -> Add N songs to Music -> queue per song -> end summary added/skipped/awaiting confirmation/verified/unverified/needs finishing/failed; for awaiting-confirmation item, Dev tab -> Finish pending to resume (Finish pending REFUSES if any pending asset is no longer in manifest — 'no longer pending on phone'); picker logs "picker: requested/presented/picked N file(s)" (no duplicates); buttons disabled during queue, re-enabled after; Diagnose AFC listing shows Music/Fnn folders and Airlock/Media staged files; do not print pairing data or the Ready blob; do not claim anything works on the device.
