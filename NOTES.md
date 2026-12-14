# SelfSync — current status (NOTES.md kept short)

## Current status (verified on the real iPhone, iOS 27.0.1, build e9e74d5)

Pairing, RSD tunnel via LocalDevVPN, AFC read/write (confined to SelfSyncTest), heartbeat kept open, ATC handshake works. Phone answered `RequestingSync` with `ReadyForSync`: Media anchor "0", Book anchor "0" (needs `init` before push). Log callback prints garbage; ignore it, out_log works. Read-only Diagnose lists AFC dirs, parses iTunesPrefs, handshakes to ReadyForSync, logs Media anchor — no writes.

## Code fixes this session

- **Live anchor push**: `run_push` reads live Media anchor A from ReadyForSync, sends FinishedSyncingMetadata with A+1, re-handshakes to verify. Refuses if anchor not integer or identity missing. Operation: update_db_info + insert_track — never insert_playlist.
- **Free-space check**: after ReadyForSync, before staging. Refuses if free < file size + 500 MB. Never defaults to 0; `Option<u64>`.
- **Heartbeat in push**: opened before ATC, kept open whole session.
- **PushController.swift**: AVAssetReader + AVAssetWriter (16-bit PCM 44.1 kHz stereo in, ALAC .m4a out), CoreAudio errors as int/hex/four-char, sandbox copy first.
- **Identity**: LibraryID minted once (getrandom CSPRNG), persisted before any phone write, never regenerated silently.
- **Diagnose (read-only)**: AFC listings, iTunesPrefs parse, heartbeat + ATC handshake, no writes.
- **Finish pending**: resumes pending assets from pending-assets.plist, same op rebuild, FinishedSyncingMetadata, AFC upload + FileComplete per asset, SyncFinished, re-handshake. Never Reset, never deletes.
- **Pending-assets persistence**: persists before FinishedSyncingMetadata, paths relative to Documents. Never Reset, never deletes on abort.
- **Busy lock**: Rust SESSION_LOCK mutex + Swift SessionLock disable buttons during operation.
- **CI commit verification**: prints `git rev-parse HEAD` vs `selfsync_build_id`, fails if differ. Clean build each run.

## Open risks

- Phone requires `init` before any push (anchor "0").
- `.cig` signature requirement OPEN (rustunes docs/02 §11.5).
- CI on push via GitHub Actions.

## Push failure state after FinishedSyncingMetadata

Push fails after FinishedSyncingMetadata (anchor advanced): track row may exist without audio ("ghost track"). SelfSync stops and logs, never Reset, never deletes. No recovery — run Diagnose.

## Manifest bug — root cause (fixed)

`manifest_entry_matches` is the ONE manifest-matching function. Match: AssetID signed-decimal string == our id, AssetType == "Music", IsDownload == true. AssetParts ignored. `wait_for_manifest` reads `Params.AssetManifest.Media`.

## This session: Add tab multi-file/folder import queue (feature/add-multi-import)

From feature/fix-push-regression HEAD (2776c44). Rust untouched; no FFI/protocol changes; `selfsync_run_push_v2` as-is.

- **App/AudioPicker.swift** (new): UIKit helper from Dev path. `presentFiles(multiple:onPick:)` — `[UTType.audio]`, asCopy: true, multi-select. `presentFolder(onPick:)` — `[UTType.folder]`, asCopy: false, security-scoped recursive enum of mp3/m4a/aac/wav/aif/aiff/caf/flac/alac, sanitized unique copies to Documents/SelfSync/Imports (log every 25 files; refuse > 10 GB or free < size + 500 MB). Presents from topmost VC, delegate retained statically, main-actor callbacks. Logs: picker: requested / presented / picked N file(s) / cancelled / copy failed <error>.
- **App/Views/AddView.swift** (rewritten): no .fileImporter. "Choose songs" (multi) + "Choose folder". Picked-item list (title/artist/duration/format/size via AVFoundation) with swipe-to-remove, total count, est. ALAC size vs free space, "Add N songs to Music" button.
- **App/Models/ImportItem.swift** (new): item model + ImportStatus (queued, converting, uploading, done, failed, needsFinishing).
- **App/Models/ImportQueue.swift** (new): sequential selfsync_run_push_v2 sessions, SessionLock held whole queue, Cancel after current song, "Connection lost, retry" pause, needs-finishing on post-metadata failure, duplicate skip ("skipped duplicate"), library.json write with PIDs on success, temp cleanup.
- Dev tab picker untouched.

## Regression path

Dev tab -> Diagnose, then Dev tab -> Push one file.

## Next

Push branch to trigger CI. Failure: gh run watch --exit-status; gh run view --log-failed | tail -80; max 5 attempts.

files changed: App/AudioPicker.swift, App/Models/ImportItem.swift, App/Models/ImportQueue.swift, App/Views/AddView.swift
commit hash: 5fd0ad457bc773d2a33cb87f19008e6361d3d2d5
CI run ID: pending — push to trigger CI
artifact download: gh run watch --exit-status && gh run download <run-id> --name SelfSync-unsigned-ipa
test on device: Dev tab -> Diagnose then Dev tab -> Push one file (regression); Add tab -> Choose songs/Choose folder -> preview -> Add N songs to Music -> queue per song -> end summary added/skipped/failed; picker logs "picker: requested/presented/picked N file(s)"; buttons disabled during queue, re-enabled after; Diagnose from Library status card
