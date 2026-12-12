# SelfSync — current status (NOTES.md kept short)

## Current status (verified on the real iPhone, iOS 27.0.1, build 353c443)

Pairing, RSD tunnel via LocalDevVPN, AFC read/write (confined to SelfSyncTest), heartbeat kept open, and the ATC handshake all work. The phone answered `RequestingSync` (fixed 84-byte HostInfo.Grappa) with `ReadyForSync`: Media anchor "0", Book anchor "0", 83-byte Ready blob. Anchor "0" means the phone has no host adoption, so per rustunes docs/10 §11.1 it needs `init` before a push. The log callback still prints garbage; ignore it, out_log works. A read-only Diagnose button lists `iTunes_Control/iTunes` and `iTunes_Control/Sync/Media` over AFC, parses iTunesPrefs/iTunesPrefs.plist for LibraryID/persistentUserID (docs/10 §5.1-5.2), logs the persisted library identity, opens heartbeat + ATC, handshakes to ReadyForSync, and logs the Media anchor — no FinishedSyncingMetadata, no writes.

## Code fixes this session

- **Live anchor push**: `push.rs::run_push` reads the live Media anchor A from ReadyForSync (any integer accepted), sends FinishedSyncingMetadata with A+1, then re-handshakes to verify the new anchor. Refuses if anchor is not an integer or identity file is missing. Operation file: update_db_info (same persisted PIDs) + insert_track — never insert_playlist.
- **Free-space check**: moved to right after ReadyForSync, before any staging. Refuses if free space < file size + 500 MB. Never defaults to 0; uses `Option<u64>`. Connect timeouts made real (5s per dial attempt).
- **Heartbeat in push**: opened before ATC, kept open for whole session.
- **Conversion fix**: PushController.swift uses AVAssetReader + AVAssetWriter (16-bit PCM 44.1 kHz stereo in, ALAC .m4a out), logs CoreAudio errors as integer/hex/four-char, copies picked file to simple sandbox name first.
- **Identity**: LibraryID minted once (getrandom CSPRNG), persisted before any phone write, never regenerated silently.
- **Diagnose button (read-only)**: `selfsync_run_diagnose` FFI — AFC listings, iTunesPrefs parse, heartbeat + ATC handshake, no writes.
- **Finish pending action**: `selfsync_run_finish_pending` FFI resumes pending assets from `Documents/SelfSync/pending-assets.plist` — heartbeat + ATC handshake, same operation rebuild, FinishedSyncingMetadata, AFC upload + FileComplete per pending asset, SyncFinished, re-handshake. Never sends Reset, never deletes.
- **Pending-assets persistence**: `PendingAssets` struct in Rust persists to `Documents/SelfSync/pending-assets.plist` before FinishedSyncingMetadata. Paths stored relative to Documents, resolved at runtime. At app launch, `PendingAssetsStore.mergeLegacyAndSeed()` merges legacy `pending-push.plist` and seeds both device-run asset IDs (-7482138772736668768 and 4534323996403462435) pointing at the converted file.
- **Busy lock**: Rust-side `SESSION_LOCK` mutex — second FFI call refuses immediately with "another operation is running". Swift-side `SessionLock` — disables all action buttons while any operation runs.
- **CI commit verification**: CI step prints `git rev-parse HEAD` and the commit baked into the binary via `selfsync_build_id`, fails if they differ. No cached Rust target directory (clean build each run).

## Open risks

- The phone requires `init` before any push (anchor "0", no prefs pair).
- `.cig` signature requirement is OPEN (rustunes docs/02 §11.5).
- CI build runs on push via GitHub Actions.

## Push failure state after FinishedSyncingMetadata

If a push fails after `FinishedSyncingMetadata` (anchor advanced): track row may exist without audio ("ghost track"). SelfSync stops and logs, never sends Reset, never deletes. No recovery implemented — run Diagnose to inspect anchor state.

## Re-adoption plan (proposed, not implemented)

- Do NOT call run_init: refuses if identity file exists. Load saved identity, reuse same LibraryID/PIDs.
- Open ATC, handshake to ReadyForSync → anchor "0". Stage update_db_info + insert_track, signed with Ready blob (.cig), read both back.
- Send FinishedSyncingMetadata with Media anchor = "1". Verify anchor "1" via re-handshake.
- Do NOT write prefs pair first (Apple's host would adopt and empty the phone).

## Findings: Device push failure on build e654675

### 1. Manifest matching bug (FIXED)
The phone's AssetManifest listed AssetID "4534323996403462435" with `AssetParts: 5` (bits 0+1+2 = Track+Artwork+Genius), but `wait_for_manifest` required `parts == 1`, so the match failed and the push aborted with "AssetManifest does not list our AssetID".

**Fix:** Removed the `parts == 1` requirement. Match on `AssetID == our_asset_id && AssetType == "Music" && IsDownload == true` only. Log every entry compared (id, type, parts). Added unit test `manifest_matches_our_asset_id_with_parts_5` with the exact device plist.

### 2. AssetParts research (rustunes docs/02 §12.2)
`Variant.AssetParts` is a bit mask of parts the phone wants:
| Bit | Value | Part |
| 0 | 1 | Track (audio) |
| 1 | 2 | Artwork |
| 2 | 4 | Genius |
| 3 | 8 | Lyrics |

Observed values: 1, 2, 3, 4, 7, 8, 10. For an ALAC track with no artwork, the phone asked for AssetParts 5 (bits 0+2 = Track+Genius) — UNSURE why Genius bit is set on an ALAC insert with no declared artwork. Per docs/02 §14.3: "A client should accept a Genius bit on top of a track's declared parts."

When both artwork and audio are requested (AssetParts 3): "The sender stages the cover at `Airlock/Media/Artwork/<AssetID>` first, reads it back, then sends the audio and one `FileComplete` naming the audio path. That one message claims both parts." (docs/02 §9.3 artwork fields)

For artwork-only requests (AssetParts 2): cover goes to `Airlock/Media/Artwork/<exact AssetID>` with no extension, no rename; `FileComplete` uses empty `AssetPath` (docs/02 §12.3, §12.4).

### 3. Phone state after abort between AssetManifest and FileComplete (docs/02 §14)
Per docs/02 §14.3 table:
- "the client declining or abandoning after the manifest, before uploading": **the anchor still advances**. The rows the manifest named first were dropped, others stayed without a file.
- `AssetManifest` → applied; `SyncFinished` → applied.

Per docs/02 §14.4 (interrupted insert): "With no audio delivered and the connection closed, the phone removed the new item through the Store fallback. The album and artist collections created by the insert remained, with no track." A retry must use the live anchor, identical operations, same reserved PIDs. Must NOT replay the old revision or allocate new collection PIDs.

Per docs/02 §17 note 1: "Any unexpected anchor/response/message → STOP, log the full message, do nothing further." SelfSync follows this: stops and logs, never sends Reset, never deletes.

**UNSURE:** If a later session starts with the same library, does the phone list that pending asset in the AssetManifest again so FileComplete can finish it? Not answered by docs.

### 4. _FreeSize bug (FIXED)
The device's AssetMetrics (session 2) had `_FreeSize = 5515689984` directly under `Params`, but the parser only looked at `Params.Media.Music._FreeSize`. **Fix:** Check both `Params._FreeSize` (direct) and `Params.Media.Music._FreeSize` (nested fallback). Also fixed unit label: `small_file_limit / (1024 * 1024)` now shown as MB instead of raw bytes labeled as MB.

**Never default free space to 0.** Uses `Option<u64>`. If `_FreeSize` was not seen: log "free space unknown"; allow push only if file < 50 MB, otherwise refuse with "free space unknown" message.

### 5. Pending push persistence (IMPLEMENTED)
Added `PendingPush` struct persisted to `Documents/SelfSync/pending-push.plist` BEFORE `FinishedSyncingMetadata`. Contains track PID, asset ID, file path, title, artist, album, duration_ms, audio_format, file_extension. Deleted after `SyncFinished` succeeds. NOT deleted on abort — the converted file is kept until SyncFinished so a resume is possible. Unit test `pending_push_plist_round_trip` added. Resume logic NOT implemented (per project rules).

## Finish pending action (IMPLEMENTED)

`run_finish_pending` resumes pending assets from `Documents/SelfSync/pending-assets.plist`:

- **Heartbeat before ATC**: opened before ATC, kept open for whole session (docs/02 §16 item 13)
- **Live anchor A**: read from `ReadyForSync`, any integer accepted
- **Same operation**: rebuilds `update_db_info` + `insert_track` with same db/container PIDs, same track PID, same metadata (docs/02 §14.4: never allocate new PIDs on retry)
- **Sign with Ready blob**: signs the serialised operation bytes exactly as written (docs/02 §11.4)
- **FinishedSyncingMetadata**: sends with A+1
- **AssetManifest**: reads and processes ALL matching entries — for each pending asset whose AssetID appears: AFC upload to `Airlock/Media/<AssetID>.<ext>`, verify size/hash, rename to bare AssetID, `FileComplete`. Accepts any `AssetParts` value (parts 5 and 1 both accepted — Genius bit is accepted on top of declared parts per docs/02 §14.3). Entries not in pending-assets.plist: logged as "stale pending asset, left alone"
- **SyncFinished**: waits for terminal message
- **Re-handshake**: opens new ATC, reads new Media anchor, logs it
- **Error handling**: any unexpected message → STOP, log full message, write nothing more, never send Reset, never delete, never retry blindly
- **Before sending anything**: logs ids loaded, converted file size, live anchor, track PID per asset

## Manifest match failure — root cause (device run e654675)

**Phone's manifest (real device log):**
- Media[0]: AssetID "-7482138772736668768", AssetType "Music", IsDownload true, Variant {AssetParts: 5}
- Media[1]: AssetID "4534323996403462435", AssetType "Music", IsDownload true, Variant {AssetParts: 1}

**Our AssetID:** `-7482138772736668768` (Media[0])

**The bug:** `wait_for_manifest` in build e654675 required `parts == 1`:

```rust
if asset_id == our_asset_id_str
    && asset_type == "Music"
    && is_download
    && parts == 1   // <-- THIS WAS THE BUG
```

Since the phone sent AssetParts 5 (bits 0+2 = Track+Genius), `parts == 1` was false, so our AssetID never matched. The push aborted with "AssetManifest does not list our AssetID" even though our AssetID was the FIRST entry in the manifest.

**Fix (build 3aae179+):** Removed `&& parts == 1`. Match on `AssetID == our_asset_id && AssetType == "Music" && IsDownload == true` only. Any parts value is accepted.

**Proof — diff of matching function:**
- **e654675 (before fix):** `wait_for_manifest` had `&& parts == 1` → false negative on AssetParts 5
- **3aae179 (fix):** removed `parts == 1`, added per-entry logging with id_equal/type_music/is_download fields
- **d30f527 (current):** same matching logic, plus `run_manifest_self_test` runs the REAL function on embedded manifests before any phone interaction

## Pending push retry plan (proposed, not implemented — docs/02 §14.3-14.4)

**Plan for finishing pending assets after an abort between AssetManifest and FileComplete:**

1. **Detect pending push**: On next push, check `Documents/SelfSync/pending-push.plist`. If present, a previous push aborted after `FinishedSyncingMetadata` but before `SyncFinished`.

2. **Reuse the SAME track PID**: The pending push stores `track_pid` (= AssetID as signed decimal string). A retry MUST use the same track PID, album PID, artist PID — do NOT allocate new ones (docs/02 §14.4: "A retry must not replay the old revision, must not allocate new collection PIDs, and must reconcile the exact owned collections").

3. **Reuse the same operations**: Build the same operation file (`update_db_info` + `insert_track`) with the same PIDs from the pending push file. Same `title`, `artist`, `album`, `duration_ms`, `audio_format`, `file_extension`.

4. **Reuse the same anchor**: Read the live anchor A from `ReadyForSync`. Send `FinishedSyncingMetadata` with A+1 (same as before). The phone commits the anchor of the message (docs/02 §14.5: "the import session begins with no file to read, and its commit stores the anchor of the message").

5. **Handle stale assets in manifest**: If the AssetManifest lists a stale asset (e.g., "4534323996403462435" from a previous aborted push) alongside our asset, treat it as "stale pending asset, left alone" — do not upload anything for it, do not send FileComplete for it. Only upload and send FileComplete for our own asset.

6. **Upload converted file**: Use the converted ALAC file path stored in `pending-push.plist` (`file_path`). Upload to `Airlock/Media/<AssetID>.<ext>`, read back, rename to bare AssetID, send `FileComplete` with the permanent path.

7. **Wait for SyncFinished**: Then delete `pending-push.plist`.

8. **Anchor must match**: If the live anchor from `ReadyForSync` doesn't match what the pending push expects (i.e., the phone's anchor has moved past what we sent), abort — do not replay stale operations against a new anchor.

**UNSURE:** If a later session starts with the same library, does the phone list that pending stale asset in the AssetManifest again so FileComplete can finish it? Not answered by docs/02 §14.
