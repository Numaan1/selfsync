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
const AFC_ITUNES_SYNC_DELETES: &str = "iTunes_Control/iTunes/iTunesSyncDeletes.plist";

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

/// True when a string looks like a signed/unsigned decimal track or asset PID.
fn is_numeric_pid(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty() && t.strip_prefix('-').unwrap_or(t).chars().all(|c| c.is_ascii_digit())
}

/// Extract a PID-looking string from a plist scalar (integer or decimal string).
fn pid_string_from_value(v: &Value) -> Option<String> {
    if let Some(s) = v.as_string() {
        let t = s.trim();
        if is_numeric_pid(t) {
            return Some(t.to_string());
        }
        if let Some((_, rest)) = t.rsplit_once(':') {
            let r = rest.trim();
            if is_numeric_pid(r) {
                return Some(r.to_string());
            }
        }
        None
    } else if let Some(i) = v.as_signed_integer() {
        Some(i.to_string())
    } else if let Some(u) = v.as_unsigned_integer() {
        Some(u.to_string())
    } else {
        None
    }
}

/// Collect PIDs from iTunesSyncDeletes.plist without printing its contents.
/// The phone writes a dictionary keyed by the deleted track's persistentID
/// (docs/09 §6.5); also accepts arrays or entries carrying a persistentID key.
fn collect_sync_delete_pids(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Dictionary(dict) => {
            for (key, val) in dict {
                if is_numeric_pid(key) {
                    out.push(key.trim().to_string());
                }
                match val {
                    Value::Array(items) => {
                        for item in items {
                            if let Some(p) = pid_string_from_value(item) {
                                out.push(p);
                            } else if let Value::Dictionary(d) = item {
                                for k in ["persistentID", "PersistentID", "PID", "TrackPID", "track_pid"] {
                                    if let Some(p) = d.get(k).and_then(pid_string_from_value) {
                                        out.push(p);
                                    }
                                }
                            }
                        }
                    }
                    Value::Dictionary(d) => {
                        for k in ["persistentID", "PersistentID", "PID", "TrackPID", "track_pid"] {
                            if let Some(p) = d.get(k).and_then(pid_string_from_value) {
                                out.push(p);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                if let Some(p) = pid_string_from_value(item) {
                    out.push(p);
                } else if matches!(item, Value::Dictionary(_) | Value::Array(_)) {
                    collect_sync_delete_pids(item, out);
                }
            }
        }
        _ => {
            if let Some(p) = pid_string_from_value(value) {
                out.push(p);
            }
        }
    }
}

/// Phone paths are inspected over AFC; everything else is an app-sandbox path
/// (relative to Documents unless absolute) and is checked with local std::fs.
fn is_phone_path(path: &str) -> bool {
    let t = path.trim().trim_start_matches('/');
    t.starts_with("iTunes_Control/") || t.starts_with("Airlock/")
}

/// Candidate local paths for a sandbox-relative path stored by SelfSync.
fn local_path_candidates(
    docs: &std::path::Path,
    path: &str,
) -> Vec<std::path::PathBuf> {
    let p = std::path::Path::new(path);
    if p.is_absolute() {
        return vec![p.to_path_buf()];
    }
    let mut out = Vec::new();
    if let Some(stripped) = path.strip_prefix("Documents/") {
        out.push(docs.join(stripped));
    }
    out.push(docs.join(p));
    if let Some(stripped) = path.strip_prefix("SelfSync/") {
        out.push(docs.join("SelfSync").join(stripped));
    }
    out
}

/// Find matching library.json track for a deleted PID: returns (title, sourceFileName).
fn library_match_for_pid(library: Option<&serde_json::Value>, pid: &str) -> Option<(String, String)> {
    let arr = library?.as_array()?;
    for t in arr {
        let track_pid = t.get("trackPID").and_then(|v| v.as_i64()).map(|n| n.to_string());
        let asset_id = t.get("assetID").and_then(|v| v.as_str()).map(|s| s.to_string());
        if track_pid.as_deref() == Some(pid) || asset_id.as_deref() == Some(pid) {
            let title = t.get("title").and_then(|v| v.as_str()).unwrap_or("?").to_string();
            let file_name = t.get("sourceFileName").and_then(|v| v.as_str()).unwrap_or("").to_string();
            return Some((title, file_name));
        }
    }
    None
}

/// Find matching pending-assets entry for a deleted PID: returns (asset key, FilePath).
fn pending_match_for_pid(pending: Option<&plist::Value>, pid: &str) -> Option<(String, String)> {
    let dict = pending?.as_dictionary()?;
    for (key, v) in dict {
        let d = v.as_dictionary()?;
        let track_pid = d.get("TrackPID").and_then(|x| x.as_signed_integer()).map(|n| n.to_string());
        let asset_id = d.get("AssetID").and_then(|x| x.as_string()).map(|s| s.to_string());
        if key == pid || track_pid.as_deref() == Some(pid) || asset_id.as_deref() == Some(pid) {
            let file_path = d.get("FilePath").and_then(|x| x.as_string()).unwrap_or("").to_string();
            return Some((key.clone(), file_path));
        }
    }
    None
}

/// attempts.json has no PID field; match records by title (or file basename).
fn attempts_matches(
    attempts: Option<&serde_json::Value>,
    title: Option<&str>,
    file_name: Option<&str>,
) -> Option<Vec<String>> {
    let arr = attempts?.as_array()?;
    let base = file_name
        .and_then(|f| std::path::Path::new(f).file_name())
        .and_then(|s| s.to_str());
    let mut matches = Vec::new();
    for r in arr {
        let r_title = r.get("title").and_then(|v| v.as_str());
        let r_file = r.get("fileName").and_then(|v| v.as_str());
        let title_hit = title.is_some() && r_title == title;
        let base_hit = base.is_some() && r_file == base;
        if title_hit || base_hit {
            let status = r.get("status").and_then(|v| v.as_str()).unwrap_or("?");
            let t = r_title.unwrap_or("?");
            matches.push(format!("{t} ({status})"));
        }
    }
    Some(matches)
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

    // --- Library check (read-only): paths from our local files, split by location.
    // Phone paths (iTunes_Control/..., Airlock/...) are statted via AFC (absent is
    // never fatal). Sandbox paths (e.g. SelfSync/Converted/...) are checked with
    // local std::fs and labelled LOCAL — never statted on the phone.
    let docs = dirs::document_dir().unwrap_or_else(|| std::path::PathBuf::from(""));
    let selfsync_dir = docs.join("SelfSync");

    let library_val: Option<serde_json::Value> = std::fs::read(selfsync_dir.join("library.json"))
        .ok()
        .and_then(|d| serde_json::from_slice(&d).ok());
    let attempts_val: Option<serde_json::Value> = std::fs::read(selfsync_dir.join("attempts.json"))
        .ok()
        .and_then(|d| serde_json::from_slice(&d).ok());
    let pending_assets_val: Option<plist::Value> = std::fs::read(selfsync_dir.join("pending-assets.plist"))
        .ok()
        .and_then(|d| plist::from_bytes::<plist::Value>(&d).ok());
    let pending_push_val: Option<plist::Value> = std::fs::read(selfsync_dir.join("pending-push.plist"))
        .ok()
        .and_then(|d| plist::from_bytes::<plist::Value>(&d).ok());

    let mut targets: Vec<(String, &'static str)> = Vec::new();

    // library.json — sourceFileName is the originally picked local file name
    if let Some(arr) = library_val.as_ref().and_then(|v| v.as_array()) {
        for t in arr {
            if let Some(name) = t.get("sourceFileName").and_then(|v| v.as_str()) {
                if !name.is_empty() {
                    targets.push((name.to_string(), "library.json"));
                }
            }
        }
    }

    // attempts.json — fileName is the originally picked local file name
    if let Some(records) = attempts_val.as_ref().and_then(|v| v.as_array()) {
        for r in records {
            if let Some(name) = r.get("fileName").and_then(|v| v.as_str()) {
                if !name.is_empty() {
                    targets.push((name.to_string(), "attempts.json"));
                }
            }
        }
    }

    // pending-assets.plist — FilePath is local; AssetPath (when set) is on the phone
    if let Some(dict) = pending_assets_val.as_ref().and_then(|v| v.as_dictionary()) {
        for (_key, v) in dict {
            if let Some(entry) = v.as_dictionary() {
                if let Some(fp) = entry.get("FilePath").and_then(|v| v.as_string()) {
                    if !fp.is_empty() {
                        targets.push((fp.to_string(), "pending-assets.plist FilePath"));
                    }
                }
                if let Some(ap) = entry.get("AssetPath").and_then(|v| v.as_string()) {
                    if !ap.is_empty() {
                        targets.push((ap.to_string(), "pending-assets.plist AssetPath"));
                    }
                }
            }
        }
    }

    // pending-push.plist — FilePath is local (key is "FilePath", not "file_path")
    if let Some(dict) = pending_push_val.as_ref().and_then(|v| v.as_dictionary()) {
        if let Some(fp) = dict.get("FilePath").and_then(|v| v.as_string()) {
            if !fp.is_empty() {
                targets.push((fp.to_string(), "pending-push.plist FilePath"));
            }
        }
    }

    // Deduplicate by path while preserving order
    let mut unique_targets: Vec<(String, &'static str)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (path, source) in targets {
        if seen.insert(path.clone()) {
            unique_targets.push((path, source));
        }
    }
    let phone_count = unique_targets.iter().filter(|(p, _)| is_phone_path(p)).count();
    let local_count = unique_targets.len().saturating_sub(phone_count);
    logger.log(format!(
        "selfsync: diagnose: library check — {} path(s) from local files ({} LOCAL via std::fs, {} PHONE via AFC)",
        unique_targets.len(),
        local_count,
        phone_count
    ));
    for (path, source) in &unique_targets {
        if is_phone_path(path) {
            match afc.get_file_size(path).await {
                Ok(size) => logger.log(format!(
                    "selfsync: diagnose: LIBRARY [PHONE] {path} PRESENT ({size} bytes) — from {source}"
                )),
                Err(ie) => {
                    let is_not_found = if let crate::ConnectionError::Idevice(idevice::IdeviceError::Afc(ref ae)) = ie {
                        *ae == idevice::afc::errors::AfcError::ObjectNotFound
                    } else {
                        false
                    };
                    if is_not_found {
                        logger.log(format!(
                            "selfsync: diagnose: LIBRARY [PHONE] {path} ABSENT (AFC ObjectNotFound) — from {source}"
                        ));
                    } else {
                        logger.log(format!(
                            "selfsync: diagnose: LIBRARY [PHONE] {path} stat failed: {ie:?} — from {source}"
                        ));
                    }
                }
            }
        } else {
            let candidates = local_path_candidates(&docs, path);
            let found = candidates
                .iter()
                .find_map(|c| std::fs::metadata(c).ok().map(|m| (c.clone(), m.len())));
            match found {
                Some((resolved, size)) => logger.log(format!(
                    "selfsync: diagnose: LIBRARY [LOCAL] {path} PRESENT ({size} bytes) at {} — from {source}",
                    resolved.display()
                )),
                None => logger.log(format!(
                    "selfsync: diagnose: LIBRARY [LOCAL] {path} MISSING (checked {}) — from {source}",
                    candidates
                        .iter()
                        .map(|c| c.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                )),
            }
        }
    }

    // --- Read iTunesSyncDeletes.plist from the phone (AFC) and print its PIDs only,
    // mapping each PID to our local library.json / pending-assets.plist / attempts.json. ---
    logger.log(format!("selfsync: diagnose: reading {AFC_ITUNES_SYNC_DELETES} over AFC..."));
    match afc.get_file_size(AFC_ITUNES_SYNC_DELETES).await {
        Ok(size) => {
            logger.log(format!(
                "selfsync: diagnose: iTunesSyncDeletes.plist present on phone at {AFC_ITUNES_SYNC_DELETES} ({size} bytes)"
            ));
            match afc.read_file(AFC_ITUNES_SYNC_DELETES).await {
                Ok(data) => match plist::from_bytes::<plist::Value>(&data) {
                    Ok(val) => {
                        let mut pids: Vec<String> = Vec::new();
                        collect_sync_delete_pids(&val, &mut pids);
                        let mut seen_pids = std::collections::HashSet::new();
                        pids.retain(|p| seen_pids.insert(p.clone()));
                        if pids.is_empty() {
                            logger.log(
                                "selfsync: diagnose: iTunesSyncDeletes.plist PIDs: (none — empty or no PID entries)".to_string(),
                            );
                        } else {
                            logger.log(format!(
                                "selfsync: diagnose: iTunesSyncDeletes.plist PIDs: {}",
                                pids.join(", ")
                            ));
                            for pid in &pids {
                                let lib_match = library_match_for_pid(library_val.as_ref(), pid);
                                let pend_match = pending_match_for_pid(pending_assets_val.as_ref(), pid);
                                let lib_desc = match &lib_match {
                                    Some((title, file)) => format!("track \"{title}\" (sourceFileName={file})"),
                                    None => "no match".to_string(),
                                };
                                let pend_desc = match &pend_match {
                                    Some((key, file)) => format!("entry {key} (FilePath={file})"),
                                    None => "no match".to_string(),
                                };
                                let title = lib_match.as_ref().map(|(t, _)| t.as_str());
                                let file_name = pend_match
                                    .as_ref()
                                    .map(|(_, f)| f.as_str())
                                    .or_else(|| lib_match.as_ref().map(|(_, f)| f.as_str()));
                                let attempts_desc = match attempts_matches(attempts_val.as_ref(), title, file_name) {
                                    Some(hits) if !hits.is_empty() => {
                                        format!("{} matching record(s): {}", hits.len(), hits.join("; "))
                                    }
                                    Some(_) => "no matching title/fileName (attempts.json has no PID field)".to_string(),
                                    None => "attempts.json unavailable".to_string(),
                                };
                                logger.log(format!(
                                    "selfsync: diagnose: deleted PID {pid} -> library.json: {lib_desc}; pending-assets.plist: {pend_desc}; attempts.json: {attempts_desc}"
                                ));
                            }
                        }
                    }
                    Err(e) => logger.log(format!(
                        "selfsync: diagnose: iTunesSyncDeletes.plist PIDs: (could not parse plist: {e})"
                    )),
                },
                Err(ie) => logger.log(format!(
                    "selfsync: diagnose: iTunesSyncDeletes.plist read failed: {ie:?}"
                )),
            }
        }
        Err(ie) => {
            let is_not_found = if let crate::ConnectionError::Idevice(idevice::IdeviceError::Afc(ref ae)) = ie {
                *ae == idevice::afc::errors::AfcError::ObjectNotFound
            } else {
                false
            };
            if is_not_found {
                logger.log(format!(
                    "selfsync: diagnose: iTunesSyncDeletes.plist ABSENT on phone at {AFC_ITUNES_SYNC_DELETES} (AFC ObjectNotFound)"
                ));
            } else {
                logger.log(format!(
                    "selfsync: diagnose: iTunesSyncDeletes.plist stat failed at {AFC_ITUNES_SYNC_DELETES}: {ie:?}"
                ));
            }
        }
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

    let mut db_copied = false;
    for path in FILES {
        match afc.read_file(path).await {
            Ok(bytes) => {
                let file_name = path.split('/').last().unwrap_or(path);
                let dest = snapshot_dir.join(file_name);
                match std::fs::write(&dest, &bytes) {
                    Ok(()) => {
                        if *path == FILES[0] {
                            db_copied = true;
                        }
                        logger.log(
                            format!("selfsync: snapshot: copied {path} -> {dest:?} ({} bytes) ✅", bytes.len())
                        )
                    }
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

    // Open the COPY read-only and report known-PID row/title/path/flags and
    // file existence (AFC stat, read-only). The phone is never touched here.
    if db_copied {
        let db_path = snapshot_dir.join("MediaLibrary.sqlitedb");
        inspect_library_snapshot(&db_path, &selfsync_dir, &mut afc, logger).await;
    } else {
        logger.log("selfsync: snapshot: MediaLibrary.sqlitedb not copied — skipping database report".to_string());
    }

    Ok(snapshot_dir.to_string_lossy().to_string())
}

/// Collect our known phone track PIDs from local SelfSync files (read-only).
fn collect_known_pids(selfsync_dir: &std::path::Path) -> Vec<i64> {
    let mut pids = std::collections::BTreeSet::new();
    fn push_pid_value(v: &serde_json::Value, pids: &mut std::collections::BTreeSet<i64>) {
        if let Some(i) = v.as_i64() {
            pids.insert(i);
        } else if let Some(u) = v.as_u64() {
            pids.insert(u as i64);
        } else if let Some(s) = v.as_str() {
            if let Ok(i) = s.trim().parse::<i64>() {
                pids.insert(i);
            }
        }
    }
    fn push_plist_pid(v: Option<&plist::Value>, pids: &mut std::collections::BTreeSet<i64>) {
        if let Some(val) = v {
            if let Some(i) = val.as_signed_integer() {
                pids.insert(i);
            } else if let Some(u) = val.as_unsigned_integer() {
                pids.insert(u as i64);
            } else if let Some(s) = val.as_string() {
                if let Ok(i) = s.trim().parse::<i64>() {
                    pids.insert(i);
                }
            }
        }
    }

    // library.json — tracks have trackPID
    if let Ok(data) = std::fs::read(selfsync_dir.join("library.json")) {
        if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&data) {
            if let Some(arr) = v.as_array() {
                for t in arr {
                    if let Some(v) = t.get("trackPID") {
                        push_pid_value(v, &mut pids);
                    }
                }
            }
        }
    }
    // pending-assets.plist — entries have TrackPID
    if let Ok(data) = std::fs::read(selfsync_dir.join("pending-assets.plist")) {
        if let Ok(val) = plist::from_bytes::<plist::Value>(&data) {
            if let Some(dict) = val.as_dictionary() {
                for (_k, v) in dict {
                    if let Some(entry) = v.as_dictionary() {
                        push_plist_pid(entry.get("TrackPID"), &mut pids);
                    }
                }
            }
        }
    }
    // pending-push.plist — entry has TrackPID
    if let Ok(data) = std::fs::read(selfsync_dir.join("pending-push.plist")) {
        if let Ok(val) = plist::from_bytes::<plist::Value>(&data) {
            if let Some(dict) = val.as_dictionary() {
                push_plist_pid(dict.get("TrackPID"), &mut pids);
            }
        }
    }
    pids.into_iter().collect()
}

fn table_columns(conn: &rusqlite::Connection, table: &str) -> Vec<String> {
    let sql = format!("PRAGMA table_info(\"{}\")", table.replace('"', "\"\""));
    let mut cols = Vec::new();
    if let Ok(mut stmt) = conn.prepare(&sql) {
        if let Ok(mut rows) = stmt.query([]) {
            while let Ok(Some(row)) = rows.next() {
                if let Ok(name) = row.get::<_, String>(1) {
                    cols.push(name);
                }
            }
        }
    }
    cols
}

fn value_to_string(v: rusqlite::types::ValueRef<'_>) -> String {
    use rusqlite::types::ValueRef;
    match v {
        ValueRef::Null => "NULL".to_string(),
        ValueRef::Integer(i) => i.to_string(),
        ValueRef::Real(f) => f.to_string(),
        ValueRef::Text(t) => String::from_utf8_lossy(t).to_string(),
        ValueRef::Blob(b) => format!("<blob {} bytes>", b.len()),
    }
}

struct SnapshotPidRow {
    pid: i64,
    store_row: bool,
    item_found: bool,
    title: Option<String>,
    location: Option<String>,
    base_path: Option<String>,
    base_location_id: Option<i64>,
    file_size: Option<i64>,
    flags_found: bool,
    flags: Vec<(String, String)>,
    note: Option<String>,
}

/// Open the snapshot copy read-only and report schema + per-known-PID rows.
async fn inspect_library_snapshot<A: AfcOps>(
    db_path: &std::path::Path,
    selfsync_dir: &std::path::Path,
    afc: &mut A,
    logger: &crate::Logger,
) {
    use rusqlite::{Connection, OpenFlags};

    let pids = collect_known_pids(selfsync_dir);
    logger.log(format!(
        "selfsync: snapshot: database report — {} known PID(s) from local SelfSync files (read-only COPY)",
        pids.len()
    ));
    logger.log(format!(
        "selfsync: snapshot: known PIDs: {}",
        if pids.is_empty() {
            "(none)".to_string()
        } else {
            pids.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(", ")
        }
    ));

    // Open the copied file read-only. Fall back to immutable=1 URI if WAL
    // recovery needs write access the read-only connection refuses.
    let read_only_flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let (conn, open_mode) = match Connection::open_with_flags(db_path, read_only_flags) {
        Ok(c) => (c, "read-only flags"),
        Err(first_err) => {
            let uri = format!(
                "file:{}?immutable=1",
                db_path
                    .to_string_lossy()
                    .replace('%', "%25")
                    .replace('?', "%3f")
                    .replace('#', "%23")
            );
            match Connection::open_with_flags(
                uri,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            ) {
                Ok(c) => (c, "read-only immutable=1 URI"),
                Err(second_err) => {
                    logger.log(format!(
                        "selfsync: snapshot: could not open COPY read-only: {first_err}; fallback: {second_err}"
                    ));
                    return;
                }
            }
        }
    };

    logger.log(format!("selfsync: snapshot: opened COPY read-only ({open_mode}): {db_path:?}"));

    let user_version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap_or(-1);
    let tables: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
        .and_then(|mut stmt| {
            let names = stmt
                .query_map([], |r| r.get::<_, String>(0))?
                .filter_map(|r| r.ok())
                .collect::<Vec<_>>();
            Ok(names)
        })
        .unwrap_or_default();
    logger.log(format!(
        "selfsync: snapshot: schema user_version={user_version}; {} table(s): {}",
        tables.len(),
        tables.join(", ")
    ));

    let schema_tables = ["item", "item_extra", "item_store", "item_state", "base_location"];
    let mut schema: std::collections::BTreeMap<String, Vec<String>> = std::collections::BTreeMap::new();
    for t in schema_tables {
        let cols = table_columns(&conn, t);
        if cols.is_empty() {
            logger.log(format!("selfsync: snapshot: schema table '{t}' MISSING or unreadable"));
        }
        schema.insert(t.to_string(), cols);
    }
    let has_col = |table: &str, col: &str| -> bool {
        schema
            .get(table)
            .map(|cols| cols.iter().any(|c| c.eq_ignore_ascii_case(col)))
            .unwrap_or(false)
    };
    let required: &[(&str, &str)] = &[
        ("item", "item_pid"),
        ("item", "base_location_id"),
        ("item_extra", "title"),
        ("item_extra", "location"),
        ("item_store", "item_pid"),
        ("item_store", "sync_id"),
        ("item_state", "is_placeholder"),
        ("item_state", "is_library_added"),
        ("item_state", "has_non_purgeable_asset"),
        ("base_location", "base_location_id"),
        ("base_location", "path"),
    ];
    let missing: Vec<String> = required
        .iter()
        .filter(|(t, c)| !has_col(t, c))
        .map(|(t, c)| format!("{t}.{c}"))
        .collect();
    let schema_ok = missing.is_empty();
    if schema_ok {
        logger.log("selfsync: snapshot: schema has all expected item tables/columns".to_string());
    } else {
        logger.log(format!(
            "selfsync: snapshot: SCHEMA UNCLEAR — missing expected column(s): {} (dumping item table columns)",
            missing.join(", ")
        ));
    }
    // Always log the item-related schema compactly; this is the schema
    // reference when a column/flag is unclear.
    for t in schema_tables {
        if let Some(cols) = schema.get(t) {
            if !cols.is_empty() {
                logger.log(format!("selfsync: snapshot: schema {t}({})", cols.join(", ")));
            }
        }
    }

    let mut rows_out: Vec<SnapshotPidRow> = Vec::new();
    if schema_ok {
        // Flag columns present in item_state (candidates plus any keep_local/restore columns).
        let flag_cols: Vec<String> = schema
            .get("item_state")
            .map(|cols| {
                cols.iter()
                    .filter(|c| {
                        let lc = c.to_ascii_lowercase();
                        matches!(
                            lc.as_str(),
                            "is_placeholder"
                                | "is_library_added"
                                | "has_non_purgeable_asset"
                                | "is_protected"
                                | "keep_local"
                                | "needs_restore"
                                | "media_type"
                                | "is_supported_type"
                                | "is_valid_content_type"
                        ) || lc.contains("keep_local")
                            || lc.contains("restore")
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();

        let has_file_size = has_col("item_extra", "file_size");
        for pid in &pids {
            let mut out = SnapshotPidRow {
                pid: *pid,
                store_row: false,
                item_found: false,
                title: None,
                location: None,
                base_path: None,
                base_location_id: None,
                file_size: None,
                flags_found: false,
                flags: Vec::new(),
                note: None,
            };
            let base_sql = if has_file_size {
                "SELECT s.item_pid, i.item_pid, e.title, e.location, i.base_location_id, b.path, e.file_size                  FROM item_store s                  LEFT JOIN item i ON i.item_pid = s.item_pid                  LEFT JOIN item_extra e ON e.item_pid = s.item_pid                  LEFT JOIN base_location b ON b.base_location_id = i.base_location_id                  WHERE s.sync_id = ?1 LIMIT 1"
            } else {
                "SELECT s.item_pid, i.item_pid, e.title, e.location, i.base_location_id, b.path, NULL                  FROM item_store s                  LEFT JOIN item i ON i.item_pid = s.item_pid                  LEFT JOIN item_extra e ON e.item_pid = s.item_pid                  LEFT JOIN base_location b ON b.base_location_id = i.base_location_id                  WHERE s.sync_id = ?1 LIMIT 1"
            };
            match conn.query_row(base_sql, [pid], |r| {
                Ok((
                    r.get::<_, i64>(0)?,             // store item_pid
                    r.get::<_, Option<i64>>(1)?,     // item table item_pid (NULL => stray store row)
                    r.get::<_, Option<String>>(2)?,  // title
                    r.get::<_, Option<String>>(3)?,  // location leaf
                    r.get::<_, Option<i64>>(4)?,     // base_location_id
                    r.get::<_, Option<String>>(5)?,  // base path
                    r.get::<_, Option<i64>>(6)?,     // file_size
                ))
            }) {
                Ok((_store_item_pid, item_pid, title, location, base_id, base_path, file_size)) => {
                    out.store_row = true;
                    out.item_found = item_pid.is_some();
                    out.title = title;
                    out.location = location;
                    out.base_location_id = base_id;
                    out.base_path = base_path;
                    out.file_size = file_size;
                    if let Some(item_pid) = item_pid {
                        if !flag_cols.is_empty() {
                            let col_list = flag_cols
                                .iter()
                                .map(|c| format!("\"{}\"", c.replace('"', "\"\"")))
                                .collect::<Vec<_>>()
                                .join(", ");
                            let sql = format!(
                                "SELECT {col_list} FROM item_state WHERE item_pid = ?1 LIMIT 1"
                            );
                            if let Ok(mut stmt) = conn.prepare(&sql) {
                                if let Ok(mut q) = stmt.query([item_pid]) {
                                    if let Ok(Some(row)) = q.next() {
                                        out.flags_found = true;
                                        for (i, c) in flag_cols.iter().enumerate() {
                                            let v = row
                                                .get_ref(i)
                                                .map(value_to_string)
                                                .unwrap_or_else(|_| "?".to_string());
                                            out.flags.push((c.clone(), v));
                                        }
                                    }
                                }
                            }
                        }
                    } else {
                        out.note = Some("item_store row exists but item row is gone (stray)".to_string());
                    }
                }
                Err(rusqlite::Error::QueryReturnedNoRows) => {}
                Err(e) => out.note = Some(format!("query failed: {e}")),
            }
            rows_out.push(out);
        }
    } else {
        logger.log("selfsync: snapshot: per-PID row query skipped because schema is unclear".to_string());
    }
    drop(conn);

    for out in rows_out {
        let pid = out.pid;
        if !out.store_row {
            logger.log(format!(
                "selfsync: snapshot: PID {pid} -> row ABSENT (no item_store row with sync_id={pid})"
            ));
            continue;
        }
        if !out.item_found {
            logger.log(format!(
                "selfsync: snapshot: PID {pid} -> item_store row present but item row MISSING ({})",
                out.note.as_deref().unwrap_or("stray")
            ));
            continue;
        }
        let title = out.title.as_deref().unwrap_or("(NULL)");
        let media_path = match (out.base_path.as_deref(), out.location.as_deref()) {
            (Some(base), Some(leaf)) if !base.is_empty() && !leaf.is_empty() => {
                Some(format!("{base}/{leaf}"))
            }
            (None, Some(leaf)) if !leaf.is_empty() => Some(leaf.to_string()),
            _ => None,
        };
        let path_desc = media_path
            .as_deref()
            .unwrap_or("(no media path: base_location/location empty)");
        let flags_desc = if out.flags_found {
            out.flags
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(", ")
        } else if schema_ok {
            "item_state row MISSING".to_string()
        } else {
            "flags unavailable (schema unclear)".to_string()
        };
        let size_desc = out
            .file_size
            .map(|s| format!(" DB file_size={s}"))
            .unwrap_or_default();
        logger.log(format!(
            "selfsync: snapshot: PID {pid} -> row item base_location_id={} title=\"{}\" path=\"{}\"{} flags: {}",
            out.base_location_id.map(|v| v.to_string()).unwrap_or_else(|| "NULL".to_string()),
            title,
            path_desc,
            size_desc,
            flags_desc
        ));
        if let Some(path) = media_path {
            match afc.get_file_size(&path).await {
                Ok(size) => logger.log(format!(
                    "selfsync: snapshot: PID {pid} file [PHONE] {path} PRESENT ({size} bytes)"
                )),
                Err(ie) => {
                    let is_not_found = if let crate::ConnectionError::Idevice(idevice::IdeviceError::Afc(ref ae)) = ie {
                        *ae == idevice::afc::errors::AfcError::ObjectNotFound
                    } else {
                        false
                    };
                    if is_not_found {
                        logger.log(format!(
                            "selfsync: snapshot: PID {pid} file [PHONE] {path} ABSENT (AFC ObjectNotFound)"
                        ));
                    } else {
                        logger.log(format!(
                            "selfsync: snapshot: PID {pid} file [PHONE] {path} stat failed: {ie:?}"
                        ));
                    }
                }
            }
        }
    }
}
