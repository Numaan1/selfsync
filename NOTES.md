# SelfSync — current status (NOTES.md kept short)

## Current status (verified on the real iPhone, iOS 27.0.1, build e9e74d5)

Pairing, RSD tunnel via LocalDevVPN, AFC read/write (confined to SelfSyncTest), heartbeat kept open, and the ATC handshake all work. The phone answered `RequestingSync` with `ReadyForSync`: Media anchor "0", Book anchor "0". Anchor "0" means the phone has no host adoption, so it needs `init` before a push. The log callback still prints garbage; ignore it, out_log works. A read-only Diagnose button lists AFC directories, parses iTunesPrefs for LibraryID/persistentUserID, opens heartbeat + ATC, handshakes to ReadyForSync, logs the Media anchor — no writes.

## Code fixes this session

- **Live anchor push**: `run_push` reads the live Media anchor A from ReadyForSync (any integer accepted), sends FinishedSyncingMetadata with A+1, re-handshakes to verify. Refuses if anchor is not an integer or identity file is missing. Operation file: update_db_info + insert_track — never insert_playlist.
- **Free-space check**: right after ReadyForSync, before staging. Refuses if free space < file size + 500 MB. Never defaults to 0; uses `Option<u64>`.
- **Heartbeat in push**: opened before ATC, kept open for the whole session.
- **PushController.swift**: AVAssetReader + AVAssetWriter (16-bit PCM 44.1 kHz stereo in, ALAC .m4a out), CoreAudio errors logged as integer/hex/four-char, copied to simple sandbox name first.
- **Identity**: LibraryID minted once (getrandom CSPRNG), persisted before any phone write, never regenerated silently.
- **Diagnose button (read-only)**: AFC listings, iTunesPrefs parse, heartbeat + ATC handshake, no writes.
- **Finish pending action**: `run_finish_pending` FFI resumes pending assets from `Documents/SelfSync/pending-assets.plist` — heartbeat + ATC handshake, same operation rebuild, FinishedSyncingMetadata, AFC upload + FileComplete per pending asset, SyncFinished, re-handshake. Never sends Reset, never deletes.
- **Pending-assets persistence**: `PendingAssets` struct persists to `Documents/SelfSync/pending-assets.plist` before FinishedSyncingMetadata. Paths relative to Documents. Never sends Reset, never deletes on abort.
- **Busy lock**: Rust `SESSION_LOCK` mutex + Swift `SessionLock` disable buttons while an operation runs.
- **CI commit verification**: CI prints `git rev-parse HEAD` and the commit baked via `selfsync_build_id`, fails if they differ. Clean build each run (no cached target dir).

## Open risks

- The phone requires `init` before any push (anchor "0", no prefs pair).
- `.cig` signature requirement is OPEN (rustunes docs/02 §11.5).
- CI build runs on push via GitHub Actions.

## Push failure state after FinishedSyncingMetadata

If a push fails after `FinishedSyncingMetadata` (anchor advanced): track row may exist without audio ("ghost track"). SelfSync stops and logs, never sends Reset, never deletes. No recovery — run Diagnose to inspect anchor state.

## Manifest bug — REAL root cause (device build e9e74d5)

The phone's AssetManifest nests Media under `Params.AssetManifest.Media` (device log: `Params.AssetManifest.Media = [...]`), but `wait_for_manifest` in push.rs navigated `params.get("Media")` directly, which is `None`. So `found` was always false, the push aborted with "AssetManifest does not list our AssetID — uploading nothing", and NO per-entry log lines were emitted — exactly matching device evidence.

The startup self-test passed because it calls `match_entry`/`manifest_entry_matches` directly with the media array, bypassing the broken `Params.Media` navigation.

## Fix (this session)

- `manifest_entry_matches` is now the ONE manifest-matching function (push, finish_pending, and the self-test all use it). Match: AssetID signed-decimal string == our id's signed-decimal string (also accepts integer-typed AssetID), AssetType == "Music", IsDownload == true. AssetParts is ignored entirely. Every entry is logged; non-matching entries logged as "stale pending asset, left alone".
- `wait_for_manifest` now reads `Params.AssetManifest.Media` (the real nesting), logs `our_asset_id_str` in quotes, logs one line per entry in quotes, then the decision and reason on rejection.
- `run_finish_pending` refactored to call the shared `manifest_entry_matches` (its inline duplicate removed).
- Unit tests: mock ATC stream feeds the exact device plist (single entry id "-608800440774963672", parts 5, our id i64 -608800440774963672) through `wait_for_manifest` and asserts it proceeds to AFC upload; second test with a two-entry manifest and a positive id.
- CI: new step fails the build if any `AssetParts` equality check exists in the matching code.

## Re-adoption plan (proposed, not implemented)

- Reuse saved identity (LibraryID/PIDs), open ATC, handshake to ReadyForSync (anchor "0"), stage update_db_info + insert_track signed with Ready blob, send FinishedSyncingMetadata with Media anchor "1", verify anchor "1" via re-handshake. Do NOT write prefs pair first.

## This session: fix push regression (feature/fix-push-regression)

Regression on device: both Add tab and Dev tab "Push one file" failed with the
same m4a that worked since build 9196c70 (run 49141375799).

Root cause: feature/ux-shell switched both tabs to a shared `DocumentPicker`
(UIViewControllerRepresentable wrapping UIDocumentPickerViewController with
`asCopy: false`, broadened content types, security-scoped sandbox copy) instead
of the original picker config that worked on device.

Fix: restored exact 9196c70 behavior.
- Dev tab: `pushController.presentAndPush()` → `UIDocumentPickerViewController(
  forOpeningContentTypes: [UTType.audio], asCopy: true)` + `PickerCoordinator`
  (unchanged from 9196c70). Added log `picker: Dev path = original` at start.
- Add tab: `.fileImporter(isPresented: $showingDocumentPicker,
  allowedContentTypes: [UTType.audio], allowsMultipleSelection: false)` (same
  asCopy, same allowed types, no .folder). `handlePickedFiles` reads the
  picker's sandbox copy directly (no security-scoped copy step).
- All `picker:` log lines kept (requested, presented, picked, cancelled).
- SessionLock: `runPush`/`runPushV2` already release via `defer` on success,
  failure, busy, no-pairing; restored flows add no new lock paths.
- Added `Tests/SessionLockTests.swift` (outside app target) verifying lock free
  after acquire/release, rejection while held, and repeated cycles.

Rust untouched; no FFI or protocol changes.

files changed: App/Views/AddView.swift, App/Views/DevView.swift, Tests/SessionLockTests.swift
commit hash: 88b2e1a | CI run ID: 49186392643 | artifact download: gh run download 49186392643 --name SelfSync-unsigned-ipa | test: Dev tab -> Push one file with known-good m4a (should push to completion); Add tab -> pick same m4a -> preview -> Add to Music (should push to completion); verify picker logs show "picker: Dev path = original" and "picker: picked ..."; verify buttons disabled during push and re-enabled after; Diagnose from Library status card
