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

## This session: permanent path per track (feature/fix-permanent-path)
ROOT CAUSE (device log): the second push fails at "permanent path already exists: iTunes_Control/Music/F00/SSYNC.m4a — aborting to avoid clobbering". run_push and run_finish_pending used a hardcoded permanent path, so only one song could ever be imported. This is a core bug, not a file-size issue. For this task only, push.rs edited — limited to how the permanent path is chosen. No message-order, signing, handshake, tunnel, manifest-matching, metadata-content, or "never clobber" changes. Never deletes or overwrites anything on the phone.

Naming rules from rustunes docs/02 §12.3-12.4 marked UNSURE (docs not available locally; based on observed iPhone layout: F00..F49 folders, 4-char random names from consonant+digit alphabet).

Fixes (Rust/push.rs only; 217 insertions, 52 deletions):
- Add `asset_path` field to PendingAsset (plist key AssetPath), round-trips through pending-assets.plist; empty for pre-existing entries.
- New `pick_permanent_path()`: folder F00..F49 + random 4-char name (consonants + digits), AFC path_exists collision check, up to 20 tries, aborts without clobbering. Logs chosen path. Uses getrandom (CSPRNG).
- run_push: picks permanent path before persisting pending-assets.plist (before FinishedSyncingMetadata), stores it, re-uses in FileComplete with final path_exists safety-net.
- run_finish_pending: reuses stored asset_path; for old entries without one (e.g. stuck SSYNC-era asset), picks fresh unique path. Skips AFC re-upload when Airlock/Media/<AssetID> already present with matching size.
- Tests: two picks differ, taken candidates skipped, chosen path logged.

Rust diff stat: push.rs 217 insertions, 52 deletions. No other Rust files changed.

files changed: Rust/selfsync-connection/src/push.rs
commit hash: 7b931b5 (code), 3123fd8 (NOTES.md on feature/add-multi-import-fixes)
CI run ID: 49395078427 (passed on attempt 2 — attempt 1 failed on runner capacity, not code)
artifact download: gh run download 49395078427 --name SelfSync-unsigned-ipa
test on device: Dev tab -> Diagnose then Dev tab -> Push one file (regression); Add tab -> Choose songs/Choose folder -> preview -> Add N songs to Music -> queue per song -> end summary added/skipped/needs finishing/failed; picker logs "picker: requested/presented/picked N file(s)" (no duplicates); buttons disabled during queue, re-enabled after; pending-assets.plist IDs logged (ids only); Diagnose from Library status card; for needs-finishing asset, Dev tab -> Finish pending to resume
