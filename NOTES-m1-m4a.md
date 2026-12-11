# SelfSync M1–M4a build details (moved out of NOTES.md)

This file holds the build-session details that used to live in NOTES.md. NOTES.md itself stays short: current status, open risks, next step.

## M2 — Connection layer proof (read-only) — DONE

**Rust — `Rust/selfsync-connection/src/lib.rs`:**
- ATC framing: `make_atc_msg` / `send_atc_dict` / `read_atc_dict` — LE-u32 length + binary plist, adapted from rustunes music-protocol and AirCard-iOS. Framing only, no AFC writes, no "Book" dataclass.
- `atc_handshake_probe`: reads unsolicited startup messages (Capabilities, InstalledAssets, AssetMetrics, SyncAllowed), answers Ping with Pong, STOPS after SyncAllowed or ReadyForSync. Never sends RequestingSync / FileComplete / FinishedSyncingMetadata.
- `open_heartbeat_probe`: opens `com.apple.mobile.heartbeat.shim.remote`, rsd_checkin, reads Marco, sends Polo.
- `connect_service_rsd` Lockdown fallback implemented (shim → bare → RSD Lockdown `start_service`).
- `run_connection_test` orchestrator + `selfsync_run_connection_test` FFI entry point: pairing plist → tunnel → RSD list → ATC open → handshake → heartbeat. Every step logged via C callback; pairing plist contents never logged.
- FFI returns `out_error` (allocated C string, caller frees via `selfsync_string_free`), `out_milestone` (static string: pairing / tunnel / rsd / atc / syncallowed / ready / complete), and `out_log` (allocated C string with ALL log lines, caller frees via `selfsync_string_free`).
- All Rust log lines are also written to Documents/SelfSync/rust.log from Rust.
- `selfsync_ping(callback)`: calls callback once synchronously with "rust: ping ok" — Swift calls this first as a callback-delivery self-test.
- `selfsync_build_id()`: compile-time build stamp (git commit + build time via build.rs + cargo:rustc-env).
- Every read has a timeout; logs "timed out waiting for X after N s" instead of hanging.
- No swallowed errors: all `let _ =`, `.ok()`, `unwrap_or` results are logged or propagated.
- Tunnel candidates (host:port) and each connect result are logged explicitly.
- "complete" milestone is only set when the ATC handshake actually stopped after SyncAllowed or ReadyForSync — not merely when ATC opens.
- `cargo check --locked` passes on Linux.

**Swift — `App/`:**
- `App/SelfSyncConnection.h` + bridging header import; FFI declaration for `selfsync_run_connection_test` / `selfsync_string_free` / `selfsync_build_id` / `selfsync_ping`.
- `App/ConnectionTest.swift`: reads `Documents/SelfSync/rp_pairing_file.plist`, runs FFI on a detached background task (so the main actor isn't blocked and C callback log deliveries execute), copies callback messages into Swift Strings immediately and synchronously inside the callback (never captures raw pointer in async closure), logs the FFI return code, error string, full Rust log (via out_log), and honest result ("REACHED: <milestone>" / "FAILED at <milestone>" / "FAILED: no valid milestone reported"). Never prints "REACHED: complete" unless milestone == "complete".
- `App/ContentView.swift`: "Run test" button enabled when paired (`pairing.stored != nil`), calls `ConnectionTest.shared.run()`. UI footer shows "rust build: <id>".

## M3 — AFC proof — CODE DONE, on-device run pending

`run_afc_proof`: opens `com.apple.afc.shim.remote` over the existing RSD tunnel (reuses `connect_afc_rsd` / RsdHandshake pattern), creates `SelfSyncTest`, writes a small test file, lists the dir, reads it back and compares byte-for-byte, then deletes the file and the directory. Every step logged with raw errors. Touches nothing outside `SelfSyncTest`.

New result fields: `afc_proof_attempted`/`afc_proof_ok`; new milestone "AFC proof complete".

Wired into `run_connection_test` order: pairing → tunnel → RSD list → AFC proof (M3) → heartbeat (kept open) → ATC until ReadyForSync (M4a) → close heartbeat → complete.

## M4a — ATC handshake until ReadyForSync — CODE DONE, on-device run pending

`run_atc_handshake_until_ready`: opens `com.apple.atc.shim.remote` over RSD, reads startup messages (Ping→Pong), answers `Capabilities` by sending `RequestingSync` (Session 2) whose `HostInfo.Grappa` is rustunes's fixed 84-byte host Grappa request (MIT, ported from `crates/music-protocol/src/protocol/signing.rs`), continues until the phone sends `ReadyForSync`, logs the Ready blob's **length only** (never contents), then stops. Sends no operation plist, no `FileComplete`, no `FinishedSyncingMetadata`.

Heartbeat is opened first and kept open for the whole ATC session (`open_heartbeat_probe` now returns the kept-open stream), then closed after ATC.

`signing.rs` ports the rustunes `.cig` signer (AES-128-CBC decode of `R[19:83]` key `0x95`×16 IV `R[2:18]`, key wrap, HMAC-SHA1 sidecar) with MIT credit; includes rustunes's own 4 test vectors loaded verbatim from the fixture plist (CI unit test).

New result fields: `atc_until_ready`, `heartbeat_kept_open`; new milestones "ReadyForSync received" / "complete" (only when ReadyForSync received).

`cargo check --locked` passes on Linux; `cargo test --locked --lib signing` passes (4/4).

**Swift — `App/ConnectionTest.swift`:** `knownMilestones` updated to include "AFC proof complete" and "ReadyForSync received"; "REACHED: complete" only when milestone == "complete".

## Milestone status

- Task 1 research: DONE (in NOTES.md, UNSURE where unverifiable).
- M2 connection layer: CODE DONE, compiles, unit-tested; on-device run pending.
- M3 AFC proof: CODE DONE, compiles, unit-tested; on-device run pending.
- M4a ATC until ReadyForSync: CODE DONE, compiles, signer unit-tested; on-device run pending.
- CI build (macOS/xcodebuild): NOT RUN HERE — will run on push via GitHub Actions.

## Rules followed

- Read-only on phone: no AFC writes outside SelfSyncTest, no music insert, no pairing file contents logged, no Ready blob contents logged.
- No `127.0.0.1` — tunnel candidates use loopback VPN fallbacks only.
- Nothing copied from AirCard that writes files, uses "Book", or relies on exploits/path tricks; only idevice `tunnel_tcp_stack`/`CdTunnel`/`RsdHandshake` pattern borrowed.
- Signer ported from rustunes `crates/music-protocol` (MIT, fbiba/rustunes), credited in `src/signing.rs`.

---

# Research sections moved out of NOTES.md (kept short)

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
