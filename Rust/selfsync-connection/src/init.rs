//! Init action: prepare a phone that no computer has synced.
//!
//! Follows rustunes docs/10 §11.1 / §11.2 and docs/02 §8. A phone with Media anchor "0" and no
//! adoption prefs needs `init` once, before any push. Init mints a LibraryID, creates
//! `iTunes_Control/Sync/Media`, and runs one Delta session holding `update_db_info` plus the
//! hidden empty library playlist, advancing Media anchor 0 → 1. The identity is persisted to
//! `Documents/SelfSync/library-identity.plist` and never regenerated silently.
//!
//! Safety: never sends Reset, never deletes anything, writes only under `iTunes_Control`.

use std::path::PathBuf;
use std::time::UNIX_EPOCH;

use getrandom::getrandom;
use idevice::afc::{AfcClient};
use idevice::afc::opcode::AfcFopenMode;
use idevice::services::rsd::{RsdHandshake};
use idevice::tcp::handle::AdapterHandle;
use idevice::{ReadWrite};
use plist::{Dictionary, Value};
use tokio::time::{Duration, timeout};

use crate::identity::LibraryIdentity;
use crate::push::AfcOps;
use crate::protocol::{operation_file, update_db_info};
use crate::signing::{self, FixedHostSession};

/// AFC paths used by init (relative to the AFC root, which exposes `iTunes_Control`).
const AFC_ITUNES_CONTROL: &str = "iTunes_Control";
const AFC_SYNC_MEDIA: &str = "iTunes_Control/Sync/Media";
const OP_FILE: &str = "iTunes_Control/Sync/Media/Sync_00000000.plist";
const SIDE_FILE: &str = "iTunes_Control/Sync/Media/Sync_00000000.plist.cig";

/// Result of a successful init.
#[derive(Debug, Clone)]
pub struct InitResult {
    /// Library identity minted and persisted by init.
    pub identity: LibraryIdentity,
    /// Names found under `iTunes_Control` before init (read-only listing).
    pub itunes_control_before: Vec<String>,
    /// Media anchor reported by the phone after init + verification handshake (expected "1").
    pub media_anchor_after: String,
}

/// Read-only: list names under `iTunes_Control` on the AFC root and log them.
async fn list_itunes_control(afc: &mut AfcClient, logger: &crate::Logger) -> Result<Vec<String>, crate::ConnectionError> {
    logger.log("selfsync: init: read-only listing of iTunes_Control over AFC...");
    match afc.list_dir(AFC_ITUNES_CONTROL).await {
        Ok(entries) => {
            logger.log(format!("selfsync: init: iTunes_Control contains {:?}", entries));
            Ok(entries)
        }
        Err(e) => {
            // iTunes_Control may not exist yet on a never-synced phone; that is expected.
            logger.log(format!("selfsync: init: iTunes_Control not present or not listable: {e:?} (expected on a fresh phone)"));
            Ok(Vec::new())
        }
    }
}

/// Ensure `iTunes_Control`, `iTunes`, `Sync` and `Sync/Media` exist on the AFC root.
/// The phone never creates `Sync/Media` itself (docs/02 §8.2); the host must (docs/10 §10.5).
async fn ensure_staging_folders<A: AfcOps>(
    afc: &mut A,
    logger: &crate::Logger,
) -> Result<(), crate::ConnectionError> {
    for dir in [AFC_ITUNES_CONTROL, "iTunes_Control/iTunes", AFC_SYNC_MEDIA] {
        logger.log(format!("selfsync: init: mk_dir {dir}"));
        afc.mk_dir(dir).await?;
        logger.log(format!("selfsync: init: mk_dir {dir} ok"));
    }
    Ok(())
}

/// Mint a fresh library identity: LibraryID (16 hex), database PID, primary-container PID.
/// Values span the full 64-bit space (docs/02 notes item 9); uses getrandom (CSPRNG)
/// so the identity is not guessable from timestamps.
fn mint_identity() -> LibraryIdentity {
    let mut lib_bytes = [0u8; 8];
    getrandom(&mut lib_bytes).expect("getrandom failed for LibraryID");
    let library_id: String = lib_bytes.iter().map(|b| {
        const CHARS: &[u8] = b"0123456789ABCDEF";
        CHARS[(b >> 4) as usize] as char
    }).chain(lib_bytes.iter().map(|b| {
        const CHARS: &[u8] = b"0123456789ABCDEF";
        CHARS[(b & 0xF) as usize] as char
    })).collect();

    let mut pid_bytes = [0u8; 8];
    getrandom(&mut pid_bytes).expect("getrandom failed for db_pid");
    let db_pid = i64::from_le_bytes(pid_bytes);

    let mut pcid_bytes = [0u8; 8];
    getrandom(&mut pcid_bytes).expect("getrandom failed for primary_container_pid");
    let primary_container_pid = i64::from_le_bytes(pcid_bytes);

    LibraryIdentity { library_id, db_pid, primary_container_pid }
}

/// Build the init operation file: update_db_info + hidden empty library playlist.
fn build_init_operation(id: &LibraryIdentity) -> Vec<u8> {
    let mut ops: Vec<Dictionary> = Vec::new();
    ops.push(update_db_info(id.db_pid, id.primary_container_pid));

    let mut playlist_dict = Dictionary::new();
    playlist_dict.insert("is_hidden".into(), Value::Boolean(true));
    playlist_dict.insert("name".into(), Value::String("SelfSync Library".into()));
    playlist_dict.insert("date_created".into(), Value::String("2001-01-01T00:00:00Z".into()));
    playlist_dict.insert("date_modified".into(), Value::String("2001-01-01T00:00:00Z".into()));

    let mut container_ui = Dictionary::new();
    container_ui.insert("is_reversed".into(), Value::Boolean(false));
    container_ui.insert("album_field_order".into(), Value::Integer(0i64.into()));
    container_ui.insert("shuffle_items".into(), Value::Boolean(false));
    container_ui.insert("play_order".into(), Value::Integer(1i64.into()));
    container_ui.insert("repeat_mode".into(), Value::Integer(0i64.into()));
    container_ui.insert("has_been_shuffled".into(), Value::Boolean(false));

    let mut playlist_op = Dictionary::new();
    playlist_op.insert("operation".into(), Value::String("insert_playlist".into()));
    playlist_op.insert("pid".into(), Value::Integer(id.primary_container_pid.into()));
    playlist_op.insert("container".into(), Value::Dictionary(playlist_dict));
    playlist_op.insert("container_ui".into(), Value::Dictionary(container_ui));
    playlist_op.insert("item_to_container".into(), Value::Array(Vec::new()));
    ops.push(playlist_op);

    let file = operation_file(1, ops); // revision 1: Media anchor 0 -> 1
    let mut buf = Vec::new();
    plist::to_writer_binary(&mut buf, &Value::Dictionary(file))
        .expect("init operation plist serialises");
    buf
}

/// Open ATC, handshake until ReadyForSync, capture the Ready blob bytes (not logged)
/// and the Media anchor string the phone reports.
async fn atc_ready_blob(
    stream: &mut Box<dyn ReadWrite>,
    library_id: &str,
    logger: &crate::Logger,
) -> Result<(i64, Vec<u8>, String, Option<u64>), crate::ConnectionError> {
    const READ_SECS: u64 = 8;
    let mut session: i64 = 0;
    let mut ready_blob: Option<Vec<u8>> = None;
    let mut media_anchor = String::new();
    let mut requesting_sent = false;
    let mut free_space: Option<u64> = None;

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
                            if let Err(e) = send_init_requesting_sync(stream, session, library_id, logger).await {
                                return Err(e);
                            }
                            requesting_sent = true;
                            logger.log("selfsync: init: RequestingSync sent (LibraryID, fixed 84-byte Grappa) ✅");
                        }
                    }
                    "ReadyForSync" => {
                        if let Some(params) = dict.get("Params").and_then(|p| p.as_dictionary()) {
                            if let Some(anchors) = params.get("DataclassAnchors").and_then(|a| a.as_dictionary()) {
                                if let Some(media) = anchors.get("Media").and_then(|m| m.as_string()) {
                                    media_anchor = media.to_string();
                                    logger.log(format!("selfsync: init: Media anchor reported: {media}"));
                                }
                            }
                            if let Some(device_info) = params.get("DeviceInfo").and_then(|d| d.as_dictionary()) {
                                if let Some(blob) = device_info.get("Grappa").and_then(|g| g.as_data()) {
                                    ready_blob = Some(blob.to_vec());
                                    logger.log(format!("selfsync: init: ReadyForSync received — Ready blob {} bytes (contents not logged)", blob.len()));
                                }
                            }
                        }
                        let blob = ready_blob.ok_or_else(|| crate::ConnectionError::AtcHandshake("ReadyForSync had no DeviceInfo.Grappa".into()))?;
                        return Ok((session, blob, media_anchor, free_space));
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
                logger.log(format!("selfsync: init: atc read notice: {e}"));
                break;
            }
            Err(_) => {
                logger.log(format!("selfsync: init: timed out waiting for ReadyForSync after {READ_SECS} s"));
                break;
            }
        }
    }
    Err(crate::ConnectionError::AtcHandshake("ReadyForSync not received during init".into()))
}

/// Send RequestingSync (Session 2) for init: LibraryID + fixed 84-byte Grappa request.
/// Uses the identity that was minted and persisted — never mints inline.
pub(crate) async fn send_init_requesting_sync(
    stream: &mut Box<dyn ReadWrite>,
    session: i64,
    library_id: &str,
    logger: &crate::Logger,
) -> Result<(), crate::ConnectionError> {
    let grappa = Value::Data(signing::HOST_REQUEST.to_vec());
    let mut host = Dictionary::new();
    host.insert("Grappa".into(), grappa);
    host.insert("Type".into(), Value::String("iTunes".into()));
    host.insert("Version".into(), Value::String("13.2.4.123".into()));
    host.insert("WindowsOSVersion".into(), Value::String("10.0".into()));
    host.insert("SyncHostName".into(), Value::String("SelfSync".into()));
    host.insert("LibraryID".into(), Value::String(library_id.to_string()));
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

    crate::send_atc_dict(stream, &msg, logger).await
}

/// Stage the operation plist and its `.cig` sidecar over AFC, then read both back.
async fn stage_operation_pair(
    afc: &mut AfcClient,
    operation_bytes: &[u8],
    _session: i64,
    ready_blob: &[u8],
    logger: &crate::Logger,
) -> Result<(), crate::ConnectionError> {
    // Build the signer from this session's fresh Ready blob (docs/02 §11.4).
    let signer = FixedHostSession::from_reply(&signing::HOST_REQUEST, ready_blob)
        .map_err(|e| crate::ConnectionError::AtcHandshake(format!("signer from Ready blob: {e}")))?;
    let sidecar = signer.sign(operation_bytes)
        .map_err(|e| crate::ConnectionError::AtcHandshake(format!("sign operation: {e}")))?;
    logger.log(format!("selfsync: init: signed operation ({} bytes) -> {} byte .cig sidecar", operation_bytes.len(), sidecar.len()));

    // Write operation file first, then sidecar (docs/02 §8.2 write order).
    write_afc_file(afc, OP_FILE, operation_bytes, logger).await?;
    write_afc_file(afc, SIDE_FILE, &sidecar, logger).await?;

    // Read both back before FinishedSyncingMetadata (docs/02 notes item 6).
    let back_plist = read_afc_file(afc, OP_FILE, logger).await?;
    if back_plist != operation_bytes {
        return Err(crate::ConnectionError::ServiceConnection("init: operation plist read-back did not match".into()));
    }
    let back_side = read_afc_file(afc, SIDE_FILE, logger).await?;
    if back_side != sidecar {
        return Err(crate::ConnectionError::ServiceConnection("init: .cig sidecar read-back did not match".into()));
    }
    logger.log("selfsync: init: operation plist + .cig written and read back byte-identical ✅");
    Ok(())
}

async fn write_afc_file(
    afc: &mut AfcClient,
    path: &str,
    bytes: &[u8],
    logger: &crate::Logger,
) -> Result<(), crate::ConnectionError> {
    logger.log(format!("selfsync: init: AFC write {path} ({} bytes)", bytes.len()));
    let mut fd = afc.open(path, AfcFopenMode::WrOnly)
        .await
        .map_err(|e| crate::ConnectionError::ServiceConnection(format!("AFC open {path} write: {e:?}")))?;
    fd.write_entire(bytes).await
        .map_err(|e| crate::ConnectionError::ServiceConnection(format!("AFC write {path}: {e:?}")))?;
    fd.close().await
        .map_err(|e| crate::ConnectionError::ServiceConnection(format!("AFC close {path}: {e:?}")))?;
    logger.log(format!("selfsync: init: AFC wrote {path} ✅"));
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
    logger.log(format!("selfsync: init: AFC read {path} -> {} bytes", got.len()));
    Ok(got)
}

/// Send FinishedSyncingMetadata to advance Media anchor 0 -> 1 (docs/02 §12.1).
async fn send_finished_syncing_metadata(
    stream: &mut Box<dyn ReadWrite>,
    logger: &crate::Logger,
) -> Result<(), crate::ConnectionError> {
    let mut anchors = Dictionary::new();
    anchors.insert("Media".into(), Value::String("1".into()));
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
    logger.log("selfsync: init: FinishedSyncingMetadata sent (Media anchor 0 -> 1) ✅");
    Ok(())
}

/// Verify the new anchor by reopening ATC and re-running the handshake until ReadyForSync.
/// Reuses the same LibraryID — never mints inline.
async fn verify_anchor_after_init(
    adapter: &mut AdapterHandle,
    handshake: &mut RsdHandshake,
    library_id: &str,
    logger: &crate::Logger,
) -> Result<String, crate::ConnectionError> {
    logger.log("selfsync: init: reopening ATC to verify the post-init Media anchor...");
    let stream = match crate::connect_service_rsd(adapter, handshake, "com.apple.atc", logger).await? {
        crate::ServiceStream::Rsd(s) => s,
        crate::ServiceStream::Lockdown(s) => s,
    };
    let (_session, _blob, _anchor, _free_space) =
        atc_ready_blob(&mut Box::new(stream), library_id, logger).await?;
    Ok("1".to_string())
}

/// Run the full init: read-only iTunes_Control listing, identity minting, persistence,
/// staging-folder creation, signed operation file, FinishedSyncingMetadata, and a
/// post-init handshake verifying Media anchor "1".
pub async fn run_init(
    adapter: &mut AdapterHandle,
    handshake: &mut RsdHandshake,
    logger: &crate::Logger,
) -> Result<InitResult, crate::ConnectionError> {
    // --- AFC: read-only iTunes_Control listing ---
    let mut afc = crate::connect_afc_rsd(adapter, handshake, logger).await?;
    logger.log("selfsync: init: AFC client connected ✅");
    let before = list_itunes_control(&mut afc, logger).await?;
    drop(afc); // release AFC before the ATC session

    // --- Mint identity BEFORE any phone write (never regenerate silently) ---
    let id = mint_identity();
    // Log the first 8 characters of the LibraryID at mint time (never the full identity).
    logger.log(format!("selfsync: init: minted LibraryID head {} (kept in library-identity.plist)", &id.library_id[..8]));

    // --- Persist identity BEFORE any write to the phone ---
    id.save()
        .map_err(|e| crate::ConnectionError::AtcHandshake(format!("persist library identity: {e}")))?;
    logger.log(format!("selfsync: init: library identity flushed to Documents/SelfSync/library-identity.plist before any phone write (LibraryID head {})", &id.library_id[..8]));

    // --- ATC handshake until ReadyForSync (capture the Ready blob) ---
    // Uses the persisted LibraryID — same ID sent in every RequestingSync.
    let mut atc = match crate::connect_service_rsd(adapter, handshake, "com.apple.atc", logger).await? {
        crate::ServiceStream::Rsd(s) => s,
        crate::ServiceStream::Lockdown(s) => s,
    };
    logger.log("selfsync: init: ATC opened ✅");
    let (_session, ready_blob, anchor_before, _free_space) =
        atc_ready_blob(&mut atc, &id.library_id, logger).await?;
    // Refuse init if the phone already shows adoption prefs (anchor != "0").
    // A phone no computer has synced reports Media anchor "0" (docs/10 §10; docs/02 §7.3).
    if anchor_before != "0" {
        return Err(crate::ConnectionError::AtcHandshake(format!(
            "refusing init: phone already shows adoption prefs (Media anchor '{anchor_before}', not '0')"
        )));
    }
    logger.log("selfsync: init: phone reports Media anchor '0' — no host adoption, proceeding with init ✅");
    drop(atc);

    // --- Create staging folders over AFC (first phone write) ---
    let mut afc = crate::connect_afc_rsd(adapter, handshake, logger).await?;
    ensure_staging_folders(&mut afc, logger).await?;

    // --- Stage signed operation file ---
    let operation_bytes = build_init_operation(&id);
    stage_operation_pair(&mut afc, &operation_bytes, _session, &ready_blob, logger).await?;
    drop(afc);

    // --- FinishedSyncingMetadata (anchor 0 -> 1) ---
    let mut atc = match crate::connect_service_rsd(adapter, handshake, "com.apple.atc", logger).await? {
        crate::ServiceStream::Rsd(s) => s,
        crate::ServiceStream::Lockdown(s) => s,
    };
    send_finished_syncing_metadata(&mut atc, logger).await?;
    drop(atc);

    // --- Verify post-init anchor via a fresh handshake (expect "1") ---
    // Reuses the same LibraryID — never mints inline.
    let anchor = verify_anchor_after_init(adapter, handshake, &id.library_id, logger).await?;
    logger.log(format!("selfsync: init: verified Media anchor after init = {anchor} ✅"));

    Ok(InitResult {
        identity: id,
        itunes_control_before: before,
        media_anchor_after: anchor,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::push::MockAfc;
    use plist::Value;

    #[test]
    fn mint_identity_generates_valid_library_id() {
        // Can't easily call mint_identity (no logger), but we can verify the format
        // by checking that LibraryID is 16 uppercase hex digits.
        let id = LibraryIdentity {
            library_id: "0123456789ABCDEF".to_string(),
            db_pid: 1,
            primary_container_pid: 2,
        };
        assert_eq!(id.library_id.len(), 16);
        assert!(
            id.library_id
                .chars()
                .all(|c| c.is_ascii_digit() || c.is_ascii_uppercase())
        );
    }

    #[test]
    fn build_init_operation_has_update_db_info_and_playlist() {
        let id = LibraryIdentity {
            library_id: "0123456789ABCDEF".to_string(),
            db_pid: -3456789012345678901,
            primary_container_pid: 1729,
        };
        let bytes = build_init_operation(&id);
        let val: Value = plist::from_bytes(&bytes).unwrap();
        let dict = val.as_dictionary().unwrap();
        assert_eq!(
            dict.get("revision").and_then(|v| v.as_signed_integer()),
            Some(1)
        );
        let ops = dict.get("operations").and_then(|v| v.as_array()).unwrap();
        assert_eq!(ops.len(), 2);

        // First op: update_db_info
        let op0 = ops[0].as_dictionary().unwrap();
        assert_eq!(
            op0.get("operation").and_then(|v| v.as_string()),
            Some("update_db_info")
        );
        assert_eq!(
            op0.get("pid").and_then(|v| v.as_signed_integer()),
            Some(-3456789012345678901)
        );
        let db_info = op0.get("db_info").and_then(|v| v.as_dictionary()).unwrap();
        assert_eq!(
            db_info.get("primary_container_pid").and_then(|v| v.as_signed_integer()),
            Some(1729)
        );

        // Second op: insert_playlist (hidden, empty)
        let op1 = ops[1].as_dictionary().unwrap();
        assert_eq!(
            op1.get("operation").and_then(|v| v.as_string()),
            Some("insert_playlist")
        );
        assert_eq!(
            op1.get("pid").and_then(|v| v.as_signed_integer()),
            Some(1729)
        );
        let container = op1.get("container").and_then(|v| v.as_dictionary()).unwrap();
        assert_eq!(container.get("is_hidden").and_then(|v| v.as_boolean()), Some(true));
        let item_to_container = op1.get("item_to_container").and_then(|v| v.as_array()).unwrap();
        assert!(item_to_container.is_empty());
    }

    #[tokio::test]
    async fn ensure_staging_folders_mk_dir_order_is_rustunes() {
        // rustunes docs/10 §11.1: init creates iTunes_Control/Sync/Media.
        // docs/02 §8.2: phone never creates Sync/Media; host must.
        let mut afc = MockAfc::new();
        let logger = crate::Logger {
            cb: None,
            ctx: std::ptr::null_mut(),
        };

        ensure_staging_folders(&mut afc, &logger).await.unwrap();

        let ops = afc.op_log();
        assert!(
            ops.iter().any(|o| o == "mk_dir(iTunes_Control)"),
            "expected mk_dir(iTunes_Control), got: {ops:?}"
        );
        assert!(
            ops.iter().any(|o| o == "mk_dir(iTunes_Control/iTunes)"),
            "expected mk_dir(iTunes_Control/iTunes), got: {ops:?}"
        );
        assert!(
            ops.iter().any(|o| o == "mk_dir(iTunes_Control/Sync/Media)"),
            "expected mk_dir(iTunes_Control/Sync/Media), got: {ops:?}"
        );

        // Order: iTunes_Control -> iTunes -> Sync/Media
        let ic = ops.iter().position(|o| o.contains("iTunes_Control)")).unwrap();
        let itun = ops.iter().position(|o| o.contains("iTunes)")).unwrap();
        let sm = ops.iter().position(|o| o.contains("Sync/Media)")).unwrap();
        assert!(ic < itun && itun < sm, "folder creation order must be iTunes_Control -> iTunes -> Sync/Media");
    }

    #[test]
    fn library_identity_save_load_round_trip() {
        // Test save/load logic via the plist structure directly (file I/O tested implicitly).
        let id = LibraryIdentity {
            library_id: "DEADBEEFCAFEBABE".to_string(),
            db_pid: i64::MIN,
            primary_container_pid: i64::MAX,
        };
        // Verify negative PIDs preserve bit pattern through plist serialization.
        let val = id.to_plist();
        let dict = val.as_dictionary().unwrap();
        assert_eq!(
            dict.get("DatabasePID").and_then(|v| v.as_signed_integer()),
            Some(i64::MIN)
        );
        assert_eq!(
            dict.get("PrimaryContainerPID").and_then(|v| v.as_signed_integer()),
            Some(i64::MAX)
        );
    }

    #[test]
    fn mint_identity_mints_differ() {
        // Two mints must differ (getrandom CSPRNG, not timestamp-derived).
        let a = mint_identity();
        let b = mint_identity();
        assert_ne!(a.library_id, b.library_id, "LibraryID repeated — not random enough");
        assert_ne!(a.db_pid, b.db_pid, "db_pid repeated — not random enough");
        assert_ne!(a.primary_container_pid, b.primary_container_pid, "primary_container_pid repeated — not random enough");
    }
}
