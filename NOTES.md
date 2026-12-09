# SelfSync M2 — Connection layer proof (read-only)

See `NOTES-research.md` for the prior 86-line research notes (pairing research, risks, AirCard/Husk comparison).

## What was built (this session)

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

## What is untested

- CI build / XcodeGen / xcodebuild for `aarch64-apple-ios` (no macOS locally).
- RSD tunnel without a live LocalDevVPN / SideStore WireGuard loopback.
- Whether `com.apple.atc.shim.remote` is actually advertised by the phone (`check_required_services` reports presence but phone may not advertise it).
- Whether ATC shim carries the same ATC messages as bare `com.apple.atc`.
- Whether heartbeat is needed to keep ATC alive (task 5 is conditional — probe logs what happens).

## First thing to check in the device log

Watch for `rust build: <id>` immediately after tapping "Run test". Then `callback delivered synchronously: true` to confirm callback delivery works. Then each Rust step log (`selfsync: step 1 — ...`, `selfsync: step 2 — ...`, etc.) should appear in order — both from the live callback and from the out_log full-log dump. If no Rust step logs appear at all, check Documents/SelfSync/rust.log on the device. If the tunnel never comes up, the LocalDevVPN loopback is not active or the pairing file is invalid.

## 5 things to look for when you run it

1. Callback delivery: "callback delivered synchronously: true" — if false, the C callback lifetime is broken and no live logs will arrive.
2. Pairing plist found (yes/no) — if no, pairing (Task 4) must run first.
3. Tunnel up (yes/no) and which route: RsdRawRpPairing / RsdRemoteXpc / Lockdown, on which host. Each candidate host:port tried and its result are logged.
4. Full RSD service list — is `com.apple.atc.shim.remote` present? Also `com.apple.afc.shim.remote` and `com.apple.mobile.heartbeat.shim.remote`.
5. ATC handshake: which startup messages arrived (Capabilities, InstalledAssets, AssetMetrics, SyncAllowed, ReadyForSync), how many Pongs sent, and whether heartbeat Marco/Polo occurred. Final line: "REACHED: complete" (only if SyncAllowed/ReadyForSync was received) or "FAILED at <milestone>: <raw error>".

## Task 1 — Research (rustunes docs)

Read: rustunes `docs/10-library-ownership-and-first-sync.md`, `docs/02-atc-sync-protocol.md`,
`crates/music-protocol/src/protocol/signing.rs`, `crates/music-protocol/src/protocol/templates.rs`.

### (a) One-track push vs sync takeover

A `push` is additive-only and leaves existing songs alone:

> docs/07 §4.5: "`push [PATH]` | Adds what is missing from a directory or one file (the library
> directory by default), keeps existing catalogue metadata even when it differs from source tags,
> and sends covers | **Update or remove anything.** A source that disappears is not a delete request"

So a one-track push adds the track and never updates or removes anything already on the phone.

A **sync Reset**, by contrast, takes over the library and deletes what the host does not resend:

> docs/10 §7.4: "A Reset sends the host's copy of the device library: an insert_track for each of
> its tracks and an insert_playlist for each of its playlists, with update_db_info first."
> docs/10 §9: the phone "removes every host-synced track" not sent again.
> docs/02 §6.3: "A Linux client must stop on an anchor mismatch instead of sending Reset, because
> the reset reference session rebuilt the library from the host's catalog."

### (b) Init step for a phone never synced

Yes — a phone no computer has synced needs `init` first:

> docs/10 §11.1: "On a phone no computer has synced every command stops at the missing prefs,
> before it sends anything, and names rustunes init."

> docs/10 §11.1: "init ... writes a prefs pair in the image Apple's host writes at adoption, with a
> library identity it mints and keeps, creates iTunes_Control/Sync/Media, and runs one Delta
> session that holds update_db_info with new PIDs and the hidden, empty library playlist: Media
> anchor 0 to 1."

> docs/10 §10: "The phone reports "0" as its Media anchor and accepts any anchor from the host...
> update_db_info creates the db_info row."

So `init` mints a LibraryID, writes the adoption prefs pair, creates `iTunes_Control/Sync/Media`,
and runs one Delta session with `update_db_info` (new PIDs) + the hidden empty library playlist,
advancing the Media anchor 0 → 1. Without `init`, every command stops at the missing prefs.

### (c) Reply to Capabilities (the Grappa part) → ReadyForSync

The phone sends `Capabilities` unsolicited, with `GrappaSupportInfo`. The host does not reply to
Capabilities directly; it continues with `RequestingSync`, whose `HostInfo.Grappa` carries the fixed
84-byte host Grappa request:

> docs/02 §11.4: "The Linux client sends that project's fixed 84-byte host Grappa request in
> HostInfo.Grappa instead of Apple's per-session one, and signs with the calculation below."

The fixed request (`music-protocol signing.rs` `HOST_REQUEST`) is 84 bytes, byte 18 == `0x04`,
SHA-256 `6c3f39f3efbf1d2a29a983f58a974c43f1f5b05b529f8ba0c116f9d51842d348`. It is embedded in
`RequestingSync.Params.HostInfo.Grappa` (templates.rs `build`), alongside `Type: iTunes`,
`Version: 13.2.4.123`, `SyncedDataclasses: [Media]`, `SyncedAssetTypes: [Music]`, `Wakeable: 0`,
`Dataclasses: [Media, Book, Keybag]`, `DataclassAnchors: {Media: "0", VoiceMemo: "1"}`.

The phone then replies with `ReadyForSync` carrying the opaque 83-byte `DeviceInfo.Grappa` (the
Ready blob), prefix `01 01`, byte 18 == `0x40` — the input to the `.cig` signing calculation:

> docs/02 §7.3: "ReadyForSync ... Params: DataclassAnchors: {Media: "A", Book: "0"},
> DeviceInfo: {Grappa: <data 83 bytes>}" — "It is the input to the signing calculation in section 11."
> docs/02 §7.3: "A phone that no computer has synced therefore answers Media: "0"."

So to reach ReadyForSync the host sends `RequestingSync` (Session 2) with `HostInfo.Grappa` = the
fixed 84-byte request; the phone answers `ReadyForSync` (Session 2) whose `DeviceInfo.Grappa` is
the 83-byte Ready blob. Log the blob's length, not its contents.

UNSURE: whether the phone requires the `.cig` signature at all — docs/02 §11.5 is OPEN (no
unsigned or wrong-sidecar session was ever sent; do not assume unsigned is accepted).

## This session (M3 + M4a)

**Rust — `Rust/selfsync-connection/src/lib.rs` (+ `src/signing.rs`, + `src/fixtures/grappa-fixed-vectors.plist`):**
- M3 `run_afc_proof`: opens `com.apple.afc.shim.remote` over the existing RSD tunnel (reuses `connect_afc_rsd` / RsdHandshake pattern), creates `SelfSyncTest`, writes a small test file, lists the dir, reads it back and compares byte-for-byte, then deletes the file and the directory. Every step logged with raw errors. Touches nothing outside `SelfSyncTest`.
- M4a `run_atc_handshake_until_ready`: opens `com.apple.atc.shim.remote` over RSD, reads startup messages (Ping→Pong), answers `Capabilities` by sending `RequestingSync` (Session 2) whose `HostInfo.Grappa` is rustunes's fixed 84-byte host Grappa request (MIT, ported from `crates/music-protocol/src/protocol/signing.rs`), continues until the phone sends `ReadyForSync`, logs the Ready blob's **length only** (never contents), then stops. Sends no operation plist, no `FileComplete`, no `FinishedSyncingMetadata`.
- Heartbeat is opened first and kept open for the whole ATC session (`open_heartbeat_probe` now returns the kept-open stream), then closed after ATC.
- `signing.rs` ports the rustunes `.cig` signer (AES-128-CBC decode of `R[19:83]` key `0x95`×16 IV `R[2:18]`, key wrap, HMAC-SHA1 sidecar) with MIT credit; includes rustunes's own 4 test vectors loaded verbatim from the fixture plist (CI unit test).
- New result fields: `atc_until_ready`, `afc_proof_attempted/ok`, `heartbeat_kept_open`; new milestones "AFC proof complete" / "ReadyForSync received" / "complete" (only when ReadyForSync received).
- Wired into `run_connection_test` order: pairing → tunnel → RSD list → AFC proof (M3) → heartbeat (kept open) → ATC until ReadyForSync (M4a) → close heartbeat → complete.
- `cargo check --locked` passes on Linux; `cargo test --locked --lib signing` passes (4/4).

**Swift — `App/ConnectionTest.swift`:** `knownMilestones` updated to include "AFC proof complete" and "ReadyForSync received"; "REACHED: complete" only when milestone == "complete".

## Milestone status (on-device verification pending — no iPhone/macOS here)

- Task 1 research: DONE (in NOTES.md, UNSURE where unverifiable).
- M3 AFC proof: CODE DONE, compiles, unit-tested; on-device run pending.
- M4a ATC until ReadyForSync: CODE DONE, compiles, signer unit-tested; on-device run pending.
- CI build (macOS/xcodebuild): NOT RUN HERE — will run on push via GitHub Actions.

## Rules followed

- Read-only on phone: no AFC writes outside SelfSyncTest, no music insert, no pairing file contents logged, no Ready blob contents logged.
- No `127.0.0.1` — tunnel candidates use loopback VPN fallbacks only.
- Nothing copied from AirCard that writes files, uses "Book", or relies on exploits/path tricks; only idevice `tunnel_tcp_stack`/`CdTunnel`/`RsdHandshake` pattern borrowed.
- Signer ported from rustunes `crates/music-protocol` (MIT, fbiba/rustunes), credited in `src/signing.rs`.
