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

## This session: UX shell (feature/ux-shell)

- **TabView**: Library, Add, Playlists ("Coming soon"), Settings. Hidden Dev tab unlocked by tapping build version 7x in Settings (@AppStorage `showDevTab`); Settings switch hides it again.
- **Dev tab** (`App/Views/DevView.swift`): all current buttons (Pair, Run test, Init, Push one file, Diagnose, Finish pending) + new Share log (ShareLink .txt). Same SessionLock. Unchanged protocol behavior.
- **Library** (`App/Views/LibraryView.swift`): status card (paired, Wi-Fi vs cellular via NWPathMonitor, LocalDevVPN via getifaddrs utun 10.7.0.x), "Check connection" runs Diagnose, friendly failure lines, details behind toggle. Codable JSON store at Documents/SelfSync/library.json. Searchable list, swipe removes from list only, empty state, needs-finishing entries from pending-assets.plist with Finish button.
- **Add flow** (`App/Views/AddView.swift`): audio picker -> preview -> Add to Music -> progress stepper (derived from log milestones) -> success/failure with haptics.
- **Settings** (`App/Views/SettingsView.swift`): connection checklist, build id, storage used (Converted/Imports), clear temp files (excludes pending-assets.plist refs).
- **Rust FFI** (additive only): new `selfsync_run_push_v2` in `src/lib.rs` + `SelfSyncConnection.h` returns JSON `{track_pid, album_pid, artist_pid, asset_id, anchor_before, anchor_after, status}` via new `out_result_json` out-param. Existing `selfsync_run_push` unchanged.
- **CI**: build.yml now triggers on `feature/**` as well as `master`.
files changed: Rust/src/lib.rs, App/SelfSyncConnection.h, App/SelfSyncApp.swift, App/PushController.swift, App/Views/{AppTabView,DevView,LibraryView,AddView,SettingsView,DocumentPicker}.swift, App/Models/{Track,LibraryStore,ConnectionMonitor}.swift, .github/workflows/build.yml, NOTES.md
commit hash: 36ed788 | CI run ID: 49172643560 | artifact download: gh run download 49172643560 --name SelfSync-unsigned-ipa | test: Add tab DocumentPicker (UIViewControllerRepresentable wrapping UIDocumentPickerViewController, same as Dev tab) selects MP3/m4a/wav/aiff files; Dev tab Push one file uses same DocumentPicker; picker logs: requested/presented/picked/cancelled/copy failed; Add flow end-to-end; Diagnose from Library status card; Settings dev-tab toggle; clear temp files
