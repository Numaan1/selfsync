# SelfSync M2 — Connection layer proof (read-only)

See `NOTES-research.md` for the prior 86-line research notes (pairing research, risks, AirCard/Husk comparison).

## What was built (this session)

**Rust — `Rust/selfsync-connection/src/lib.rs`:**
- ATC framing: `make_atc_msg` / `send_atc_dict` / `read_atc_dict` — LE-u32 length + binary plist, adapted from rustunes music-protocol and AirCard-iOS. Framing only, no AFC writes, no "Book" dataclass.
- `atc_handshake_probe`: reads unsolicited startup messages (Capabilities, InstalledAssets, AssetMetrics, SyncAllowed), answers Ping with Pong, STOPS after SyncAllowed or ReadyForSync. Never sends RequestingSync / FileComplete / FinishedSyncingMetadata.
- `open_heartbeat_probe`: opens `com.apple.mobile.heartbeat.shim.remote`, rsd_checkin, reads Marco, sends Polo.
- `connect_service_rsd` Lockdown fallback implemented (shim → bare → RSD Lockdown `start_service`).
- `run_connection_test` orchestrator + `selfsync_run_connection_test` FFI entry point: pairing plist → tunnel → RSD list → ATC open → handshake → heartbeat. Every step logged via C callback; pairing plist contents never logged.
- FFI returns `out_error` (allocated C string, caller frees via `selfsync_string_free`) and `out_milestone` (static string: pairing / tunnel / rsd / atc / syncallowed / ready / complete).
- Every read has a timeout; logs "timed out waiting for X after N s" instead of hanging.
- No swallowed errors: all `let _ =`, `.ok()`, `unwrap_or` results are logged or propagated.
- Tunnel candidates (host:port) and each connect result are logged explicitly.
- `cargo check --locked` passes on Linux.

**Swift — `App/`:**
- `App/SelfSyncConnection.h` + bridging header import; FFI declaration for `selfsync_run_connection_test` / `selfsync_string_free`.
- `App/ConnectionTest.swift`: reads `Documents/SelfSync/rp_pairing_file.plist`, runs FFI on a detached background task (so the main actor isn't blocked and C callback log deliveries execute), forwards Rust log lines to `LogStore`, logs the FFI return code, error string, and honest result ("REACHED: <milestone>" / "FAILED at <milestone>").
- `App/ContentView.swift`: "Run test" button enabled when paired (`pairing.stored != nil`), calls `ConnectionTest.shared.run()`.

## What is untested

- CI build / XcodeGen / xcodebuild for `aarch64-apple-ios` (no macOS locally).
- RSD tunnel without a live LocalDevVPN / SideStore WireGuard loopback.
- Whether `com.apple.atc.shim.remote` is actually advertised by the phone (`check_required_services` reports presence but phone may not advertise it).
- Whether ATC shim carries the same ATC messages as bare `com.apple.atc`.
- Whether heartbeat is needed to keep ATC alive (task 5 is conditional — probe logs what happens).

## First thing to check in the device log

Watch for `selfsync: step 1 — reading pairing plist from Documents/SelfSync...` immediately after tapping "Run test". Then each Rust step log should appear in order. If no Rust step logs appear at all, the C callback is not being delivered (main actor blocked). If the tunnel never comes up, the LocalDevVPN loopback is not active or the pairing file is invalid.

## 5 things to look for when you run it

1. Pairing plist found (yes/no) — if no, pairing (Task 4) must run first.
2. Tunnel up (yes/no) and which route: RsdRawRpPairing / RsdRemoteXpc / Lockdown, on which host. Each candidate host:port tried and its result are logged.
3. Full RSD service list — is `com.apple.atc.shim.remote` present? Also `com.apple.afc.shim.remote` and `com.apple.mobile.heartbeat.shim.remote`.
4. ATC open route: shim.remote worked, bare fell back, or Lockdown `start_service` worked (or exact error for each).
5. ATC handshake: which startup messages arrived (Capabilities, InstalledAssets, AssetMetrics, SyncAllowed, ReadyForSync), how many Pongs sent, and whether heartbeat Marco/Polo occurred. Final line: "REACHED: <milestone>" or "FAILED at <milestone>: <raw error>".

## Rules followed

- Read-only on phone: no AFC writes, no music insert, no pairing file contents logged.
- No `127.0.0.1` — tunnel candidates use loopback VPN fallbacks only.
- Nothing copied from AirCard that writes files, uses "Book", or relies on exploits/path tricks; only idevice `tunnel_tcp_stack`/`CdTunnel`/`RsdHandshake` pattern borrowed.
