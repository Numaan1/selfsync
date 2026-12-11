# SelfSync — current status (NOTES.md kept short)

## Current status (verified on the real iPhone, iOS 27.0.1, build 353c443)

Pairing, RSD tunnel via LocalDevVPN, AFC read/write (confined to SelfSyncTest), heartbeat kept open, and the ATC handshake all work. The phone answered `RequestingSync` (fixed 84-byte HostInfo.Grappa) with `ReadyForSync`: Media anchor "0", Book anchor "0", 83-byte Ready blob. Anchor "0" means the phone has no host adoption, so per rustunes docs/10 §11.1 it needs `init` before a push. The log callback still prints garbage; ignore it, out_log works. A read-only Diagnose button lists `iTunes_Control/iTunes` and `iTunes_Control/Sync/Media` over AFC, parses iTunesPrefs/iTunesPrefs.plist for LibraryID/persistentUserID (docs/10 §5.1-5.2), logs the persisted library identity, opens heartbeat + ATC, handshakes to ReadyForSync, and logs the Media anchor — no FinishedSyncingMetadata, no writes.

## Code fixes this session

- **Live anchor push**: `push.rs::run_push` reads the live Media anchor A from ReadyForSync (any integer accepted), sends FinishedSyncingMetadata with A+1, then re-handshakes to verify the new anchor. Refuses if anchor is not an integer or identity file is missing. Operation file: update_db_info (same persisted PIDs) + insert_track — never insert_playlist.
- **Free-space check**: moved to right after ReadyForSync, before any staging. Refuses if free space < file size + 500 MB.
- **Heartbeat in push**: opened before ATC, kept open for whole session.
- **Conversion fix**: PushController.swift uses AVAssetReader + AVAssetWriter (16-bit PCM 44.1 kHz stereo in, ALAC .m4a out), logs CoreAudio errors as integer/hex/four-char, copies picked file to simple sandbox name first.
- **Identity**: LibraryID minted once (getrandom CSPRNG), persisted before any phone write, never regenerated silently.
- **Diagnose button (read-only)**: `selfsync_run_diagnose` FFI — AFC listings, iTunesPrefs parse, heartbeat + ATC handshake, no writes.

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
