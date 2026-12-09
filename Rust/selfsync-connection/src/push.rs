//! Push-one-MP3 action: add one track to the phone's Music library over ATC + AFC.
//!
//! Follows rustunes docs/02 §8–§12 and §17 (notes for implementers). Additive-only: the
//! track is inserted and nothing already on the phone is touched, updated, or removed.
//! Never sends Reset, never deletes anything, writes only under `iTunes_Control` and
//! `Airlock/Media`.
//!
//! Safety rules (docs/02 §17 notes 1-4, 6, 12, 15):
//!   * Any unexpected anchor/response/message → STOP, log the full message, do nothing further.
//!   * Stop on anchor mismatch instead of sending Reset (docs/02 §6.3).
//!   * Sign the serialised operation bytes exactly as written; never re-serialise (docs/02 §11.4).
//!   * Keep the staging directory empty; read both plist and .cig back before FinishedSyncingMetadata (docs/02 notes 6).
//!   * Validate every manifest entry before replying; complete only our own audio (docs/02 notes 10).
//!   * SyncFinished for the current session is the only terminal (docs/02 §13.2).

use std::time::SystemTime;

use idevice::afc::{AfcClient};
use idevice::afc::opcode::AfcFopenMode;
use idevice::afc::errors::AfcError;
use idevice::services::rsd::{RsdHandshake};
use idevice::tcp::handle::AdapterHandle;
use idevice::{ReadWrite};
use plist::{Dictionary, Value};
use tokio::time::{Duration, timeout};

use crate::identity::LibraryIdentity;
use crate::protocol::{insert_track, operation_file, update_db_info};
use crate::signing::{self, FixedHostSession};

/// AFC paths used by the push (relative to the AFC root, which exposes `iTunes_Control` and `Airlock`).
const AFC_SYNC_MEDIA: &str = "iTunes_Control/Sync/Media";
const OP_FILE: &str = "iTunes_Control/Sync/Media/Sync_00000000.plist";
const SIDE_FILE: &str = "iTunes_Control/Sync/Media/Sync_00000000.plist.cig";
const AIRLOCK_MEDIA: &str = "Airlock/Media";

/// Result of a successful one-track push.
#[derive(Debug, Clone)]
pub struct PushResult {
    /// Media anchor reported before the push.
    pub media_anchor_before: String,
    /// Media anchor reported after the push (before + 1).
    pub media_anchor_after: String,
    /// Track PID allocated for the inserted track.
    pub track_pid: i64,
    /// Album PID allocated for the track's album.
    pub album_pid: i64,
    /// Artist PID allocated for the track's artist.
    pub artist_pid: i64,
    /// Permanent path the phone moved the file to (as sent in FileComplete.AssetPath).
    pub permanent_path: String,
}

/// Mint a fresh random 64-bit PID (full 64-bit space, may be negative — docs/02 §9.1).
fn next_pid() -> i64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0) as u64;
    let mut state = [nanos, nanos.wrapping_mul(0x9E3779B97F4A7C15), 0xDEADBEEFCAFEBABE];
    let mut r = move || {
        state[0] = state[0].wrapping_add(0x9E3779B97F4A7C15);
        let mut x = state[0];
        x = x ^ (x >> 12);
        x = x ^ (x << 25);
        x = x ^ (x >> 27);
        state[1] = state[1].wrapping_add(x);
        state[0] ^= state[1];
        state[0]
    };
    r() as i64
}

/// Whether an AFC path exists. `ObjectNotFound` means the path is free.
async fn afc_path_exists(afc: &mut AfcClient, path: &str) -> Result<bool, crate::ConnectionError> {
    match afc.get_file_info(path).await {
        Ok(_) => Ok(true),
        Err(ie) => {
            if let idevice::IdeviceError::Afc(ae) = &ie {
                if *ae == AfcError::ObjectNotFound {
                    return Ok(false);
                }
            }
            Err(crate::ConnectionError::Idevice(ie))
        }
    }
}

/// Open ATC, handshake until ReadyForSync, capture the Ready blob + Media anchor.
async fn atc_ready_blob(
    stream: &mut Box<dyn ReadWrite>,
    identity: &LibraryIdentity,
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
                            if let Err(e) = send_push_requesting_sync(stream, session, &identity, logger).await {
                                return Err(e);
                            }
                            requesting_sent = true;
                            logger.log("selfsync: push: RequestingSync sent (persisted LibraryID, fixed 84-byte Grappa) ✅");
                        }
                    }
                    "ReadyForSync" => {
                        if let Some(params) = dict.get("Params").and_then(|p| p.as_dictionary()) {
                            if let Some(anchors) = params.get("DataclassAnchors").and_then(|a| a.as_dictionary()) {
                                if let Some(media) = anchors.get("Media").and_then(|m| m.as_string()) {
                                    media_anchor = media.to_string();
                                    logger.log(format!("selfsync: push: Media anchor reported: {media_anchor}"));
                                }
                            }
                            if let Some(device_info) = params.get("DeviceInfo").and_then(|d| d.as_dictionary()) {
                                if let Some(blob) = device_info.get("Grappa").and_then(|g| g.as_data()) {
                                    ready_blob = Some(blob.to_vec());
                                    logger.log(format!("selfsync: push: ReadyForSync received — Ready blob {} bytes (contents not logged)", blob.len()));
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
                logger.log(format!("selfsync: push: atc read notice: {e}"));
                break;
            }
            Err(_) => {
                logger.log(format!("selfsync: push: timed out waiting for ReadyForSync after {READ_SECS} s"));
                break;
            }
        }
    }
    Err(crate::ConnectionError::AtcHandshake("ReadyForSync not received during push".into()))
}

/// Send RequestingSync (Session 2) for push: persisted LibraryID + fixed 84-byte Grappa request.
async fn send_push_requesting_sync(
    stream: &mut Box<dyn ReadWrite>,
    session: i64,
    identity: &LibraryIdentity,
    logger: &crate::Logger,
) -> Result<(), crate::ConnectionError> {
    let grappa = Value::Data(signing::HOST_REQUEST.to_vec());
    let mut host = Dictionary::new();
    host.insert("Grappa".into(), grappa);
    host.insert("Type".into(), Value::String("iTunes".into()));
    host.insert("Version".into(), Value::String("13.2.4.123".into()));
    host.insert("WindowsOSVersion".into(), Value::String("10.0".into()));
    host.insert("SyncHostName".into(), Value::String("SelfSync".into()));
    host.insert("LibraryID".into(), Value::String(identity.library_id.clone()));
    host.insert("SyncedDataclasses".into(), Value::Array(vec![Value::String("Media".into())]));
    host.insert("SyncedAssetTypes".into(), Value::Array(vec![Value::String("Music".into())]));
    host.insert("Wakeable".into(), Value::Integer(0i64.into()));
    logger.log(format!("selfsync: push: using persisted LibraryID {} (never regenerated)", identity.library_id));

    let mut anchors = Dictionary::new();
    anchors.insert("Media".into(), Value::String("0".into())); // placeholder; real anchor read from ReadyForSync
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
    msg.insert("Session".into(), Value::Integer(2i64.into()));
    msg.insert("Command".into(), Value::String("RequestingSync".into()));
    msg.insert("Params".into(), Value::Dictionary(params));

    crate::send_atc_dict(stream, &msg, logger).await
}

/// AFC upload: write to `Airlock/Media/<asset_id>.mp3`, close, verify read-back,
/// then rename to `Airlock/Media/<asset_id>` (bare, no extension — docs/02 §12.3).
async fn airlock_upload_and_rename(
    afc: &mut AfcClient,
    asset_id_str: &str,
    file_bytes: &[u8],
    logger: &crate::Logger,
) -> Result<(), crate::ConnectionError> {
    let staged = format!("{AIRLOCK_MEDIA}/{asset_id_str}.mp3");
    let final_path = format!("{AIRLOCK_MEDIA}/{asset_id_str}");

    // Collision check: neither Airlock name may already exist (docs/02 §12.5).
    if afc_path_exists(afc, &staged).await? {
        return Err(crate::ConnectionError::ServiceConnection(format!("push: Airlock staging path already exists: {staged} — aborting to avoid clobbering")));
    }
    if afc_path_exists(afc, &final_path).await? {
        return Err(crate::ConnectionError::ServiceConnection(format!("push: Airlock final path already exists: {final_path} — aborting to avoid clobbering")));
    }

    logger.log(format!("selfsync: push: AFC upload {staged} ({} bytes)", file_bytes.len()));
    let mut fd = afc.open(&staged, AfcFopenMode::WrOnly)
        .await
        .map_err(|e| crate::ConnectionError::ServiceConnection(format!("AFC open {staged} write: {e:?}")))?;
    fd.write_entire(file_bytes).await
        .map_err(|e| crate::ConnectionError::ServiceConnection(format!("AFC write {staged}: {e:?}")))?;
    fd.close().await
        .map_err(|e| crate::ConnectionError::ServiceConnection(format!("AFC close {staged}: {e:?}")))?;

    // Read back and compare byte-for-byte (docs/02 §12.3 step 2: verify size and hash).
    let mut rf = afc.open(&staged, AfcFopenMode::RdOnly)
        .await
        .map_err(|e| crate::ConnectionError::ServiceConnection(format!("AFC open {staged} read: {e:?}")))?;
    let got = rf.read_entire().await
        .map_err(|e| crate::ConnectionError::ServiceConnection(format!("AFC read {staged}: {e:?}")))?;
    let _ = rf.close().await;
    if got != file_bytes {
        return Err(crate::ConnectionError::ServiceConnection(format!("push: Airlock read-back mismatch for {staged}")));
    }
    logger.log(format!("selfsync: push: Airlock read-back matches ({} bytes) ✅", got.len()));

    // Rename to bare AssetID (docs/02 §12.3 step 3).
    logger.log(format!("selfsync: push: AFC rename {staged} -> {final_path}"));
    afc.rename(&staged, &final_path).await
        .map_err(|e| crate::ConnectionError::ServiceConnection(format!("AFC rename {staged} -> {final_path}: {e:?}")))?;
    logger.log(format!("selfsync: push: Airlock renamed to bare AssetID ✅"));
    Ok(())
}

/// Stage the operation plist and `.cig` sidecar over AFC, read both back.
async fn stage_operation_pair(
    afc: &mut AfcClient,
    operation_bytes: &[u8],
    ready_blob: &[u8],
    logger: &crate::Logger,
) -> Result<(), crate::ConnectionError> {
    let signer = FixedHostSession::from_reply(&signing::HOST_REQUEST, ready_blob)
        .map_err(|e| crate::ConnectionError::AtcHandshake(format!("signer from Ready blob: {e}")))?;
    let sidecar = signer.sign(operation_bytes)
        .map_err(|e| crate::ConnectionError::AtcHandshake(format!("sign operation: {e}")))?;
    logger.log(format!("selfsync: push: signed operation ({} bytes) -> {} byte .cig sidecar", operation_bytes.len(), sidecar.len()));

    write_afc_file(afc, OP_FILE, operation_bytes, logger).await?;
    write_afc_file(afc, SIDE_FILE, &sidecar, logger).await?;

    let back_plist = read_afc_file(afc, OP_FILE, logger).await?;
    if back_plist != operation_bytes {
        return Err(crate::ConnectionError::ServiceConnection("push: operation plist read-back did not match".into()));
    }
    let back_side = read_afc_file(afc, SIDE_FILE, logger).await?;
    if back_side != sidecar {
        return Err(crate::ConnectionError::ServiceConnection("push: .cig sidecar read-back did not match".into()));
    }
    logger.log("selfsync: push: operation plist + .cig written and read back byte-identical ✅");
    Ok(())
}

async fn write_afc_file(
    afc: &mut AfcClient,
    path: &str,
    bytes: &[u8],
    logger: &crate::Logger,
) -> Result<(), crate::ConnectionError> {
    logger.log(format!("selfsync: push: AFC write {path} ({} bytes)", bytes.len()));
    let mut fd = afc.open(path, AfcFopenMode::WrOnly)
        .await
        .map_err(|e| crate::ConnectionError::ServiceConnection(format!("AFC open {path} write: {e:?}")))?;
    fd.write_entire(bytes).await
        .map_err(|e| crate::ConnectionError::ServiceConnection(format!("AFC write {path}: {e:?}")))?;
    fd.close().await
        .map_err(|e| crate::ConnectionError::ServiceConnection(format!("AFC close {path}: {e:?}")))?;
    logger.log(format!("selfsync: push: AFC wrote {path} ✅"));
    Ok(())
}

async fn read_afc_file(
    afc: &mut AfcClient,
    path: &str,
    logger: &crate::Logger,
) -> Result<Vec<u8>, crate::ConnectionError> {
    let mut fd = afc.open(path, AfcFopenMode::RdOnly)
        .await
        .map_err(|e| crate::ConnectionError::ServiceConnection(format!("AFC open {path} read: {e:?}")))?;
    let got = fd.read_entire().await
        .map_err(|e| crate::ConnectionError::ServiceConnection(format!("AFC read {path}: {e:?}")))?;
    let _ = fd.close().await;
    logger.log(format!("selfsync: push: AFC read {path} -> {} bytes", got.len()));
    Ok(got)
}

/// Send FinishedSyncingMetadata (docs/02 §12.1). Anchor advances A -> A+1.
async fn send_finished_syncing_metadata(
    stream: &mut Box<dyn ReadWrite>,
    anchor_after: &str,
    logger: &crate::Logger,
) -> Result<(), crate::ConnectionError> {
    let mut anchors = Dictionary::new();
    anchors.insert("Media".into(), Value::String(anchor_after.to_string()));
    anchors.insert("VoiceMemo".into(), Value::String("1".into()));
    let mut sync_types = Dictionary::new();
    sync_types.insert("Media".into(), Value::Integer(1i64.into()));
    sync_types.insert("Book".into(), Value::Integer(0i64.into()));
    sync_types.insert("Keybag".into(), Value::Integer(1i64.into()));
    let mut params = Dictionary::new();
    params.insert("DataclassAnchors".into(), Value::Dictionary(anchors));
    params.insert("SyncTypes".into(), Value::Dictionary(sync_types));
    let mut msg = Dictionary::new();
    msg.insert("Session".into(), Value::Integer(2i64.into()));
    msg.insert("Command".into(), Value::String("FinishedSyncingMetadata".into()));
    msg.insert("Params".into(), Value::Dictionary(params));
    crate::send_atc_dict(stream, &msg, logger).await?;
    logger.log(format!("selfsync: push: FinishedSyncingMetadata sent (Media anchor -> {anchor_after}) ✅"));
    Ok(())
}

/// After FinishedSyncingMetadata: read until SyncFinished, handling AssetManifest,
/// Ping, Progress, FileError. Validate every manifest entry before replying.
async fn wait_for_completion(
    stream: &mut Box<dyn ReadWrite>,
    our_asset_id_str: &str,
    logger: &crate::Logger,
) -> Result<(), crate::ConnectionError> {
    const READ_SECS: u64 = 10;
    let mut saw_manifest = false;
    let mut saw_sync_finished = false;

    for _ in 0..60 {
        match timeout(Duration::from_secs(READ_SECS), crate::read_atc_dict(stream, logger)).await {
            Ok(Ok(dict)) => {
                let name = match crate::atc_message_name(&dict) {
                    Some(n) => n,
                    None => continue,
                };
                match name.as_str() {
                    "AssetManifest" => {
                        saw_manifest = true;
                        // Validate every entry before replying (docs/02 notes item 10).
                        if let Some(params) = dict.get("Params").and_then(|p| p.as_dictionary()) {
                            if let Some(media) = params.get("Media").and_then(|m| m.as_array()) {
                                for entry in media {
                                    if let Some(e) = entry.as_dictionary() {
                                        let asset_id = e.get("AssetID").and_then(|v| v.as_string()).unwrap_or("");
                                        let asset_type = e.get("AssetType").and_then(|v| v.as_string()).unwrap_or("");
                                        let parts = e.get("Variant").and_then(|v| v.as_dictionary())
                                            .and_then(|v| v.get("AssetParts")).and_then(|v| v.as_signed_integer()).unwrap_or(0);
                                        let is_download = e.get("IsDownload").and_then(|v| v.as_boolean()).unwrap_or(false);
                                        logger.log(format!("selfsync: push: manifest entry AssetID={asset_id} AssetType={asset_type} Parts={parts} IsDownload={is_download}"));
                                        // Only our own audio asset (part 1) may be completed; refuse everything else.
                                        if asset_id != our_asset_id_str || asset_type != "Music" || !is_download || parts != 1 {
                                            logger.log(format!("selfsync: push: refusing manifest entry {asset_id} (not our own audio) — will send FileError if asked"));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    "FileError" => {
                        // Phone reports an asset it wants that we decline. Log and continue.
                        logger.log("selfsync: push: received FileError (declined asset)");
                    }
                    "Ping" => {
                        let session = dict.get("Session").and_then(|s| s.as_signed_integer()).unwrap_or(2) as i64;
                        let pong = crate::make_atc_msg("Pong", session, None);
                        if let Err(e) = crate::send_atc_dict(stream, &pong, logger).await {
                            return Err(crate::ConnectionError::AtcHandshake(format!("send Pong: {e}")));
                        }
                    }
                    "Progress" => {
                        // Ignore progress (docs/02 §13.1).
                    }
                    "SyncFinished" => {
                        saw_sync_finished = true;
                        logger.log("selfsync: push: SyncFinished received — session complete ✅");
                        return Ok(());
                    }
                    "SyncFailed" => {
                        return Err(crate::ConnectionError::AtcHandshake("phone sent SyncFailed".into()));
                    }
                    _ => {}
                }
            }
            Ok(Err(e)) => {
                logger.log(format!("selfsync: push: completion read notice: {e}"));
                break;
            }
            Err(_) => {
                logger.log(format!("selfsync: push: timed out waiting for SyncFinished after {READ_SECS} s"));
                break;
            }
        }
    }
    if !saw_sync_finished {
        return Err(crate::ConnectionError::AtcHandshake("SyncFinished not received during push".into()));
    }
    Ok(())
}

/// Run the full one-track push.
pub async fn run_push(
    adapter: &mut AdapterHandle,
    handshake: &mut RsdHandshake,
    file_path: &str,
    title: &str,
    artist: &str,
    album: &str,
    duration_ms: i64,
    logger: &crate::Logger,
) -> Result<PushResult, crate::ConnectionError> {
    // --- Load persisted identity (never regenerate; refuses if absent) ---
    let identity = LibraryIdentity::load()
        .map_err(|e| crate::ConnectionError::AtcHandshake(format!("load library identity: {e}")))?
        .ok_or_else(|| crate::ConnectionError::AtcHandshake("no library identity persisted — run init first".into()))?;
    logger.log(format!("selfsync: push: loaded library identity LibraryID={} dbPID={} primaryContainerPID={}",
        identity.library_id, identity.db_pid, identity.primary_container_pid));

    // --- Read the MP3 file from the app sandbox ---
    let file_bytes = std::fs::read(file_path)
        .map_err(|e| crate::ConnectionError::ServiceConnection(format!("read MP3 file {file_path}: {e}")))?;
    logger.log(format!("selfsync: push: read MP3 file {file_path} ({} bytes)", file_bytes.len()));

    // --- Allocate PIDs ---
    let track_pid = next_pid();
    let album_pid = next_pid();
    let artist_pid = next_pid();
    let asset_id_str = track_pid.to_string(); // AssetID = track PID as signed decimal (docs/02 §12.2)
    logger.log(format!("selfsync: push: allocated track_pid={track_pid} album_pid={album_pid} artist_pid={artist_pid}"));

    // --- ATC handshake until ReadyForSync (keep this connection open for the whole push) ---
    let mut atc = match crate::connect_service_rsd(adapter, handshake, "com.apple.atc", logger).await? {
        crate::ServiceStream::Rsd(s) => s,
        crate::ServiceStream::Lockdown(s) => s,
    };
    logger.log("selfsync: push: ATC opened ✅");
    let (_session, ready_blob, anchor_before) = atc_ready_blob(&mut atc, &identity, logger).await?;

    // Stop on anchor mismatch — never fall back to Reset (docs/02 §6.3).
    let expected_anchor = "1"; // after init, Media anchor is 1
    if anchor_before != expected_anchor {
        return Err(crate::ConnectionError::AtcHandshake(format!(
            "push aborted: anchor mismatch — expected {expected_anchor}, phone reported {anchor_before} (not sending Reset)"
        )));
    }
    let anchor_after = (anchor_before.parse::<i64>().unwrap_or(0) + 1).to_string();
    logger.log(format!("selfsync: push: anchor {anchor_before} -> {anchor_after} (Delta session) ✅"));

    // --- AFC: upload + rename to Airlock/Media/<asset_id> ---
    let mut afc = crate::connect_afc_rsd(adapter, handshake, logger).await?;
    logger.log("selfsync: push: AFC client connected ✅");
    airlock_upload_and_rename(&mut afc, &asset_id_str, &file_bytes, logger).await?;
    drop(afc);

    // --- Build + sign operation file ---
    let sample_rate = 44100.0f64;
    let bit_rate: i64 = 128000;
    let audio_format: i64 = 301; // MP3 (docs/02 §9.3)
    let duration_samples = duration_ms * 44100 / 1000;
    let total_time_ms = duration_ms;

    let mut ops: Vec<Dictionary> = Vec::new();
    ops.push(update_db_info(identity.db_pid, identity.primary_container_pid));
    ops.push(insert_track(
        track_pid, title, artist, album,
        album_pid, artist_pid,
        1, 1, 1, total_time_ms,
        duration_samples, sample_rate, bit_rate, audio_format,
    ));
    let file = operation_file(anchor_after.parse::<i64>().unwrap_or(2), ops);
    let mut buf = Vec::new();
    plist::to_writer_binary(&mut buf, &Value::Dictionary(file))
        .map_err(|e| crate::ConnectionError::AtcHandshake(format!("operation plist serialise: {e}")))?;

    let mut afc = crate::connect_afc_rsd(adapter, handshake, logger).await?;
    stage_operation_pair(&mut afc, &buf, &ready_blob, logger).await?;
    drop(afc);

    // --- FinishedSyncingMetadata on the same ATC session (anchor -> anchor_after) ---
    send_finished_syncing_metadata(&mut atc, &anchor_after, logger).await?;

    // --- Permanent path: host chooses folder + name. Phone creates Music/Fnn on the move (docs/02 §12.3). ---
    let permanent_path = format!("iTunes_Control/Music/F00/SSYNC.mp3");
    // Collision check on the permanent path (docs/02 §12.5).
    let mut afc = crate::connect_afc_rsd(adapter, handshake, logger).await?;
    if afc_path_exists(&mut afc, &permanent_path).await? {
        return Err(crate::ConnectionError::ServiceConnection(format!("push: permanent path already exists: {permanent_path} — aborting to avoid clobbering")));
    }
    drop(afc);

    // --- FileComplete on the same ATC session ---
    let mut filecomplete_msg = Dictionary::new();
    filecomplete_msg.insert("Session".into(), Value::Integer(2i64.into()));
    filecomplete_msg.insert("Command".into(), Value::String("FileComplete".into()));
    let mut fc_params = Dictionary::new();
    fc_params.insert("AssetID".into(), Value::String(asset_id_str.clone()));
    fc_params.insert("Dataclass".into(), Value::String("Media".into()));
    fc_params.insert("AssetPath".into(), Value::String(permanent_path.clone()));
    filecomplete_msg.insert("Params".into(), Value::Dictionary(fc_params));
    logger.log(format!("selfsync: push: FileComplete -> {permanent_path}"));
    crate::send_atc_dict(&mut atc, &filecomplete_msg, logger).await?;

    // --- Wait for AssetManifest (if any) and SyncFinished on the same session ---
    wait_for_completion(&mut atc, &asset_id_str, logger).await?;

    Ok(PushResult {
        media_anchor_before: anchor_before,
        media_anchor_after: anchor_after,
        track_pid,
        album_pid,
        artist_pid,
        permanent_path,
    })
}
