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
