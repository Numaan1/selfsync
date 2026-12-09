# SelfSync — current status (NOTES.md kept short)

## Current status (verified on the real iPhone, iOS 27.0.1, build 353c443)

Pairing, RSD tunnel via LocalDevVPN, AFC read/write (confined to SelfSyncTest), heartbeat kept open, and the ATC handshake all work. The phone answered `RequestingSync` (fixed 84-byte HostInfo.Grappa) with `ReadyForSync`: Media anchor "0", Book anchor "0", 83-byte Ready blob. Anchor "0" means the phone has no host adoption, so per rustunes docs/10 §11.1 it needs `init` before a push. The log callback still prints garbage; ignore it, out_log works.

## Open risks

- The phone requires `init` before any push (anchor "0", no prefs pair). Sending a push now would fail at the missing prefs.
- `.cig` signature requirement is OPEN (rustunes docs/02 §11.5): only signed files were ever sent; do not assume unsigned is accepted.
- Whether `com.apple.atc.shim.remote` carries the same ATC messages as bare `com.apple.atc` is unverified on this phone (already working in the verified session above).
- CI build (macOS/xcodebuild) not run locally; runs on push via GitHub Actions.

## Next step (this session, then stop)

Add (1) an Init action and (2) a Push-one-MP3 action, then stop. The owner accepts that the one song in their library may be lost, but nothing else on the phone may be touched. Never send a Reset, never delete anything.

## Task 1 — Research (rustunes docs, quoted lines, file and section numbers)

### (a) Init — exact ordered message sequence

Per rustunes docs/10 §11.1, a phone no computer has synced needs `init` first: "every command stops at the missing prefs, before it sends anything, and names rustunes init."

1. Open `com.apple.atc.shim.remote` over the RSD tunnel; heartbeat kept open.
2. Read startup messages (Capabilities, InstalledAssets, AssetMetrics, SyncAllowed); answer Ping with Pong. Wait for `ReadyForSync` — phone reports Media anchor "0" (docs/02 §7.3: "A phone that no computer has synced therefore answers Media: '0'").
3. Over AFC, create `iTunes_Control`, `iTunes_Control/iTunes`, `iTunes_Control/Sync` and `Sync/Media` (the phone never creates `Sync/Media` — docs/02 §8.2: "A phone that no computer has synced has neither"; docs/10 §10.5: "The staging folder is the host's job").
4. Mint a LibraryID (16 uppercase hex digits), a database PID and a library-playlist PID; keep them stable forever (docs/10 §11.2 item 2).
5. Stage `iTunes_Control/Sync/Media/Sync_00000000.plist` with:
   - `operation: update_db_info`, `pid: <db PID>`, `db_info: {primary_container_pid: <library-playlist PID>}` (docs/02 §8.4)
   - `operation: insert_playlist`, hidden, empty, library playlist (docs/10 §8.2 capture; docs/10 §11.1)
6. Sign the serialised operation bytes → `.cig` sidecar (21 bytes) from this session's Ready blob via the ported signer (docs/02 §11.4).
7. Write plist first, then sidecar; read both back (docs/02 §8.2 write order; docs/02 notes for implementers item 6).
8. Send `FinishedSyncingMetadata` (Session 2): `SyncTypes {Media: 1, Book: 0, Keybag: 1}`, `DataclassAnchors {Media: "1", VoiceMemo: "1"}` (anchor advances 0 → 1; docs/02 §12.1; docs/10 §10 item 7).
9. Phone applies; Media anchor becomes "1" (docs/10 §10: "The anchor of FinishedSyncingMetadata becomes the phone's anchor").

### (b) Push one MP3 — exact ordered message sequence

1. Re-handshake until `ReadyForSync`; read the live Media anchor A. Stop on any anchor mismatch with the expected value — never fall back to Reset (docs/02 notes item 4; docs/02 §6.3: "A Linux client must stop on an anchor mismatch instead of sending Reset").
2. UIDocumentPicker picks one MP3 → copy into the app sandbox first.
3. Swift AVFoundation reads title/artist/album/duration; pass to Rust.
4. Allocate new track PID, album_pid, artist_pid (random 64-bit; check collisions against everything read from the phone — docs/02 notes item 9).
5. AFC upload to `Airlock/Media/<AssetID>.mp3`; close; verify size/hash; rename to `Airlock/Media/<AssetID>` (docs/02 §12.3 native sequence: upload → close/verify → rename → FileComplete).
6. Build operation plist (`Sync_00000000.plist`):
   - `update_db_info` first with the phone's existing db PID and primary_container_pid (docs/02 notes item 7; §8.4)
   - one `insert_track`: `pid`, `item:{title, artist, album, genre, album_artist, composer, copyright, album_pid, artist_pid, track_number, track_count, disc_number, total_time_ms, is_song, remember_bookmark, content_rating, year, sort_name, sort_artist, sort_album, sort_album_artist, sort_composer, comment, date_created, date_modified, artwork_checksum, artwork_cache_id}`, `item_stats:{date_played, date_skipped, play_count_user, skip_count_user, play_count_recent, skip_count_recent, has_been_played}`, `avformat_info:{audio_format, sample_rate, bit_rate, duration, gapless_encoding_delay, gapless_encoding_drain, gapless_heuristic_info, gapless_last_frame_resynch, volume_normalization_energy, analysis_inhibit_flags}`, `location:{kind}` (docs/02 §9.3 full field list).
7. Sign the serialised bytes exactly as written → `.cig` sidecar from this session's fresh Ready blob (docs/02 §11.4; sidecar tied to the session, never reuse a blob).
8. Write plist then sidecar to `iTunes_Control/Sync/Media/Sync_00000000.plist` + `.cig`; read both back before `FinishedSyncingMetadata` (docs/02 §8.2; notes item 6).
9. Send `FinishedSyncingMetadata` (Session 2): `SyncTypes {Media: 1}`, `DataclassAnchors {Media: "A+1", VoiceMemo: "1"}` (docs/02 §12.1; never send it without a staged, verified file — docs/02 §14.5).
10. Wait for `AssetManifest`: entries `{Media: [{AssetType: Music, IsDownload: true, AssetID: "<signed decimal PID>", Variant: {AssetParts: 1}}]}` (docs/02 §12.2; AssetID is the track PID as bare signed decimal string).
11. Send `FileComplete` (Session 2): `{AssetID: "<PID>", Dataclass: Media, AssetPath: iTunes_Control/Music/Fnn/<name>.mp3}` (docs/02 §12.4; phone creates missing `Music/Fnn` folders on the move — §12.3).
12. Wait for `SyncFinished` (the only terminal; docs/02 §13.2). Then verify the permanent file by readback (docs/02 notes item 12).

### AFC root mapping

The AFC shim (`com.apple.afc.shim.remote`) exposes the AFC root, which contains `iTunes_Control`, `Airlock`, `Music/Downloads` etc. Staging writes to `iTunes_Control/Sync/Media/`; audio stages to `Airlock/Media/<AssetID>.<ext>` then renames to `Airlock/Media/<AssetID>`; the phone moves it to `iTunes_Control/Music/Fnn/<name>.mp3`. The phone creates missing `iTunes_Control/Music` and `Fnn` folders during the move (docs/02 §12.3). So yes, the AFC root exposes `iTunes_Control`.

### Unclear / UNSURE

- docs/02 §11.5: whether the phone requires the `.cig` at all (missing/wrong sidecar behaviour never tested). Do not assume unsigned is accepted.
- MP3 `avformat_info` values (duration sample-count rule is INFERRED from docs/02 §9.3 / chapter 6; not receiver-observed for MP3).
- Whether `init` is accepted on this exact phone state (anchor "0", no prefs pair, iOS 27.0.1 build 353c443) — verified handshake shows anchor "0" but `init` itself has not run on this phone.
- Whether `com.apple.atc.shim.remote` carries identical ATC messages to bare `com.apple.atc` (risk carried from M4a; the verified session used the shim).
