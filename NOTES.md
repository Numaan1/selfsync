# SelfSync — current status (NOTES.md kept short)

## Current status (verified on the real iPhone, iOS 27.0.1, build 353c443)

Pairing, RSD tunnel via LocalDevVPN, AFC read/write (confined to SelfSyncTest), heartbeat kept open, and the ATC handshake all work. The phone answered `RequestingSync` (fixed 84-byte HostInfo.Grappa) with `ReadyForSync`: Media anchor "0", Book anchor "0", 83-byte Ready blob. Anchor "0" means the phone has no host adoption, so per rustunes docs/10 §11.1 it needs `init` before a push. The log callback still prints garbage; ignore it, out_log works. A read-only Diagnose button lists `iTunes_Control/iTunes` and `iTunes_Control/Sync/Media` over AFC, parses iTunesPrefs/iTunesPrefs.plist for LibraryID/persistentUserID (docs/10 §5.1-5.2), logs the persisted library identity, opens heartbeat + ATC, handshakes to ReadyForSync, and logs the Media anchor — no FinishedSyncingMetadata, no writes.

## Code fixes this session

- **One identity per run**: `init.rs` now mints the LibraryID once (getrandom CSPRNG), persists it to `Documents/SelfSync/library-identity.plist` before any phone write, and reuses the same LibraryID in `send_init_requesting_sync` and `verify_anchor_after_init` — no inline minting. Fixes the bug where three different LibraryIDs appeared (first RequestingSync, persisted file, verify RequestingSync).
- **CSPRNG for LibraryID and PIDs**: replaced SystemTime + xorshift with `getrandom` (0.2.17) in `init.rs::mint_identity()` and `push.rs::next_pid()`. Unit tests assert two mints differ.
- **Heartbeat in push**: `push.rs::run_push` now opens `com.apple.mobile.heartbeat.shim.remote` before ATC and keeps it open for the whole session (docs/02 §16 item 13).
- **Diagnose button (read-only)**: new `selfsync_run_diagnose` FFI entry point. Over AFC, lists `iTunes_Control/iTunes` and `iTunes_Control/Sync/Media` with names and sizes; parses `iTunesPrefs`/`iTunesPrefs.plist` (docs/10 §5.1-5.2, offsets 0x0c/0x14, XOR for LibraryID); logs our `library-identity.plist` contents; opens heartbeat, opens ATC, handshakes to ReadyForSync, logs Media anchor. No `FinishedSyncingMetadata`, no writes.

## Open risks

- The phone requires `init` before any push (anchor "0", no prefs pair). Sending a push now would fail at the missing prefs.
- `.cig` signature requirement is OPEN (rustunes docs/02 §11.5): only signed files were ever sent; do not assume unsigned is accepted.
- Whether `com.apple.atc.shim.remote` carries the same ATC messages as bare `com.apple.atc` is unverified on this phone (already working in the verified session above).
- CI build (macOS/xcodebuild) not run locally; runs on push via GitHub Actions.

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
- `Rust/selfsync-connection/src/push.rs`: getrandom CSPRNG for PIDs, heartbeat in push, extended `AfcOps` trait with `list_dir`/`get_file_size`
- `Rust/selfsync-connection/src/diagnose.rs`: new module — read-only diagnose flow
- `Rust/selfsync-connection/src/lib.rs`: `run_diagnose_flow` + `selfsync_run_diagnose` FFI entry point, `DiagnoseFlowResult`
- `App/SelfSyncConnection.h`: `selfsync_run_diagnose` declaration
- All 20 lib tests pass; `cargo check --locked` clean on both crates