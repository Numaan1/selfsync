# Research notes for Tasks 1–4

Answers below. `UNSURE`/`OPEN` means not verifiable here: no macOS, Xcode or iPhone.

## a) How does iOS 27 on-device pairing work, and what does it produce?

- iOS 27 starts pairing from the phone: Settings › Privacy & Security › Developer Mode lists hosts advertising `_remotepairing-pairable-host._tcp`. Husk (`src/rppairing-ios/src/lib.rs`) binds TCP `0.0.0.0:0`, generates `RpPairingFile` + `PairableHostInfo` (model `Mac17,7`), publishes via `DNSServiceRegister` (no multicast entitlement), then runs idevice's `PairableHost::accept`; the phone asks for the PIN. AltLoad does the same with `NetService`/`altload_run_host` and stores `Documents/Pairings/<Device>-<id>/rp_pairing_file.plist`.
- Result is an **RPPairing plist** (`public_key`, `private_key`, `identifier`, `alt_irk`) for pair-verify/TLS-PSK — **not** a classic lockdown record. Needs iOS 27+, Local Network permission, and a live app (`BGContinuedProcessingTask` `<bundle>.pairing.session` + `beginBackgroundTask` grace).
- `UNSURE`: whether a re-signed sideload keeps the BG identifier valid; Husk says a mismatch leaves only the grace period.

## b) How does ATC reach the Music library, and what does it require?

- ATC (`com.apple.atc`) is a classic lockdown service: 4-byte LE length + binary plist. Flow: Capabilities/InstalledAssets/AssetMetrics/SyncAllowed, Ping/Pong, Media session, RequestingSync, operation plist + `.cig`, FinishedSyncingMetadata, AssetManifest, Airlock staging, SyncFinished.
- Transport: lockdown `StartSession` with the **classic pairing record** (HostID, host/root cert+key), `StartService` (port + `EnableServiceSSL`), then TLS with the same record.
- A heartbeat connection must stay open or ATC/assertion_agent close the link (rustunes, Wi-Fi).
- Signing: rustunes recovered a working `.cig` (AES-128-CBC/ECB + HMAC-SHA1) from a fixed 84-byte Grappa request and the session's 83-byte Ready blob. Not Apple's signer, but accepted in its recorded sessions. The phone verifies it; the native verifier and missing-`.cig` behaviour are `OPEN`. Never assume unsigned is accepted.

## c) How is one MP3 inserted through AFC + ATC?

- AFC (`com.apple.afc`) is another lockdown service. rustunes uploads to `Airlock/Media/<AssetID>.<ext>`, closes/checks it, renames to `Airlock/Media/<AssetID>`, then sends `FileComplete`; the phone moves it. The rest is the ATC operation plist (+`.cig`) staged through AFC; the phone imports after `FinishedSyncingMetadata`.
- AFC completes must be explicit: a handle is not closed on drop, status 8 is ObjectNotFound, read-back needs stat/open/ordered reads/close/stat.
- Exact bytes matter: `docs/02-atc-sync-protocol.md` and `crates/music-protocol`.

## d) What is reusable, and what are the risks?

Reuse: idevice `PairableHost`/`RpPairingFile` (`remote_pairing`, `ring`); Husk `src/rppairing-ios` + `JITPairing.swift` (GPL-2.0-or-later, credited); rustunes `crates/music-protocol` (MIT, to copy next session); AltLoad as a secondary reference (pairing storage, loopback) — referenced, not copied.

Risks:
1. **Protocol route.** Pairing yields an RPPairing plist, not the classic `PairingFile` rustunes' ATC path expects. AirCard's way out: RPPairing pair-verify → TLS-PSK → RSD tunnel → `*.shim.remote`. `UNSURE` whether `com.apple.atc.shim.remote` carries the same ATC messages; test before writing AFC/ATC code.
2. **Lockdown from the app.** ATC expects a lockdown session/`StartService`. AltLoad's LocalDevVPN loopback makes it possible, but it is an external app, not built here.
3. **Signing and timing.** `.cig` is reverse-engineered, tied to a fresh Ready blob, and missing-signature behaviour is `OPEN`; sleep/connection loss is untested.

## AirCard-iOS vs Husk: what to reuse

AirCard-iOS (MIT, `~/Projects/AirCard-iOS`) pairs on-device and reaches services over a loopback VPN; Husk is the primary pairing/JIT reference.

| Area | AirCard-iOS | Husk |
| --- | --- | --- |
| Pairing | Rust `pairing.rs` binds `0.0.0.0:0`, writes the plist; Swift `NetService`; altIRK in UserDefaults; `_aircardprobe._tcp`; silent AVAudioEngine (`UIBackgroundModes: audio`). | Rust returns bytes; Swift `DNSServiceRegister`; `BGContinuedProcessingTask` + grace + notifications. |
| VPN/loopback | No own VPN: needs external LocalDevVPN / SideStore WireGuard (`localdevvpn://`), dials `10.7.0.1:49152`, avoids `127.0.0.1` on iOS; vendored idevice-ffi `tunnel_create_*_multihost`. | None; stays in-app. |
| Services/AFC | `RsdHandshake::connect::<AfcClient>` over the RSD adapter (lockdown fallback); plain `mk_dir`/`open`/`write_entire`/`close`/`get_file_info`/`remove_all`; ATC + `streaming_zip_conduit` are `*.shim.remote`. | N/A. |
| Rust build | `build-ios.sh`: device + simulator, `xcodebuild -create-xcframework`; vendored idevice 0.1.63 + idevice-ffi, AWS-LC. Heavier. | One `cargo build --release --locked --target aarch64-apple-ios` → `libhusk_rppairing.a`; crates.io; `-l` + search path. Simpler. |

**Simpler: Husk for pairing/build, AirCard for the connection layer.** Husk's crate/link setup is far smaller and its pairing code is already adapted here; AirCard alone shows an RPPairing file driving an RSD tunnel and AFC (the gap in risk 1). Borrow that *pattern* (idevice 0.1.68 has `tunnel_tcp_stack`, `CdTunnel`, `RsdHandshake::connect`), not its exploit, Wallet/passcode/wallpaper code or path tricks.

## Follow-up checks: ATC use, shim names, signing versions

**1. AirCard and `com.apple.atc*` / heartbeat.** ATC is opened, not just listed: `connect_service("com.apple.atc", logger)` at `rust-core/src/exploit.rs:1041` (also `:1581`, `:1943`, `:2226`) → `connect_service_rsd` (`:821`):
```
let shim_name = format!("{service_base}.shim.remote");
if let Some(s) = handshake.services.get(&shim_name) {
    let port = s.port;
    let stream = adapter.connect(port).await ...
```
If found, `rsd_checkin` (`:830-843`); else bare `com.apple.atc` (`:847-861`), else a fresh Lockdown `start_service` (`:864-884`). It sends `HostInfo` (`:1121`), `RequestingSync` (`:1141`), `FinishedSyncingMetadata` (`:1201`), `FileComplete` (`:1254`) with `Dataclass: "Book"`; framing is LE-u32 + binary plist (`:750`, `:793`, `:764`); it reads `SyncAllowed`/`ReadyForSync`/`AssetManifest`/`SyncFinished` and answers ATC `Ping` with `Pong` (`:1158`). Heartbeat **NOT FOUND**: `grep -rni heartbeat rust-core/src ios-app` is empty; no heartbeat service is opened.

**2. idevice `shim.remote` names** (AirCard vendors 0.1.63, Husk uses 0.1.68; identical). All 19, each `+ ".shim.remote"`: `com.apple.afc`, `com.apple.amfi.lockdown`, `com.apple.bluetooth.BTPacketLogger`, `com.apple.companion_proxy`, `com.apple.crashreportcopymobile`, `com.apple.mobile.diagnostics_relay`, `com.apple.mobile.heartbeat`, `com.apple.mobile.house_arrest`, `com.apple.mobile.installation_proxy`, `com.apple.misagent`, `com.apple.mobile.mobile_image_mounter`, `com.apple.mobilebackup2`, `com.apple.mobile.notification_proxy`, `com.apple.os_trace_relay`, `com.apple.pcapd`, `com.apple.preboardservice_v2`, `com.apple.screenshotr`, `com.apple.springboardservices`, `com.apple.syslog_relay`. afc/heartbeat/installation_proxy: `services/afc/mod.rs:611|685`, `services/heartbeat.rs:111`, `services/installation_proxy.rs:450`. **atc NOT FOUND** — no ATC module or shim string; `com.apple.atc.shim.remote` is only AirCard's `:829` suffix.

**3. rustunes iOS versions and `.cig`.** Recorded mainly on one `iPhone17,2`: iOS 27.0.1 build 24A446, later 27.2 build 24B119 (`docs/01-overview-and-methodology.md:7`). A second `iPhone17,2` on 26.6.2 (23G90) then 26.7.3 (23H131) was captured read-only and also ran `init`, a one-track `push` and a full `sync` (`docs/09-ios-updates-and-database-versions.md:389,459`, `docs/10-library-ownership-and-first-sync.md:670`). `.cig` **version dependence: NOT FOUND** as a rule; it uses the per-session 83-byte Ready blob, not an OS version (`docs/02-atc-sync-protocol.md:817-833`), signed files were accepted on 27.0.1/27.2 and the verified 26.7.3 sessions, and the verifier was read only from iOS 27.2 (`:841`). iOS 26 firmware was not read (`docs/09:389`); the host's flag table ends at 26.0 and treats 27 like 26 (`docs/09:321`); no note says `.cig` changed at 26 or 27.

## Build status (this session)

- Task 1 (NOTES.md research): DONE — research present, `UNSURE`/`OPEN` where unverifiable
- Task 2 (SwiftUI scaffold): DONE — `App/ContentView.swift` (Pair button, disabled Run test, timestamped monospace log, Copy/Clear log), `App/LogStore.swift`, `App/Pairing/OnDevicePairing.swift`, `App/Pairing/PairingStore.swift`, `App/SelfSyncApp.swift`, `App/Info.plist`, `project.yml`
- Task 3 (CI): DONE — `.github/workflows/build.yml` builds Rust static libraries for `aarch64-apple-ios`, generates the Xcode project via XcodeGen, builds with `xcodebuild` (no signing), exports an unsigned IPA, uploads as artifact. `.gitignore` excludes pairing plists, `.p12`, `.mobileprovision`, API keys.
- Task 4 (M1 pairing): DONE — `App/Pairing/OnDevicePairing.swift` runs on-device pairing via FFI to `selfsync_rppairing`, shows the PIN, stores the plist in `Documents/SelfSync`, logs raw errors. `Rust/rppairing-ios` and `Rust/selfsync-connection` both pass `cargo check --locked`.
- `selfsync-connection` lib: implements `connect_tunnel` (raw RPPairing → RemoteXPC → RSD tunnel via TLS-PSK + CDTunnel), `connect_lockdown` fallback, `connect_service_rsd` (shim → bare → Lockdown fallback), `list_rsd_services`, `check_required_services` (ATC/AFC/heartbeat shim check). `connect_service_rsd` Lockdown fallback currently returns `ServiceNotFound`; caller handles Lockdown separately via `connect_lockdown`.

## Untested

- CI build: no macOS/Xcode available locally; `cargo check --locked` passes on Linux but the iOS target build, XcodeGen, and xcodebuild steps are unverified.
- On-device pairing: unverified without an iPhone running iOS 27.
- RSD tunnel: unverified without a live LocalDevVPN / SideStore WireGuard loopback and a paired iPhone.
- ATC shim `com.apple.atc.shim.remote` presence on the phone: unverified; `check_required_services` reports presence but the phone may not advertise it.

## First thing to check when CI runs

Check the CI artifact `SelfSync-unsigned-ipa` — if the archive/export succeeds, the next step is sideloading to the iPhone, pairing (Task 4), then verifying the RSD tunnel + service list (Task 2's Run test button, next session). Do NOT start AFC/ATC/music sync work; that is a later session per project rules.

## Rules followed

- Read-only on the phone: no AFC writes, no music insert, no pairing file contents logged or printed.
- No `127.0.0.1` — tunnel candidates use loopback VPN fallbacks only.
- Nothing copied from AirCard-iOS, Mond, or any exploit/path-trick source; only the idevice `tunnel_tcp_stack`/`CdTunnel`/`RsdHandshake` pattern is borrowed.
- Pairing plist, `.p12`, `.mobileprovision`, API keys excluded by `.gitignore`.

