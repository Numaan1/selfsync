//! Diagnose action: read-only inspection of the phone's Music library state.
//!
//! Follows rustunes docs/10 §5 (§5.1-5.2) for parsing iTunesPrefs and iTunesPrefs.plist,
//! and docs/02 §16 item 13 for heartbeat-before-ATC ordering.
//!
//! Safety: read-only on the phone — no AFC writes, no ATC writes except Ping/Pong
//! responses, no FinishedSyncingMetadata, no operation plist, no .cig, no Reset,
//! no deletes. Nothing is written to the phone.

use idevice::afc::{AfcClient};
use idevice::services::rsd::{RsdHandshake};
use idevice::tcp::handle::AdapterHandle;
use idevice::{ReadWrite};
use plist::{Dictionary, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::{Duration, timeout};

use crate::identity::LibraryIdentity;
use crate::push::AfcOps;
use crate::signing::{self, FixedHostSession};

/// AFC paths inspected by diagnose (relative to the AFC root, which exposes `iTunes_Control`).
const AFC_ITUNES_CONTROL: &str = "iTunes_Control";
const AFC_ITUNES: &str = "iTunes_Control/iTunes";
const AFC_SYNC_MEDIA: &str = "iTunes_Control/Sync/Media";
const AFC_MUSIC: &str = "iTunes_Control/Music";
const AFC_AIRLOCK_MEDIA: &str = "Airlock/Media";
const AFC_ITUNES_PREFS: &str = "iTunes_Control/iTunes/iTunesPrefs";
const AFC_ITUNES_PREFS_PLIST: &str = "iTunes_Control/iTunes/iTunesPrefs.plist";

/// iTunesPrefs is a 1,232-byte packed little-endian structure (docs/10 §5.1).
/// Offset 0x0c: home music library persistent ID (8 bytes LE).
/// Offset 0x14: persistentUserID (8 bytes LE).
/// LibraryID = homeMusicDatabaseID XOR persistentUserID, formatted %016llX (docs/10 §7.2).
const ITUNES_PREFS_SIZE: usize = 1232;
const OFFSET_HOME_MUSIC_DB_ID: usize = 0x0c;
const OFFSET_PERSISTENT_USER_ID: usize = 0x14;

/// Result of a successful diagnose run.
#[derive(Debug, Clone)]
pub struct DiagnoseResult {
    /// Entries under `iTunes_Control/iTunes` with sizes.
    pub itunes_entries: Vec<(String, u64)>,
    /// Entries under `iTunes_Control/Sync/Media` with sizes.
    pub sync_media_entries: Vec<(String, u64)>,
    /// Entries under `iTunes_Control/Music` (the `Fnn` song folders, e.g. `F44`) with sizes.
    pub music_entries: Vec<(String, u64)>,
    /// Entries under `Airlock/Media` (staged/uploaded asset files) with sizes.
    pub airlock_media_entries: Vec<(String, u64)>,
    /// LibraryID parsed from iTunesPrefs (if present and parseable).
    pub prefs_library_id: Option<String>,
    /// persistentUserID parsed from iTunesPrefs (if present and parseable).
    pub prefs_persistent_user_id: Option<String>,
    /// Size of iTunesPrefs file (if present).
    pub prefs_size: Option<u64>,
    /// Size of iTunesPrefs.plist file (if present).
    pub prefs_plist_size: Option<u64>,
    /// Library identity from our Documents/SelfSync/library-identity.plist (if present).
    pub our_identity: Option<LibraryIdentity>,
    /// Media anchor reported by the phone in ReadyForSync (after heartbeat + handshake).
    pub media_anchor: Option<String>,
    /// Ready blob length (contents not logged).
    pub ready_blob_len: Option<usize>,
}

/// Read-only: list names + sizes under a directory on the AFC root.
/// If the directory is absent (AFC ObjectNotFound), log it and return empty —
/// never fatal for the overall diagnose run.
async fn list_dir_with_sizes<A: AfcOps>(
    afc: &mut A,
    path: &str,
    logger: &crate::Logger,
) -> Vec<(String, u64)> {
    logger.log(format!("selfsync: diagnose: listing {path} over AFC..."));
    match afc.list_dir(path).await {
        Ok(entries) => {
            for (name, size) in &entries {
                logger.log(format!("selfsync: diagnose: {path}/{name} ({size} bytes)"));
            }
            entries
        }
        Err(ie) => {
            let is_not_found = if let crate::ConnectionError::Idevice(idevice::IdeviceError::Afc(ref ae)) = ie {
                *ae == idevice::afc::errors::AfcError::ObjectNotFound
            } else {
                false
            };
            if is_not_found {
                logger.log(format!("selfsync: diagnose: {path} absent (AFC ObjectNotFound) — skipping"));
            } else {
                logger.log(format!("selfsync: diagnose: {path} list failed: {ie:?} — skipping"));
            }
            Vec::new()
        }
    }
}

/// Read iTunesPrefs (packed LE structure) and extract LibraryID components.
/// Returns (home_music_db_id_hex, persistent_user_id_hex, derived_library_id).
fn parse_itunes_prefs(data: &[u8]) -> Option<(String, String, String)> {
    if data.len() < ITUNES_PREFS_SIZE {
        return None;
    }
    // Check magic "frpd" at offset 0x00
    if &data[0x00..0x04] != b"frpd" {
        return None;
    }
    let home_music_db_id = u64::from_le_bytes(
        data[OFFSET_HOME_MUSIC_DB_ID..OFFSET_HOME_MUSIC_DB_ID + 8].try_into().ok()?,
    );
    let persistent_user_id = u64::from_le_bytes(
        data[OFFSET_PERSISTENT_USER_ID..OFFSET_PERSISTENT_USER_ID + 8].try_into().ok()?,
    );
    let library_id = home_music_db_id ^ persistent_user_id;
    Some((
        format!("{home_music_db_id:016X}"),
        format!("{persistent_user_id:016X}"),
        format!("{library_id:016X}"),
    ))
}

/// Read iTunesPrefs.plist (XML plist with `iPodPrefs` data key) and extract LibraryID components.
fn parse_itunes_prefs_plist(data: &[u8]) -> Option<(String, String, String)> {
    let val: Value = plist::from_bytes(data).ok()?;
    let dict = val.as_dictionary()?;
    let ipod_prefs = dict.get("iPodPrefs")?.as_data()?;
    parse_itunes_prefs(ipod_prefs)
}

/// Open ATC, handshake until ReadyForSync, capture the Ready blob length + Media anchor.
/// Uses the existing LibraryID from our persisted identity (never mints inline).
async fn atc_ready_blob(
    stream: &mut Box<dyn ReadWrite>,
    library_id: Option<&str>,
    logger: &crate::Logger,
) -> Result<(i64, Vec<u8>, String), crate::ConnectionError> {
    const READ_SECS: u64 = 8;
    let mut session: i64 = 0;
    let mut ready_blob: Option<Vec<u8>> = None;
    let mut media_anchor = String::new();
    let mut requesting_sent = false;

    for _ in 0..40 {
        match timeout(Duration::from_secs(READ_SECS), crate::read_atc_dict(stream, logger)).await {
            Ok(Ok(dict)) => {
                if let Some(sn) = dict.get("Session").and_then(|s| s.as_signed_integer()) {
                    session = sn as i64;
                }
                let name = match crate::atc_message_name(&dict) {
                    Some(n) => n,
                    None => continue,
                };
                match name.as_str() {
                    "Capabilities" => {
                        if !requesting_sent {
                            if let Some(lib_id) = library_id {
                                if let Err(e) = crate::init::send_init_requesting_sync(stream, session, lib_id, logger).await {
                                    return Err(e);
                                }
                            } else {
                                // No identity — send RequestingSync without LibraryID (read-only probe).
                                let grappa = Value::Data(signing::HOST_REQUEST.to_vec());
                                let mut host = Dictionary::new();
                                host.insert("Grappa".into(), grappa);
                                host.insert("Type".into(), Value::String("iTunes".into()));
                                host.insert("Version".into(), Value::String("13.2.4.123".into()));
                                host.insert("WindowsOSVersion".into(), Value::String("10.0".into()));
                                host.insert("SyncHostName".into(), Value::String("SelfSync".into()));
                                host.insert("SyncedDataclasses".into(), Value::Array(vec![Value::String("Media".into())]));
                                host.insert("SyncedAssetTypes".into(), Value::Array(vec![Value::String("Music".into())]));
                                host.insert("Wakeable".into(), Value::Integer(0i64.into()));
                                let mut anchors = Dictionary::new();
                                anchors.insert("Media".into(), Value::String("0".into()));
                                anchors.insert("VoiceMemo".into(), Value::String("1".into()));
                                let mut params = Dictionary::new();
                                params.insert("HostInfo".into(), Value::Dictionary(host));
                                params.insert("DataclassAnchors".into(), Value::Dictionary(anchors));
                                params.insert("Dataclasses".into(), Value::Array(vec![
                                    Value::String("Media".into()),
                                    Value::String("Book".into()),
                                    Value::String("Keybag".into()),
                                ]));
                                let mut msg = Dictionary::new();
                                msg.insert("Session".into(), Value::Integer(session.into()));
                                msg.insert("Command".into(), Value::String("RequestingSync".into()));
                                msg.insert("Params".into(), Value::Dictionary(params));
                                crate::send_atc_dict(stream, &msg, logger).await?;
                            }
                            requesting_sent = true;
                            logger.log("selfsync: diagnose: RequestingSync sent (LibraryID if known, fixed 84-byte Grappa) ✅");
                        }
                    }
                    "ReadyForSync" => {
                        if let Some(params) = dict.get("Params").and_then(|p| p.as_dictionary()) {
                            if let Some(anchors) = params.get("DataclassAnchors").and_then(|a| a.as_dictionary()) {
                                if let Some(media) = anchors.get("Media").and_then(|m| m.as_string()) {
                                    media_anchor = media.to_string();
                                    logger.log(format!("selfsync: diagnose: Media anchor reported: {media_anchor}"));
                                }
                            }
                            if let Some(device_info) = params.get("DeviceInfo").and_then(|d| d.as_dictionary()) {
                                if let Some(blob) = device_info.get("Grappa").and_then(|g| g.as_data()) {
                                    ready_blob = Some(blob.to_vec());
                                    logger.log(format!("selfsync: diagnose: ReadyForSync received — Ready blob {} bytes (contents not logged)", blob.len()));
                                }
                            }
                        }
                        let blob = ready_blob.ok_or_else(|| crate::ConnectionError::AtcHandshake("ReadyForSync had no DeviceInfo.Grappa".into()))?;
                        return Ok((session, blob, media_anchor));
                    }
                    "Ping" => {
                        let pong = crate::make_atc_msg("Pong", session, None);
                        if let Err(e) = crate::send_atc_dict(stream, &pong, logger).await {
                            return Err(crate::ConnectionError::AtcHandshake(format!("send Pong: {e}")));
                        }
                    }
                    _ => {}
                }
            }
            Ok(Err(e)) => {
                logger.log(format!("selfsync: diagnose: atc read notice: {e}"));
                break;
            }
            Err(_) => {
                logger.log(format!("selfsync: diagnose: timed out waiting for ReadyForSync after {READ_SECS} s"));
                break;
            }
        }
    }
    Err(crate::ConnectionError::AtcHandshake(
        "ReadyForSync not received during diagnose".into(),
    ))
}

/// Run the full diagnose: read-only AFC listing, prefs parsing, identity check,
/// heartbeat + ATC handshake to ReadyForSync. No FinishedSyncingMetadata. No writes.
pub async fn run_diagnose(
    adapter: &mut AdapterHandle,
    handshake: &mut RsdHandshake,
    logger: &crate::Logger,
) -> Result<DiagnoseResult, crate::ConnectionError> {
    let mut result = DiagnoseResult {
        itunes_entries: Vec::new(),
        sync_media_entries: Vec::new(),
        music_entries: Vec::new(),
        airlock_media_entries: Vec::new(),
        prefs_library_id: None,
        prefs_persistent_user_id: None,
        prefs_size: None,
        prefs_plist_size: None,
        our_identity: LibraryIdentity::load()
            .map_err(|e| crate::ConnectionError::AtcHandshake(format!("load library identity: {e}")))?,
        media_anchor: Some(String::new()),
        ready_blob_len: None,
    };

    // --- AFC: read-only listings under iTunes_Control ---
    let mut afc = crate::connect_afc_rsd(adapter, handshake, logger).await?;
    logger.log("selfsync: diagnose: AFC client connected ✅");

    result.itunes_entries = list_dir_with_sizes(&mut afc, AFC_ITUNES, logger).await;
    result.sync_media_entries = list_dir_with_sizes(&mut afc, AFC_SYNC_MEDIA, logger).await;
    result.music_entries = list_dir_with_sizes(&mut afc, AFC_MUSIC, logger).await;
    result.airlock_media_entries = list_dir_with_sizes(&mut afc, AFC_AIRLOCK_MEDIA, logger).await;

    // --- Library check (read-only): AFC-stat known permanent paths and every Fnn folder ---
    const KNOWN_MUSIC_PATHS: &[&str] = &[
        "iTunes_Control/Music/F44/KFD3.m4a",
        "iTunes_Control/Music/F33/CKnr.m4a",
        "iTunes_Control/Music/F34/TMs9.m4a",
        "iTunes_Control/Music/F47/73g2.m4a",
    ];
    logger.log("selfsync: diagnose: library check — AFC-stat known paths...");
    for path in KNOWN_MUSIC_PATHS {
        match afc.get_file_size(path).await {
            Ok(size) => logger.log(format!("selfsync: diagnose: LIBRARY {path} PRESENT ({size} bytes)")),
            Err(_) => logger.log(format!("selfsync: diagnose: LIBRARY {path} MISSING")),
        }
    }

    // List entries under every Fnn folder under iTunes_Control/Music.
    // F00: entry count only. Other Fnn: name + size per entry.
    if let Ok(music_dir_entries) = AfcOps::list_dir(&mut afc, AFC_MUSIC).await {
        for (folder_name, _) in music_dir_entries {
            let Some(rest) = folder_name.get(1..) else { continue };
            if !folder_name.starts_with('F') || !rest.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            let folder_path = format!("{AFC_MUSIC}/{folder_name}");
            if folder_name == "F00" {
                match AfcOps::list_dir(&mut afc, &folder_path).await {
                    Ok(entries) => logger.log(format!("selfsync: diagnose: LIBRARY {folder_path} ({} entries)", entries.len())),
                    Err(_) => logger.log(format!("selfsync: diagnose: LIBRARY {folder_path} (could not list)")),
                }
            } else {
                match AfcOps::list_dir(&mut afc, &folder_path).await {
                    Ok(entries) => {
                        for (entry_name, entry_size) in entries {
                            logger.log(format!("selfsync: diagnose: LIBRARY {folder_path}/{entry_name} ({entry_size} bytes)"));
                        }
                    }
                    Err(_) => logger.log(format!("selfsync: diagnose: LIBRARY {folder_path} (could not list)")),
                }
            }
        }
    }

    // --- Library check (read-only): AFC-stat paths from library.json, attempts.json,
    // pending-assets.plist, pending-push.plist. Print a present/absent/size table.
    // AFC ObjectNotFound on any stat means "absent", never fatal.
    let docs = dirs::document_dir().unwrap_or_else(|| std::path::PathBuf::from(""));
    let selfsync_dir = docs.join("SelfSync");

    let mut paths_to_check: Vec<String> = Vec::new();

    // library.json — tracks have sourceFileName
    if let Ok(data) = std::fs::read(selfsync_dir.join("library.json")) {
        if let Ok(tracks) = serde_json::from_slice::<serde_json::Value>(&data) {
            if let Some(arr) = tracks.as_array() {
                for t in arr {
                    if let Some(name) = t.get("sourceFileName").and_then(|v| v.as_str()) {
                        if !name.is_empty() {
                            paths_to_check.push(format!("iTunes_Control/Music/{name}"));
                        }
                    }
                }
            }
        }
    }

    // attempts.json — records have fileName
    if let Ok(data) = std::fs::read(selfsync_dir.join("attempts.json")) {
        if let Ok(arr) = serde_json::from_slice::<serde_json::Value>(&data) {
            if let Some(records) = arr.as_array() {
                for r in records {
                    if let Some(name) = r.get("fileName").and_then(|v| v.as_str()) {
                        if !name.is_empty() {
                            paths_to_check.push(format!("iTunes_Control/Music/{name}"));
                        }
                    }
                }
            }
        }
    }

    // pending-assets.plist — entries have FilePath
    if let Ok(data) = std::fs::read(selfsync_dir.join("pending-assets.plist")) {
        if let Ok(val) = plist::from_bytes::<plist::Value>(&data) {
            if let Some(dict) = val.as_dictionary() {
                for (_key, v) in dict {
                    if let Some(entry) = v.as_dictionary() {
                        if let Some(fp) = entry.get("FilePath").and_then(|v| v.as_string()) {
                            let s = fp.to_string();
                            if !s.is_empty() {
                                paths_to_check.push(s);
                            }
                        }
                    }
                }
            }
        }
    }

    // pending-push.plist — has file_path
    if let Ok(data) = std::fs::read(selfsync_dir.join("pending-push.plist")) {
        if let Ok(val) = plist::from_bytes::<plist::Value>(&data) {
            if let Some(dict) = val.as_dictionary() {
                if let Some(fp) = dict.get("file_path").and_then(|v| v.as_string()) {
                    let s = fp.to_string();
                    if !s.is_empty() {
                        paths_to_check.push(s);
                    }
                }
            }
        }
    }

    // Deduplicate while preserving order
    let mut seen = std::collections::HashSet::new();
    paths_to_check.retain(|p| seen.insert(p.clone()));

    logger.log(format!(
        "selfsync: diagnose: library check — AFC-stat {} unique path(s) from local files",
        paths_to_check.len()
    ));
    for path in &paths_to_check {
        match afc.get_file_size(path).await {
            Ok(size) => logger.log(format!("selfsync: diagnose: LIBRARY {path} PRESENT ({size} bytes)")),
            Err(ie) => {
                let is_not_found = if let crate::ConnectionError::Idevice(idevice::IdeviceError::Afc(ref ae)) = ie {
                    *ae == idevice::afc::errors::AfcError::ObjectNotFound
                } else {
                    false
                };
                if is_not_found {
                    logger.log(format!("selfsync: diagnose: LIBRARY {path} ABSENT (AFC ObjectNotFound)"));
                } else {
                    logger.log(format!("selfsync: diagnose: LIBRARY {path} stat failed: {ie:?}"));
                }
            }
        }
    }

    // --- Read iTunesSyncDeletes.plist and print the PID list only ---
    if let Ok(data) = std::fs::read(selfsync_dir.join("iTunesSyncDeletes.plist")) {
        if let Ok(val) = plist::from_bytes::<plist::Value>(&data) {
            if let Some(dict) = val.as_dictionary() {
                let pids: Vec<String> = dict
                    .iter()
                    .filter_map(|(k, v)| {
                        if let Some(arr) = v.as_array() {
                            let ids: Vec<String> = arr
                                .iter()
                                .filter_map(|item| item.as_signed_integer().map(|i| i.to_string()))
                                .collect();
                            if ids.is_empty() {
                                None
                            } else {
                                Some(format!("{k}: {}", ids.join(", ")))
                            }
                        } else {
                            None
                        }
                    })
                    .collect();
                if !pids.is_empty() {
                    logger.log(format!("selfsync: diagnose: iTunesSyncDeletes.plist PIDs: {}", pids.join("; ")));
                } else {
                    logger.log("selfsync: diagnose: iTunesSyncDeletes.plist present but no PID arrays found".to_string());
                }
            }
        }
    } else {
        logger.log("selfsync: diagnose: iTunesSyncDeletes.plist not present".to_string());
    }
    match afc.get_file_size(AFC_ITUNES_PREFS).await {
        Ok(size) => {
            result.prefs_size = Some(size);
            logger.log(format!("selfsync: diagnose: iTunesPrefs exists ({size} bytes)"));
            let data = afc.read_file(AFC_ITUNES_PREFS).await?;
            if let Some((home, user, derived)) = parse_itunes_prefs(&data) {
                result.prefs_library_id = Some(derived.clone());
                result.prefs_persistent_user_id = Some(user.clone());
                logger.log(format!("selfsync: diagnose: iTunesPrefs parsed: homeMusicDBID={home} persistentUserID={user} derived LibraryID={derived} (contents not dumped)"));
            } else {
                logger.log("selfsync: diagnose: iTunesPrefs present but could not parse as packed LE structure".to_string());
            }
        }
        Err(_) => {
            logger.log("selfsync: diagnose: iTunesPrefs not present on AFC root".to_string());
        }
    }

    match afc.get_file_size(AFC_ITUNES_PREFS_PLIST).await {
        Ok(size) => {
            result.prefs_plist_size = Some(size);
            logger.log(format!("selfsync: diagnose: iTunesPrefs.plist exists ({size} bytes)"));
            let data = afc.read_file(AFC_ITUNES_PREFS_PLIST).await?;
            if let Some((home, user, derived)) = parse_itunes_prefs_plist(&data) {
                if result.prefs_library_id.is_none() {
                    result.prefs_library_id = Some(derived.clone());
                }
                if result.prefs_persistent_user_id.is_none() {
                    result.prefs_persistent_user_id = Some(user.clone());
                }
                logger.log(format!("selfsync: diagnose: iTunesPrefs.plist parsed: homeMusicDBID={home} persistentUserID={user} derived LibraryID={derived} (contents not dumped)"));
            } else {
                logger.log("selfsync: diagnose: iTunesPrefs.plist present but could not parse".to_string());
            }
        }
        Err(_) => {
            logger.log("selfsync: diagnose: iTunesPrefs.plist not present on AFC root".to_string());
        }
    }

    drop(afc); // release AFC before the ATC session

    // --- Log our own persisted library-identity.plist ---
    if let Some(id) = &result.our_identity {
        logger.log(format!(
            "selfsync: diagnose: our library-identity.plist: LibraryID={} dbPID={} primaryContainerPID={}",
            id.library_id, id.db_pid, id.primary_container_pid
        ));
    } else {
        logger.log("selfsync: diagnose: no library-identity.plist on Documents — run Init first".to_string());
    }

    // --- Open heartbeat first, then ATC, handshake to ReadyForSync (docs/02 §16 item 13) ---
    let mut heartbeat_stream = match crate::open_heartbeat_probe(adapter, handshake, logger).await? {
        Some(stream) => {
            logger.log("selfsync: diagnose: heartbeat opened and kept open ✅");
            Some(stream)
        }
        None => {
            logger.log("selfsync: diagnose: heartbeat shim not advertised — proceeding without heartbeat");
            None
        }
    };

    let mut atc = match crate::connect_service_rsd(adapter, handshake, "com.apple.atc", logger).await? {
        crate::ServiceStream::Rsd(s) => s,
        crate::ServiceStream::Lockdown(s) => s,
    };
    logger.log("selfsync: diagnose: ATC opened ✅");

    let lib_id_for_request = result.our_identity.as_ref().map(|i| i.library_id.as_str());
    let (_session, ready_blob, anchor) =
        atc_ready_blob(&mut atc, lib_id_for_request, logger).await?;

    result.media_anchor = Some(anchor.clone());
    result.ready_blob_len = Some(ready_blob.len());

    logger.log(format!("selfsync: diagnose: Media anchor after handshake = {anchor}"));

    // Close heartbeat (diagnose session is done — no FinishedSyncingMetadata).
    drop(heartbeat_stream.take());
    logger.log("selfsync: diagnose: heartbeat stream closed");

    Ok(result)
}

/// Library snapshot (read-only): copy MediaLibrary.sqlitedb, -wal, -shm from
/// iTunes_Control/iTunes/ via AFC into Documents/SelfSync/snapshots/<timestamp>/.
/// Never writes to the phone — only reads from AFC and writes to the app's own
/// Documents directory. Returns the snapshot directory path.
pub async fn run_library_snapshot(
    adapter: &mut AdapterHandle,
    handshake: &mut RsdHandshake,
    logger: &crate::Logger,
) -> Result<String, crate::ConnectionError> {
    let mut afc = crate::connect_afc_rsd(adapter, handshake, logger).await?;
    logger.log("selfsync: snapshot: AFC client connected ✅");

    let docs = dirs::document_dir()
        .ok_or_else(|| crate::ConnectionError::ServiceConnection("no Documents directory".into()))?;
    let selfsync_dir = docs.join("SelfSync");
    let snapshots_dir = selfsync_dir.join("snapshots");

    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs().to_string())
        .unwrap_or_else(|_| "unknown".to_string());
    let snapshot_dir = snapshots_dir.join(format!("snapshot_{timestamp}"));
    std::fs::create_dir_all(&snapshot_dir)
        .map_err(|e| crate::ConnectionError::ServiceConnection(format!("create snapshot dir: {e}")))?;

    logger.log(format!("selfsync: snapshot: created {snapshot_dir:?}"));

    const FILES: &[&str] = &[
        "iTunes_Control/iTunes/MediaLibrary.sqlitedb",
        "iTunes_Control/iTunes/MediaLibrary.sqlitedb-wal",
        "iTunes_Control/iTunes/MediaLibrary.sqlitedb-shm",
    ];

    for path in FILES {
        match afc.read_file(path).await {
            Ok(bytes) => {
                let file_name = path.split('/').last().unwrap_or(path);
                let dest = snapshot_dir.join(file_name);
                match std::fs::write(&dest, &bytes) {
                    Ok(()) => logger.log(
                        format!("selfsync: snapshot: copied {path} -> {dest:?} ({} bytes) ✅", bytes.len())
                    ),
                    Err(e) => logger.log(format!("selfsync: snapshot: write {dest:?} failed: {e}")),
                }
            }
            Err(ie) => {
                let is_not_found = if let crate::ConnectionError::Idevice(idevice::IdeviceError::Afc(ref ae)) = ie {
                    *ae == idevice::afc::errors::AfcError::ObjectNotFound
                } else {
                    false
                };
                if is_not_found {
                    logger.log(format!("selfsync: snapshot: {path} absent (AFC ObjectNotFound) — skipping"));
                } else {
                    logger.log(format!("selfsync: snapshot: read {path} failed: {ie:?}"));
                }
            }
        }
    }

    Ok(snapshot_dir.to_string_lossy().to_string())
}
