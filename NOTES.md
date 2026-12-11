# SelfSync — current status (NOTES.md kept short)

## Current status (verified on the real iPhone, iOS 27.0.1, build 353c443)

Pairing, RSD tunnel via LocalDevVPN, AFC read/write (confined to SelfSyncTest), heartbeat kept open, and the ATC handshake all work. The phone answered `RequestingSync` (fixed 84-byte HostInfo.Grappa) with `ReadyForSync`: Media anchor "0", Book anchor "0", 83-byte Ready blob. Anchor "0" means the phone has no host adoption, so per rustunes docs/10 §11.1 it needs `init` before a push. The log callback still prints garbage; ignore it, out_log works. A read-only Diagnose button lists `iTunes_Control/iTunes` and `iTunes_Control/Sync/Media` over AFC, parses iTunesPrefs/iTunesPrefs.plist for LibraryID/persistentUserID (docs/10 §5.1-5.2), logs the persisted library identity, opens heartbeat + ATC, handshakes to ReadyForSync, and logs the Media anchor — no FinishedSyncingMetadata, no writes.

## Code fixes this session

- **One identity per run**: `init.rs` now mints the LibraryID once (getrandom CSPRNG), persists it to `Documents/SelfSync/library-identity.plist` before any phone write, and reuses the same LibraryID in `send_init_requesting_sync` and `verify_anchor_after_init` — no inline minting. Fixes the bug where three different LibraryIDs appeared (first RequestingSync, persisted file, verify RequestingSync).
- **CSPRNG for LibraryID and PIDs**: replaced SystemTime + xorshift with `getrandom` (0.2.17) in `init.rs::mint_identity()` and `push.rs::next_pid()`. Unit tests assert two mints differ.
- **Heartbeat in push**: `push.rs::run_push` now opens `com.apple.mobile.heartbeat.shim.remote` before ATC and keeps it open for the whole session (docs/02 §16 item 13).
- **Diagnose button (read-only)**: new `selfsync_run_diagnose` FFI entry point. Over AFC, lists `iTunes_Control/iTunes` and `iTunes_Control/Sync/Media` with names and sizes; parses `iTunesPrefs`/`iTunesPrefs.plist` (docs/10 §5.1-5.2, offsets 0x0c/0x14, XOR for LibraryID); logs our `library-identity.plist` contents; opens heartbeat, opens ATC, handshakes to ReadyForSync, logs Media anchor. No `FinishedSyncingMetadata`, no writes.
- **Broader file support**: `push.rs` accepts ALAC, AAC, MP3, WAV, AIFF, FLAC extensions; `FormatClass` enum classifies ALAC-direct / needs-conversion / unsupported; `detect_format()` no longer MP3-only. Swift PushController reads metadata from original file (AVFoundation), converts non-ALAC to ALAC 16-bit stereo 44.1 kHz in app sandbox (AVAudioFile + AVAudioConverter), verifies output with codec inspector, deletes temp file. Document picker accepts `public.audio` (not just .m4a); refuses DRM-protected files (AVAsset isProtected). Before push, compares output size with AssetMetrics `_FreeSize` (free space), refuses if < 500 MB remains. Progress shown in UI.

## Open risks

- The phone requires `init` before any push (anchor "0", no prefs pair). Sending a push now would fail at the missing prefs.
- `.cig` signature requirement is OPEN (rustunes docs/02 §11.5): only signed files were ever sent; do not assume unsigned is accepted.
- Whether `com.apple.atc.shim.remote` carries the same ATC messages as bare `com.apple.atc` is unverified on this phone (already working in the verified session above).
- CI build (macOS/xcodebuild) not run locally; runs on push via GitHub Actions.

## Push failure state after FinishedSyncingMetadata

If a push fails **after** `FinishedSyncingMetadata` has been sent (Media anchor advanced 1 → 2):

- The phone has accepted the operation plist (update_db_info + insert_track) and advanced the Media anchor.
- A track row exists in the phone's library database (PID = allocated track_pid), but the audio file may not have been copied to `Airlock/Media` or moved to its permanent `iTunes_Control/Music/Fnn/SSYNC.<ext>` path if the failure occurred before `FileComplete`/`SyncFinished`.
- Result: a "ghost" track entry in the library with no playable audio — orphaned by the push.

What rustunes does about it (quoted from docs):

> docs/02 §17 notes item 1: "Any unexpected anchor/response/message → STOP, log the full message, do nothing further."
>
> docs/02 §6.3: "Stop on anchor mismatch instead of sending Reset."

SelfSync follows this: on any failure after `FinishedSyncingMetadata`, it stops and logs the full message. It never sends `Reset` and never deletes anything. No recovery is implemented — the user must run `Diagnose` to inspect the anchor state and decide whether to re-init.


## Task 1 — Research: audio formats (rustunes docs/02 chapter 06)

From docs/06 §4 summary table and §5:

| Format/container | audio_format | location.kind | extension | device codec | Status |
| ALAC in M4A | 601 | "Apple Lossless audio file" (kind 26) | "M4A "/.m4a | 'alac' | CONFIRMED (1000s of inserts) |
| AAC-LC in M4A | 502 | "AAC audio file" (kind 12) | "M4A "/.m4a | 'aac ' | CONFIRMED; sent and played |
| HE-AAC | 508 | "AAC audio file" | .m4a | 'haac' | CONFIRMED |
| HE-AAC v2 | 509 | "AAC audio file" | .m4a | 'haac' | CONFIRMED |
| xHE-AAC in M4A | 1001 ('usac') | "AAC audio file" | .m4a | 'usac' | CONFIRMED |
| MP3, MPEG-1 Layer III | 301 | "MPEG audio file" (kind 42) | "MP3 "/.mp3 | 'mp3 ' | CONFIRMED (traffic + phone) |
| MP3, MPEG-2 Layer III | 302 | "MPEG audio file" | .mp3 | 'mp3 ' | CONFIRMED |
| MP3, MPEG-2.5 Layer III | 303 | "MPEG audio file" | .mp3 | 'mp3 ' | CONFIRMED (code) |
| WAV (integer PCM) | 701 ('lpcm') | "WAV audio file" (kind 45) | "WAV "/.wav | 'wave' | CONFIRMED |
| AIFF, AIFF-C | 701 | "AIFF audio file" (kind 44) | "AIF "/.aif | 'aiff' | CONFIRMED |
| FLAC | 602 | kind id 0 (unknown) | "FLAC"/.flac | 'flac' | CONFIRMED |
| MPEG Layer I/II | 101-103, 201-203 | n/a | → .mp3 | refused (only 301-303 accepted) | CONFIRMED (code) |

Transcoding decisions (docs/06 §9):
- M4A/M4B/M4P/MP3/FLAC with convert preference on: transcode to AAC (502, .m4a) if bit rate over threshold
- WAV: transcode if bit rate over threshold; AIFF: always transcode to AAC
- Extension must match codec (.mp3 at .m4a-only path refused)

Key observations:
- `bit_rate`: ALAC = PCM rate (rate×bits×channels/1000); MP3 = header or Xing/VBRI average
- `duration` = valid sample count after delay/drain; `total_time_ms` = floor(samples×1000/rate)
- `channels` present for MP3, omitted for ALAC; `analysis_inhibit_flags` present on ALAC (2), omitted for MP3
- Gapless group emitted when heuristic bit 0 set: delay, drain, heuristic_info, last_frame_resynch

## Task 3 — Research answers (rustunes docs, quoted lines)

### (a) Which LibraryID goes into HostInfo for a push on a phone in our state?

Per rustunes docs/10 §5.1-5.2, `iTunesPrefs` is a 1,232-byte packed LE structure. Offset `0x0c` holds the home music library persistent ID (8 bytes LE), offset `0x14` holds `persistentUserID` (8 bytes LE). Per docs/10 §7.2: "Apple's own HostInfo derivation... 1. take a nonzero catalog-derived value, 2. XOR it with the host's persistent user ID... 3. format the result as `%016llX`." So the LibraryID = homeMusicDatabaseID XOR persistentUserID.

Per docs/10 §10, the phone reports anchor "0" and "accepts any anchor from the host... The phone accepts any `LibraryID`, including one it has never seen, and only keeps a record of it." Per docs/02 §7.2: "The phone keeps no host record for a `HostInfo` without `LibraryID`."

**Answer:** For a push on a phone in our state (anchor "0", no prefs pair), the LibraryID sent in HostInfo must be the **same LibraryID that was minted and persisted during init** — never a new one. docs/10 §11.2 item 2: "Mint an identity and keep it... they must be stable from then on." docs/02 notes item 5: "Send the existing library identity in `LibraryID`. Never generate a new one for a phone that has one." The phone does not store HostInfo.LibraryID anywhere — it only stores the prefs pair (`iTunesPrefs` + `iTunesPrefs.plist`) written by Apple's host at adoption (docs/10 §5).

### (b) If iTunesPrefs already exists from an earlier computer sync, should we reuse its LibraryID?

Per docs/02 §7.2: "The Linux client reuses the existing identity: it derives the two components from the phone's own preference files and sends the same `LibraryID` as the host that originally synced the library." And docs/10 §11.1: "init... writes a prefs pair in the image Apple's host writes at adoption, with a library identity it mints and keeps."

**Answer:** Yes — if iTunesPrefs already exists on the phone from an earlier sync, we must reuse its LibraryID (derived from offset 0x0c XOR offset 0x14, formatted %016llX), never mint a new one. Sending a different LibraryID risks Apple's host treating the phone as belonging to another library (docs/10 §9).

### (c) Written plan for the prefs-pair repair (for review)

If we need to write the prefs pair (iTunesPrefs + iTunesPrefs.plist) to the phone so Apple's host recognizes our identity:

**Files and paths:**
- `iTunes_Control/iTunes/iTunesPrefs` — 1,232-byte packed LE structure (docs/10 §5.1)
- `iTunes_Control/iTunes/iTunesPrefs.plist` — XML plist with `iPodPrefs` data key holding the same 1,232 bytes (docs/10 §5.2)

**Exact fields:**
- Offset `0x0c` (8 bytes LE): home music library persistent ID = our LibraryID's first component
- Offset `0x14` (8 bytes LE): persistentUserID = our LibraryID's second component  
- LibraryID = offset_0x0c XOR offset_0x14, formatted `%016llX` (docs/10 §7.2)
- Magic `frpd` at offset 0x00, major version 1 at 0x04, minor version 25 at 0x06

**Write order (tmp+rename, docs/10 §5.1):**
1. Write `iTunesPrefs.tmp`, rename to `iTunesPrefs`
2. Write `iTunesPrefs.plist.tmp`, rename to `iTunesPrefs.plist`
3. Both written with create, write at offset 0, set end-of-file, close (not atomic)

**Which LibraryID:** The same LibraryID that was minted during init and persisted in `library-identity.plist` — never a new one.

**UNSURE:** Whether writing the prefs pair ourselves is safe given the phone's own adoption logic; whether the phone validates the prefs pair structure beyond magic/version; whether `iTunesPrefs.plist` needs `DevicesVersion: "1.6.4"` key.

## This session (code changes)

- `Rust/selfsync-connection/Cargo.toml`: added `getrandom = "0.2"`
- `Rust/selfsync-connection/src/init.rs`: getrandom CSPRNG, one identity per run, `send_init_requesting_sync` takes LibraryID param
- `Rust/selfsync-connection/src/push.rs`: getrandom CSPRNG for PIDs, heartbeat in push, extended `AfcOps` trait with `list_dir`/`get_file_size`, `FormatClass` enum + `classify_format()` for unit tests, free-space check before AFC upload (< 500 MB reserve refused), `atc_ready_blob` returns `_FreeSize` from AssetMetrics
- `Rust/selfsync-connection/src/diagnose.rs`: new module — read-only diagnose flow
- `Rust/selfsync-connection/src/lib.rs`: `run_diagnose_flow` + `selfsync_run_diagnose` FFI entry point, `DiagnoseFlowResult`
- `App/SelfSyncConnection.h`: `selfsync_run_diagnose` declaration
- `App/DiagnoseController.swift`: new — Swift wrapper over `selfsync_run_diagnose` FFI
- `App/PushController.swift`: document picker accepts `public.audio` (not just .m4a), refuses DRM-protected files (AVAsset isProtected), reads metadata from original file (AVFoundation), converts non-ALAC to ALAC 16-bit stereo 44.1 kHz in app sandbox (AVAudioFile + AVAudioConverter), verifies output with codec inspector, deletes temp file, logs source codec/source size/output size, free-space check (< 500 MB reserve) before push
- `App/ContentView.swift`: Diagnose button next to Init and Push, conversion progress indicator
- All 23 lib tests pass; `cargo check --locked` clean on both crates# CI re-run: 2026-12-09T16:41:46Z
# CI re-run: 2026-12-09T17:10:39Z
