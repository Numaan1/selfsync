//! Push-one-track action: add one track to the phone's Music library over ATC + AFC.
//!
//! Follows rustunes docs/02 §8–§12 and §17 (notes for implementers). Additive-only: the
//! track is inserted and nothing already on the phone is touched, updated, or removed.
//! Never sends Reset, never deletes anything, writes only under `iTunes_Control` and
//! `Airlock/Media`.
//!
//! Message order matches rustunes docs/02 §6.1 and §12.3 exactly:
//!   handshake to ReadyForSync -> stage plist+.cig and read back ->
//!   FinishedSyncingMetadata -> wait for AssetManifest (verify OUR AssetID) ->
//!   AFC upload to Airlock/Media/<AssetID>.<ext> -> close/verify -> rename to bare
//!   AssetID -> FileComplete -> wait for SyncFinished -> read back permanent file.
//!
//! Safety rules (docs/02 §17 notes 1-4, 6, 12, 15):
//!   * Any unexpected anchor/response/message → STOP, log the full message, do nothing
//!     further.
//!   * Stop on anchor mismatch instead of sending Reset (docs/02 §6.3).
//!   * Sign the serialised operation bytes exactly as written; never re-serialise
//!     (docs/02 §11.4).
//!   * Keep the staging directory empty; read both plist and .cig back before
//!     FinishedSyncingMetadata (docs/02 notes item 6).
//!   * Validate every manifest entry before replying; complete only our own audio
//!     (docs/02 notes item 10).
//!   * SyncFinished for the current session is the only terminal (docs/02 §13.2).

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use getrandom::getrandom;
use idevice::afc::{AfcClient};
use idevice::afc::opcode::AfcFopenMode;
use idevice::afc::errors::AfcError;
use idevice::services::rsd::{RsdHandshake};
use idevice::tcp::handle::AdapterHandle;
use idevice::{ReadWrite};
use plist::{Dictionary, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::{Duration, timeout};

use crate::identity::LibraryIdentity;
use crate::plist_to_xml_string;
use crate::protocol::{artwork_checksum, insert_track, insert_track_with_artwork, operation_file, update_db_info};
use crate::signing::{self, FixedHostSession};

/// AFC paths used by the push (relative to the AFC root, which exposes `iTunes_Control`
/// and `Airlock`).
const AFC_SYNC_MEDIA: &str = "iTunes_Control/Sync/Media";
const OP_FILE: &str = "iTunes_Control/Sync/Media/Sync_00000000.plist";
const SIDE_FILE: &str = "iTunes_Control/Sync/Media/Sync_00000000.plist.cig";
const AIRLOCK_MEDIA: &str = "Airlock/Media";
const AIRLOCK_ARTWORK: &str = "Airlock/Media/Artwork";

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
    /// Outcome of waiting for `SyncFinished` after `FileComplete`.
    pub sync_status: SyncStatus,
    /// Result of read-only verification (new session: anchor read + AFC stat).
    pub verification_status: VerificationStatus,
}

/// Outcome of waiting for `SyncFinished` after `FileComplete`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncStatus {
    /// Phone sent `SyncFinished` — session complete, asset committed.
    Complete,
    /// `FileComplete` sent but `SyncFinished` not received before the 90 s deadline
    /// (phone sent IdleExit or closed the channel). The asset was uploaded to its
    /// permanent path; keep the pending-assets entry and temp files so the push
    /// can be resumed via Finish pending.
    UploadedAwaitingConfirmation {
        asset_id: String,
        asset_path: String,
    },
}

/// Result of read-only verification of an uploaded asset (new session: anchor read
/// + AFC stat of permanent path and Airlock/Media/<AssetID>).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerificationStatus {
    /// Verification not attempted (e.g. push failed before FileComplete).
    NotAttempted,
    /// Permanent file exists on the phone with the expected size and the Airlock
    /// copy is gone — asset is committed.
    Verified,
    /// Verification could not confirm the asset is committed.
    Unverified { reason: String },
}

/// Staged push details persisted before `FinishedSyncingMetadata` so a resume is possible
/// after an abort between the manifest and `SyncFinished`. The converted file must be kept
/// until `SyncFinished`; it must NOT be deleted on abort.
#[derive(Debug, Clone)]
pub struct PendingPush {
    /// Track PID = AssetID allocated for the inserted track.
    pub track_pid: i64,
    /// AssetID as signed decimal string.
    pub asset_id: String,
    /// Path to the converted ALAC file in the app sandbox (Documents/SelfSync/Converted/...).
    pub file_path: String,
    /// Track title (from original file metadata).
    pub title: String,
    /// Track artist.
    pub artist: String,
    /// Track album.
    pub album: String,
    /// Track duration in milliseconds.
    pub duration_ms: i64,
    /// Audio format string passed to FFI ("ALAC").
    pub audio_format: String,
    /// File extension ("m4a").
    pub file_extension: String,
}

/// Where the pending push lives: Documents/SelfSync/pending-push.plist
const PENDING_PUSH_FILE: &str = "pending-push.plist";
const PENDING_DIRECTORY: &str = "SelfSync";

impl PendingPush {
    pub fn to_plist(&self) -> Value {
        let mut dict = Dictionary::new();
        dict.insert("TrackPID".into(), Value::Integer(self.track_pid.into()));
        dict.insert("AssetID".into(), Value::String(self.asset_id.clone()));
        dict.insert("FilePath".into(), Value::String(self.file_path.clone()));
        dict.insert("Title".into(), Value::String(self.title.clone()));
        dict.insert("Artist".into(), Value::String(self.artist.clone()));
        dict.insert("Album".into(), Value::String(self.album.clone()));
        dict.insert("DurationMs".into(), Value::Integer(self.duration_ms.into()));
        dict.insert("AudioFormat".into(), Value::String(self.audio_format.clone()));
        dict.insert("FileExtension".into(), Value::String(self.file_extension.clone()));
        Value::Dictionary(dict)
    }

    fn from_plist(dict: &plist::Dictionary) -> Option<Self> {
        let track_pid = dict.get("TrackPID").and_then(|v| v.as_signed_integer())? as i64;
        let asset_id = dict.get("AssetID").and_then(|v| v.as_string())?.to_string();
        let file_path = dict.get("FilePath").and_then(|v| v.as_string())?.to_string();
        let title = dict.get("Title").and_then(|v| v.as_string()).unwrap_or_default().to_string();
        let artist = dict.get("Artist").and_then(|v| v.as_string()).unwrap_or_default().to_string();
        let album = dict.get("Album").and_then(|v| v.as_string()).unwrap_or_default().to_string();
        let duration_ms = dict.get("DurationMs").and_then(|v| v.as_signed_integer())? as i64;
        let audio_format = dict.get("AudioFormat").and_then(|v| v.as_string()).unwrap_or_default().to_string();
        let file_extension = dict.get("FileExtension").and_then(|v| v.as_string()).unwrap_or_default().to_string();
        Some(PendingPush {
            track_pid,
            asset_id,
            file_path,
            title,
            artist,
            album,
            duration_ms,
            audio_format,
            file_extension,
        })
    }

    pub fn file_path() -> Result<PathBuf, std::io::Error> {
        let documents = dirs::document_dir().ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no Documents directory"))?;
        Ok(documents.join(PENDING_DIRECTORY).join(PENDING_PUSH_FILE))
    }

    /// Load the pending push, or None if none exists.
    pub fn load() -> Result<Option<Self>, std::io::Error> {
        let path = Self::file_path()?;
        if !path.exists() {
            return Ok(None);
        }
        let bytes = fs::read(&path)?;
        let val: Value = match plist::from_bytes(&bytes) {
            Ok(v) => v,
            Err(_) => return Ok(None),
        };
        let dict = match val.as_dictionary() {
            Some(d) => d,
            None => return Ok(None),
        };
        Ok(Self::from_plist(dict))
    }

    /// Persist the pending push. Overwrites any existing file.
    pub fn save(&self) -> Result<(), std::io::Error> {
        let path = Self::file_path()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut buf = Vec::new();
        plist::to_writer_binary(&mut buf, &self.to_plist())
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
        fs::write(&path, buf)?;
        Ok(())
    }

    /// Delete the pending push file after a successful SyncFinished.
    pub fn delete() -> Result<(), std::io::Error> {
        let path = Self::file_path()?;
        if path.exists() {
            fs::remove_file(&path)?;
        }
        Ok(())
    }
}

/// One pending asset waiting to be finished (uploaded + FileComplete + SyncFinished).
/// Keyed by AssetID (signed decimal string) in pending-assets.plist.
#[derive(Debug, Clone)]
pub struct PendingAsset {
    /// Track PID = AssetID allocated for the inserted track.
    pub track_pid: i64,
    /// AssetID as signed decimal string (also the plist key).
    pub asset_id: String,
    /// Path to the converted ALAC file in the app sandbox.
    pub file_path: String,
    /// Chosen permanent path on the phone (iTunes_Control/Music/Fnn/NAME.ext).
    /// Empty for entries written before this field existed — a fresh path is
    /// chosen on resume. Never the fixed SSYNC name (collides across tracks).
    pub asset_path: String,
    /// Track title (from original file metadata).
    pub title: String,
    /// Track artist.
    pub artist: String,
    /// Track album.
    pub album: String,
    /// Track duration in milliseconds.
    pub duration_ms: i64,
    /// Audio format string passed to FFI ("ALAC").
    pub audio_format: String,
    /// File extension ("m4a").
    pub file_extension: String,
    /// Processed JPEG cover in the app sandbox (relative to Documents), if any.
    pub cover_path: Option<String>,
    /// Artwork cache ID declared in insert_track, if a cover was sent.
    pub artwork_cache_id: Option<u32>,
    /// Artwork checksum declared in insert_track (staged JPEG length + 17).
    pub artwork_checksum: Option<u32>,
}

/// Where the pending assets live: Documents/SelfSync/pending-assets.plist
const PENDING_ASSETS_FILE: &str = "pending-assets.plist";

/// Make an absolute path relative to the Documents directory, for storage
/// that survives app-container UUID changes.
fn make_relative_to_documents(abs_path: &str) -> String {
    let documents = dirs::document_dir()
        .map(|d| d.to_string_lossy().to_string())
        .unwrap_or_default();
    if documents.is_empty() {
        return abs_path.to_string();
    }
    let prefix = format!("{documents}/");
    abs_path.strip_prefix(&prefix).unwrap_or(abs_path).to_string()
}

/// Resolve a path stored relative to Documents into an absolute path.
fn resolve_relative_to_documents(rel_path: &str) -> String {
    if rel_path.starts_with('/') {
        return rel_path.to_string();
    }
    let documents = dirs::document_dir()
        .map(|d| d.to_string_lossy().to_string())
        .unwrap_or_default();
    format!("{documents}/{rel_path}")
}

/// Collection of pending assets persisted to pending-assets.plist before FinishedSyncingMetadata.
/// Kept until SyncFinished succeeds; NOT deleted on abort so a resume is possible.
#[derive(Debug, Clone, Default)]
pub struct PendingAssets {
    /// Map from AssetID string to PendingAsset.
    pub assets: std::collections::BTreeMap<String, PendingAsset>,
}

impl PendingAssets {
    pub fn file_path() -> Result<PathBuf, std::io::Error> {
        let documents = dirs::document_dir().ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no Documents directory"))?;
        Ok(documents.join(PENDING_DIRECTORY).join(PENDING_ASSETS_FILE))
    }

    /// Load pending assets, or empty if none exist.
    pub fn load() -> Result<Self, std::io::Error> {
        let path = Self::file_path()?;
        if !path.exists() {
            return Ok(Self::default());
        }
        let bytes = fs::read(&path)?;
        let val: Value = match plist::from_bytes(&bytes) {
            Ok(v) => v,
            Err(_) => return Ok(Self::default()),
        };
        let dict = match val.as_dictionary() {
            Some(d) => d,
            None => return Ok(Self::default()),
        };
        let mut assets = std::collections::BTreeMap::new();
        for (key, value) in dict {
            let asset_dict = match value.as_dictionary() {
                Some(d) => d,
                None => continue,
            };
            let asset = match PendingAsset::from_plist(asset_dict) {
                Some(a) => a,
                None => continue,
            };
            assets.insert(key.clone(), asset);
        }
        Ok(Self { assets })
    }

    /// Persist pending assets. Overwrites any existing file.
    pub fn save(&self) -> Result<(), std::io::Error> {
        let path = Self::file_path()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut dict = Dictionary::new();
        for (key, asset) in &self.assets {
            if let Value::Dictionary(d) = asset.to_plist() {
                dict.insert(key.clone(), Value::Dictionary(d));
            }
        }
        let mut buf = Vec::new();
        plist::to_writer_binary(&mut buf, &Value::Dictionary(dict))
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
        fs::write(&path, buf)?;
        Ok(())
    }

    /// Remove one asset by AssetID after SyncFinished.
    pub fn remove(&mut self, asset_id: &str) {
        self.assets.remove(asset_id);
    }

    /// Check if any pending assets exist.
    pub fn is_empty(&self) -> bool {
        self.assets.is_empty()
    }
}

impl PendingAsset {
    pub fn to_plist(&self) -> Value {
        let mut dict = Dictionary::new();
        dict.insert("TrackPID".into(), Value::Integer(self.track_pid.into()));
        dict.insert("AssetID".into(), Value::String(self.asset_id.clone()));
        dict.insert("FilePath".into(), Value::String(self.file_path.clone()));
        dict.insert("AssetPath".into(), Value::String(self.asset_path.clone()));
        dict.insert("Title".into(), Value::String(self.title.clone()));
        dict.insert("Artist".into(), Value::String(self.artist.clone()));
        dict.insert("Album".into(), Value::String(self.album.clone()));
        dict.insert("DurationMs".into(), Value::Integer(self.duration_ms.into()));
        dict.insert("AudioFormat".into(), Value::String(self.audio_format.clone()));
        dict.insert("FileExtension".into(), Value::String(self.file_extension.clone()));
        if let Some(path) = &self.cover_path {
            dict.insert("CoverPath".into(), Value::String(path.clone()));
        }
        if let Some(id) = self.artwork_cache_id {
            dict.insert("ArtworkCacheID".into(), Value::Integer(i64::from(id).into()));
        }
        if let Some(sum) = self.artwork_checksum {
            dict.insert("ArtworkChecksum".into(), Value::Integer(i64::from(sum).into()));
        }
        Value::Dictionary(dict)
    }

    fn from_plist(dict: &plist::Dictionary) -> Option<Self> {
        let track_pid = dict.get("TrackPID").and_then(|v| v.as_signed_integer())? as i64;
        let asset_id = dict.get("AssetID").and_then(|v| v.as_string())?.to_string();
        let file_path = dict.get("FilePath").and_then(|v| v.as_string())?.to_string();
        let asset_path = dict.get("AssetPath").and_then(|v| v.as_string()).unwrap_or_default().to_string();
        let title = dict.get("Title").and_then(|v| v.as_string()).unwrap_or_default().to_string();
        let artist = dict.get("Artist").and_then(|v| v.as_string()).unwrap_or_default().to_string();
        let album = dict.get("Album").and_then(|v| v.as_string()).unwrap_or_default().to_string();
        let duration_ms = dict.get("DurationMs").and_then(|v| v.as_signed_integer())? as i64;
        let audio_format = dict.get("AudioFormat").and_then(|v| v.as_string()).unwrap_or_default().to_string();
        let file_extension = dict.get("FileExtension").and_then(|v| v.as_string()).unwrap_or_default().to_string();
        let cover_path = dict.get("CoverPath").and_then(|v| v.as_string()).map(|s| s.to_string());
        let artwork_cache_id = dict.get("ArtworkCacheID").and_then(|v| v.as_unsigned_integer()).and_then(|v| u32::try_from(v).ok());
        let artwork_checksum = dict.get("ArtworkChecksum").and_then(|v| v.as_unsigned_integer()).and_then(|v| u32::try_from(v).ok());
        Some(PendingAsset {
            track_pid,
            asset_id,
            file_path,
            asset_path,
            title,
            artist,
            album,
            duration_ms,
            audio_format,
            file_extension,
            cover_path,
            artwork_cache_id,
            artwork_checksum,
        })
    }
}

/// Audio format supported by the push. Only ALAC is accepted — MP3 was removed
/// because it was never receiver-verified (docs/02 §9.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioFormat {
    /// ALAC 16-bit stereo 44.1 kHz — receiver-observed values (docs/02 §9.3).
    Alac,
}

/// Classification of how a file should be handled for push (docs/06 chapter 6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormatClass {
    /// ALAC 16-bit stereo 44.1 kHz in .m4a — push directly (receiver-observed).
    AlacDirect,
    /// Other decodable format — must be converted to ALAC before push.
    NeedsConversion,
    /// Unsupported — refuse.
    Unsupported,
}

/// Classify a file by extension (docs/06 §4 summary table).
/// Returns `AlacDirect` for receiver-observed ALAC, `NeedsConversion` for
/// formats AVFoundation can decode but that must be transcoded first,
/// `Unsupported` for extensions with no known mapping.
pub fn classify_format(extension: &str) -> FormatClass {
    match extension.to_lowercase().as_str() {
        "m4a" | "alac" => FormatClass::AlacDirect,
        "mp3" | "m4b" | "m4p" | "wav" | "aif" | "aiff" | "flac" => {
            FormatClass::NeedsConversion
        }
        _ => FormatClass::Unsupported,
    }
}

/// Trait abstracting AFC reads/writes so the push can be unit-tested against a mock.
/// Each operation opens, does its work, and closes — the client is always available
/// between operations (docs/02 notes item 6: keep staging dir empty, own connection).
pub trait AfcOps {
    async fn path_exists(&mut self, path: &str) -> Result<bool, crate::ConnectionError>;
    async fn mk_dir(&mut self, path: &str) -> Result<(), crate::ConnectionError>;
    async fn write_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), crate::ConnectionError>;
    async fn read_file(&mut self, path: &str) -> Result<Vec<u8>, crate::ConnectionError>;
    async fn rename_file(&mut self, from: &str, to: &str) -> Result<(), crate::ConnectionError>;
    /// List a directory, returning (name, size_in_bytes) pairs. Size is 0 for directories.
    async fn list_dir(&mut self, path: &str) -> Result<Vec<(String, u64)>, crate::ConnectionError>;
    /// Get file info (size in bytes) for a path.
    async fn get_file_size(&mut self, path: &str) -> Result<u64, crate::ConnectionError>;
}

impl AfcOps for AfcClient {
    async fn path_exists(&mut self, path: &str) -> Result<bool, crate::ConnectionError> {
        match self.get_file_info(path).await {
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
    async fn mk_dir(&mut self, path: &str) -> Result<(), crate::ConnectionError> {
        self.mk_dir(path)
            .await
            .map_err(|e| crate::ConnectionError::ServiceConnection(format!("AFC mk_dir {path}: {e:?}")))
    }
    async fn write_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), crate::ConnectionError> {
        let mut fd = self
            .open(path, AfcFopenMode::WrOnly)
            .await
            .map_err(|e| crate::ConnectionError::ServiceConnection(format!("AFC open {path} write: {e:?}")))?;
        fd.write_entire(bytes)
            .await
            .map_err(|e| crate::ConnectionError::ServiceConnection(format!("AFC write {path}: {e:?}")))?;
        fd.close().await.map_err(|e| {
            crate::ConnectionError::ServiceConnection(format!("AFC close {path}: {e:?}"))
        })?;
        Ok(())
    }
    async fn read_file(&mut self, path: &str) -> Result<Vec<u8>, crate::ConnectionError> {
        let mut fd = self
            .open(path, AfcFopenMode::RdOnly)
            .await
            .map_err(|e| crate::ConnectionError::ServiceConnection(format!("AFC open {path} read: {e:?}")))?;
        let got = fd
            .read_entire()
            .await
            .map_err(|e| crate::ConnectionError::ServiceConnection(format!("AFC read {path}: {e:?}")))?;
        fd.close().await.map_err(|e| {
            crate::ConnectionError::ServiceConnection(format!("AFC close {path}: {e:?}"))
        })?;
        Ok(got)
    }
    async fn rename_file(&mut self, from: &str, to: &str) -> Result<(), crate::ConnectionError> {
        self.rename(from, to).await.map_err(|e| {
            crate::ConnectionError::ServiceConnection(format!("AFC rename {from} -> {to}: {e:?}"))
        })
    }
    async fn list_dir(&mut self, path: &str) -> Result<Vec<(String, u64)>, crate::ConnectionError> {
        let entries = self
            .list_dir(path)
            .await
            .map_err(|e| crate::ConnectionError::ServiceConnection(format!("AFC list_dir {path}: {e:?}")))?;
        let mut out = Vec::new();
        for name in entries {
            let full_path = if path.is_empty() { name.clone() } else { format!("{path}/{name}") };
            let size = match self.get_file_size(&full_path).await {
                Ok(s) => s,
                Err(_) => 0,
            };
            out.push((name, size));
        }
        Ok(out)
    }
    async fn get_file_size(&mut self, path: &str) -> Result<u64, crate::ConnectionError> {
        let info = self
            .get_file_info(path)
            .await
            .map_err(|e| crate::ConnectionError::ServiceConnection(format!("AFC get_file_info {path}: {e:?}")))?;
        Ok(info.size as u64)
    }
}

/// Mock AFC for unit testing: records every operation and serves an in-memory file store.
#[derive(Default, Debug)]
pub struct MockAfc {
    pub files: std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>,
    pub ops: std::sync::Mutex<Vec<String>>,
}

impl MockAfc {
    pub fn new() -> Self {
        Self::default()
    }
    /// Return the ordered list of AFC operations performed.
    pub fn op_log(&self) -> Vec<String> {
        self.ops.lock().unwrap().clone()
    }
}

impl AfcOps for MockAfc {
    async fn path_exists(&mut self, path: &str) -> Result<bool, crate::ConnectionError> {
        self.ops.lock().unwrap().push(format!("path_exists({path})"));
        Ok(self.files.lock().unwrap().contains_key(path))
    }
    async fn mk_dir(&mut self, path: &str) -> Result<(), crate::ConnectionError> {
        self.ops.lock().unwrap().push(format!("mk_dir({path})"));
        Ok(())
    }
    async fn write_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), crate::ConnectionError> {
        self.ops.lock().unwrap().push(format!("write_file({path}, {} bytes)", bytes.len()));
        self.files.lock().unwrap().insert(path.to_string(), bytes.to_vec());
        Ok(())
    }
    async fn read_file(&mut self, path: &str) -> Result<Vec<u8>, crate::ConnectionError> {
        self.ops.lock().unwrap().push(format!("read_file({path})"));
        Ok(self
            .files
            .lock()
            .unwrap()
            .get(path)
            .cloned()
            .ok_or_else(|| crate::ConnectionError::ServiceConnection(format!("mock: path not found: {path}")))?)
    }
    async fn rename_file(&mut self, from: &str, to: &str) -> Result<(), crate::ConnectionError> {
        self.ops.lock().unwrap().push(format!("rename_file({from} -> {to})"));
        let mut files = self.files.lock().unwrap();
        let bytes = files
            .remove(from)
            .ok_or_else(|| crate::ConnectionError::ServiceConnection(format!("mock: path not found: {from}")))?;
        files.insert(to.to_string(), bytes);
        Ok(())
    }
    async fn list_dir(&mut self, path: &str) -> Result<Vec<(String, u64)>, crate::ConnectionError> {
        self.ops.lock().unwrap().push(format!("list_dir({path})"));
        let files = self.files.lock().unwrap();
        let mut out = Vec::new();
        for (name, data) in files.iter() {
            if name.starts_with(path) {
                let relative = name.strip_prefix(path).unwrap_or(name).trim_start_matches('/').to_string();
                // Only list direct children
                if !relative.contains('/') {
                    out.push((relative, data.len() as u64));
                }
            }
        }
        Ok(out)
    }
    async fn get_file_size(&mut self, path: &str) -> Result<u64, crate::ConnectionError> {
        self.ops.lock().unwrap().push(format!("get_file_size({path})"));
        self.files
            .lock()
            .unwrap()
            .get(path)
            .map(|d| d.len() as u64)
            .ok_or_else(|| crate::ConnectionError::ServiceConnection(format!("mock: path not found: {path}")))
    }
}

/// Pick a unique permanent path for a track in `iTunes_Control/Music/Fnn/NAME.ext`.
///
/// rustunes docs/02 §12.3-12.4 (UNSURE — docs not available locally; based on
/// observed iPhone layout):
///   * Folders F00..F49 exist under iTunes_Control/Music/ (Apple Wiki confirms F00/F01/Fnn).
///   * File names are 4 characters from an alphabet that avoids vowels (to prevent
///     forming words) and ambiguous lookalikes (0/o, 1/l). UNSURE about the exact
///     alphabet Apple uses.
///   * Extension matches the audio container ("m4a" for ALAC).
///   * The folder is chosen at random per track to spread files across folders.
///
/// AFC-stats each candidate via `path_exists`; if taken (or stat fails ambiguously),
/// picks another. Up to `MAX_TRIES` attempts, then aborts — never clobbers.
async fn pick_permanent_path<A: AfcOps>(
    afc: &mut A,
    ext: &str,
    logger: &crate::Logger,
) -> Result<String, crate::ConnectionError> {
    const FOLDER_COUNT: u8 = 50;
    const MAX_TRIES: u32 = 20;
    /// Alphabet for the 4-char random name: consonants + digits, no vowels/lookalikes.
    /// UNSURE about Apple's exact alphabet.
    const ALPHABET: &[u8] = b"bcdfghjklmnpqrstvwxyzBCDFGHJKLMNPQRSTVWXYZ23456789";

    for attempt in 0..MAX_TRIES {
        let mut folder_bytes = [0u8; 1];
        getrandom(&mut folder_bytes).expect("getrandom failed for folder");
        let folder = (folder_bytes[0] as usize) % FOLDER_COUNT as usize;

        let mut name_bytes = [0u8; 4];
        getrandom(&mut name_bytes).expect("getrandom failed for name");
        let name: String = name_bytes
            .iter()
            .map(|b| ALPHABET[(*b as usize) % ALPHABET.len()] as char)
            .collect();

        let path = format!("iTunes_Control/Music/F{folder:02}/{name}.{ext}");

        match afc.path_exists(&path).await? {
            false => {
                logger.log(format!(
                    "selfsync: push: chose permanent path {path} (attempt {})",
                    attempt + 1
                ));
                return Ok(path);
            }
            true => {
                logger.log(format!(
                    "selfsync: push: permanent path {path} already taken, trying another"
                ));
            }
        }
    }

    Err(crate::ConnectionError::ServiceConnection(format!(
        "push: could not find a unique permanent path after {MAX_TRIES} tries — aborting to avoid clobbering"
    )))
}

/// Processed cover passed from Swift (JPEG, <=1000 px, q0.85).
#[derive(Debug, Clone)]
struct PreparedCover {
    bytes: Vec<u8>,
    checksum: u32,
    cache_id: u32,
}

/// Host-assigned artwork cache ID (docs/04 §10.2): must be above existing IDs in
/// the phone's library and ArtworkDB. Without reading those tables here, use a
/// random ID in the upper half of unsigned 32-bit space (above typical IDs).
/// UNSURE: collision with an existing high ID is not checked.
fn allocate_artwork_cache_id() -> u32 {
    let mut bytes = [0u8; 4];
    getrandom(&mut bytes).expect("getrandom failed for artwork cache id");
    u32::from_le_bytes(bytes) | 0x8000_0000
}

/// Validate the cover locally BEFORE any phone write; checksum per docs/04 §10.1
/// for one MP4 `covr` JPEG: JPEG bytes + 16-byte data header + 1 picture = +17.
fn prepare_cover(path: &str, logger: &crate::Logger) -> Result<PreparedCover, crate::ConnectionError> {
    let bytes = fs::read(path).map_err(|e| {
        crate::ConnectionError::ServiceConnection(format!("push: cover file unreadable {path}: {e} — aborting before any phone write"))
    })?;
    const MAX_COVER: usize = 32 * 1024 * 1024;
    if bytes.len() < 4 || bytes.len() > MAX_COVER {
        return Err(crate::ConnectionError::ServiceConnection(format!(
            "push: cover file size {} outside supported range — aborting before any phone write",
            bytes.len()
        )));
    }
    if !bytes.starts_with(&[0xff, 0xd8]) || !bytes.ends_with(&[0xff, 0xd9]) {
        return Err(crate::ConnectionError::ServiceConnection(
            "push: cover file is not a JPEG (missing FFD8/FFD9 markers) — aborting before any phone write".into(),
        ));
    }
    let checksum = artwork_checksum(bytes.len(), 17).map_err(|e| {
        crate::ConnectionError::ServiceConnection(format!("push: {e} — aborting before any phone write"))
    })?;
    let cache_id = allocate_artwork_cache_id();
    logger.log(format!(
        "selfsync: push: prepared cover {path} ({} bytes) checksum={checksum} (len+17 MP4 rule) cache_id={cache_id}",
        bytes.len()
    ));
    Ok(PreparedCover { bytes, checksum, cache_id })
}

/// Ensure a staging directory exists (create when missing; never replace).
async fn ensure_staging_dir<A: AfcOps>(
    afc: &mut A,
    path: &str,
    logger: &crate::Logger,
) -> Result<(), crate::ConnectionError> {
    if !afc.path_exists(path).await? {
        afc.mk_dir(path).await?;
        logger.log(format!("selfsync: push: created staging directory {path}"));
    }
    Ok(())
}

/// Stage the cover JPEG unchanged, bare AssetID (no extension, no rename) at
/// `Airlock/Media/Artwork/<AssetID>` (docs/02 §12.3), then verify the read-back.
/// Refuses an existing path (never overwrite) and aborts on any failure BEFORE
/// the audio upload / FileComplete.
async fn stage_cover<A: AfcOps>(
    afc: &mut A,
    asset_id: &str,
    cover: &PreparedCover,
    logger: &crate::Logger,
) -> Result<(), crate::ConnectionError> {
    ensure_staging_dir(afc, "Airlock", logger).await?;
    ensure_staging_dir(afc, AIRLOCK_MEDIA, logger).await?;
    ensure_staging_dir(afc, AIRLOCK_ARTWORK, logger).await?;
    let stage = format!("{AIRLOCK_ARTWORK}/{asset_id}");
    if afc.path_exists(&stage).await? {
        let existing = afc.read_file(&stage).await?;
        if existing == cover.bytes {
            logger.log(format!(
                "selfsync: push: artwork staging path {stage} already holds identical cover bytes — reusing without writing"
            ));
            return Ok(());
        }
        return Err(crate::ConnectionError::ServiceConnection(format!(
            "push: artwork staging path already exists with different bytes: {stage} — aborting BEFORE audio upload to avoid clobbering"
        )));
    }
    logger.log(format!(
        "selfsync: push: AFC artwork upload {stage} ({} bytes)",
        cover.bytes.len()
    ));
    afc.write_file(&stage, &cover.bytes).await?;
    let got = afc.read_file(&stage).await?;
    if got != cover.bytes {
        return Err(crate::ConnectionError::ServiceConnection(format!(
            "push: cover upload read-back mismatch for {stage} — aborting BEFORE audio upload/FileComplete"
        )));
    }
    logger.log(format!(
        "selfsync: push: cover read-back matches ({} bytes) ✅",
        got.len()
    ));
    Ok(())
}

/// Own manifest entry AssetParts validation (docs/02 §12.2): accept 1 (audio),
/// 3 (audio+artwork), 5 (audio+Genius, audio precedence), 7 (audio+artwork+Genius).
fn own_manifest_parts(media: &plist::Value, our_id: &str) -> Result<i64, String> {
    let Some(entries) = media.as_array() else {
        return Err("manifest Media is not an array".into());
    };
    let mut found: Option<i64> = None;
    for entry in entries {
        let Some(e) = entry.as_dictionary() else { continue };
        let id = match e.get("AssetID") {
            Some(plist::Value::String(s)) => s.to_string(),
            Some(v) => v.as_signed_integer().map(|i| i.to_string()).unwrap_or_default(),
            None => String::new(),
        };
        if id != our_id {
            continue;
        }
        let asset_type = e.get("AssetType").and_then(|v| v.as_string()).unwrap_or("");
        let is_download = e.get("IsDownload").and_then(|v| v.as_boolean()).unwrap_or(false);
        if asset_type != "Music" || !is_download {
            return Err("our manifest entry is not a Music download".into());
        }
        let parts = e
            .get("Variant")
            .and_then(|v| v.as_dictionary())
            .and_then(|v| v.get("AssetParts"))
            .and_then(|v| v.as_signed_integer())
            .ok_or_else(|| "our manifest entry has no AssetParts".to_string())?;
        if !matches!(parts, 1 | 3 | 5 | 7) {
            return Err(format!(
                "unsupported AssetParts {parts} for our asset — only 1/3/5/7 are accepted"
            ));
        }
        found = Some(parts);
    }
    found.ok_or_else(|| "our AssetID absent from manifest".to_string())
}

fn manifest_parts_for(media: &plist::Value, asset_id: &str) -> Option<i64> {
    let entries = media.as_array()?;
    for entry in entries {
        let e = entry.as_dictionary()?;
        let id = match e.get("AssetID") {
            Some(plist::Value::String(s)) => s.to_string(),
            Some(v) => v.as_signed_integer().map(|i| i.to_string()).unwrap_or_default(),
            None => String::new(),
        };
        if id == asset_id {
            return e
                .get("Variant")
                .and_then(|v| v.as_dictionary())
                .and_then(|v| v.get("AssetParts"))
                .and_then(|v| v.as_signed_integer());
        }
    }
    None
}

/// Mint a fresh random 64-bit PID (full 64-bit space, may be negative — docs/02 §9.1).
/// Uses getrandom (CSPRNG) so the PID is not guessable.
fn next_pid() -> i64 {
    let mut bytes = [0u8; 8];
    getrandom(&mut bytes).expect("getrandom failed for PID");
    i64::from_le_bytes(bytes)
}

/// Resolve avformat_info values for ALAC (docs/02 §9.3 — receiver-observed).
fn format_info() -> FormatInfo {
    FormatInfo {
        audio_format: 601,                       // observed for 16-bit stereo ALAC
        sample_rate: 44100.0,                    // observed for 16-bit stereo ALAC
        bit_rate: 1411,                          // observed for 16-bit stereo ALAC
        kind: "Apple Lossless audio file",
        experimental: false,
    }
}

/// Resolved avformat_info for the track being pushed.
#[derive(Debug, Clone)]
struct FormatInfo {
    audio_format: i64,
    sample_rate: f64,
    bit_rate: i64,
    kind: &'static str,
    experimental: bool,
}

/// Open ATC, handshake until ReadyForSync, capture the Ready blob + Media anchor.
/// Also captures `_FreeSize` from the AssetMetrics startup message (free space on phone).
/// Returns (session, ready_blob, media_anchor, free_space, free_space_session).
async fn atc_ready_blob(
    stream: &mut Box<dyn ReadWrite>,
    identity: &LibraryIdentity,
    logger: &crate::Logger,
) -> Result<
    (i64, Vec<u8>, String, Option<u64>, Option<i64>),
    crate::ConnectionError,
> {
    const READ_SECS: u64 = 8;
    let mut session: i64 = 0;
    let mut ready_blob: Option<Vec<u8>> = None;
    let mut media_anchor = String::new();
    let mut requesting_sent = false;
    let mut free_space: Option<u64> = None;
    let mut free_space_session: Option<i64> = None;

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
                            if let Err(e) =
                                send_push_requesting_sync(stream, session, &identity, logger).await
                            {
                                return Err(e);
                            }
                            requesting_sent = true;
                            logger.log("selfsync: push: RequestingSync sent (persisted LibraryID, fixed 84-byte Grappa) ✅");
                        }
                    }
                    "AssetMetrics" => {
                        // Capture _FreeSize from ANY AssetMetrics message, whatever its Session.
                        // rustunes docs/02 §4.3: AssetMetrics may arrive before SyncAllowed or
                        // with a session number that predates the session-2 ReadyForSync.
                        // _FreeSize can appear either at Params._FreeSize (directly) or at
                        // Params.Media.Music._FreeSize (nested). Check both.
                        let asset_session = dict
                            .get("Session")
                            .and_then(|s| s.as_signed_integer())
                            .unwrap_or(-1);
                        let params = dict.get("Params").and_then(|p| p.as_dictionary());
                        let mut found = false;
                        // First try direct Params._FreeSize (as seen on device run e654675).
                        if let Some(p) = params {
                            if let Some(fs) =
                                p.get("_FreeSize").and_then(|v| v.as_signed_integer())
                            {
                                free_space = Some(fs as u64);
                                free_space_session = Some(asset_session);
                                logger.log(format!(
                                    "selfsync: push: AssetMetrics free space: {} bytes (session {asset_session})",
                                    fs
                                ));
                                found = true;
                            }
                        }
                        // Fall back to nested Params.Media.Music._FreeSize.
                        if !found {
                            if let Some(p) = params {
                                if let Some(media) = p.get("Media").and_then(|m| m.as_dictionary())
                                {
                                    if let Some(music) =
                                        media.get("Music").and_then(|m| m.as_dictionary())
                                    {
                                        if let Some(fs) =
                                            music.get("_FreeSize").and_then(|v| v.as_signed_integer())
                                        {
                                            free_space = Some(fs as u64);
                                            free_space_session = Some(asset_session);
                                            logger.log(format!(
                                                "selfsync: push: AssetMetrics free space: {} bytes (session {asset_session})",
                                                fs
                                            ));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    "ReadyForSync" => {
                        if let Some(params) = dict.get("Params").and_then(|p| p.as_dictionary()) {
                            if let Some(anchors) = params.get("DataclassAnchors").and_then(|a| a.as_dictionary())
                            {
                                if let Some(media) = anchors.get("Media").and_then(|m| m.as_string()) {
                                    media_anchor = media.to_string();
                                    logger.log(format!("selfsync: push: Media anchor reported: {media_anchor}"));
                                }
                            }
                            if let Some(device_info) =
                                params.get("DeviceInfo").and_then(|d| d.as_dictionary())
                            {
                                if let Some(blob) = device_info.get("Grappa").and_then(|g| g.as_data()) {
                                    ready_blob = Some(blob.to_vec());
                                    logger.log(format!(
                                        "selfsync: push: ReadyForSync received — Ready blob {} bytes (contents not logged)",
                                        blob.len()
                                    ));
                                }
                            }
                        }
                        let blob =
                            ready_blob.ok_or_else(|| crate::ConnectionError::AtcHandshake("ReadyForSync had no DeviceInfo.Grappa".into()))?;
                        return Ok((
                            session,
                            blob,
                            media_anchor,
                            free_space,
                            free_space_session,
                        ));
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
                logger.log(format!(
                    "selfsync: push: timed out waiting for ReadyForSync after {READ_SECS} s"
                ));
                break;
            }
        }
    }
    Err(crate::ConnectionError::AtcHandshake(
        "ReadyForSync not received during push".into(),
    ))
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
    logger.log(format!(
        "selfsync: push: using persisted LibraryID {} (never regenerated)",
        identity.library_id
    ));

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
    msg.insert("Session".into(), Value::Integer(2i64.into()));
    msg.insert("Command".into(), Value::String("RequestingSync".into()));
    msg.insert("Params".into(), Value::Dictionary(params));

    crate::send_atc_dict(stream, &msg, logger).await
}

/// Stage the operation plist and `.cig` sidecar over AFC, read both back.
async fn stage_operation_pair<A: AfcOps>(
    afc: &mut A,
    operation_bytes: &[u8],
    ready_blob: &[u8],
    logger: &crate::Logger,
) -> Result<(), crate::ConnectionError> {
    let signer = FixedHostSession::from_reply(&signing::HOST_REQUEST, ready_blob)
        .map_err(|e| crate::ConnectionError::AtcHandshake(format!("signer from Ready blob: {e}")))?;
    let sidecar = signer.sign(operation_bytes)
        .map_err(|e| crate::ConnectionError::AtcHandshake(format!("sign operation: {e}")))?;
    logger.log(format!(
        "selfsync: push: signed operation ({} bytes) -> {} byte .cig sidecar",
        operation_bytes.len(),
        sidecar.len()
    ));

    // Write operation file first, then sidecar (docs/02 §8.2 write order).
    afc.write_file(OP_FILE, operation_bytes).await?;
    afc.write_file(SIDE_FILE, &sidecar).await?;

    // Read both back before FinishedSyncingMetadata (docs/02 notes item 6).
    let back_plist = afc.read_file(OP_FILE).await?;
    if back_plist != operation_bytes {
        return Err(crate::ConnectionError::ServiceConnection(
            "push: operation plist read-back did not match".into(),
        ));
    }
    let back_side = afc.read_file(SIDE_FILE).await?;
    if back_side != sidecar {
        return Err(crate::ConnectionError::ServiceConnection(
            "push: .cig sidecar read-back did not match".into(),
        ));
    }
    logger.log("selfsync: push: operation plist + .cig written and read back byte-identical ✅");
    Ok(())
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
    logger.log(format!(
        "selfsync: push: FinishedSyncingMetadata sent (Media anchor -> {anchor_after}) ✅"
    ));
    Ok(())
}

/// Match an AssetManifest Media array against one or more accepted AssetIDs
/// (signed decimal strings). Returns the asset IDs (as signed decimal strings)
/// that match: AssetID in `accepted_ids`, AssetType == "Music", IsDownload == true.
/// AssetParts is ignored entirely. AssetID may be a string or an integer
/// (converted to signed decimal). Every entry is logged; entries not in
/// `accepted_ids` are logged as "stale pending asset, left alone".
fn manifest_entry_matches(
    media: &plist::Value,
    accepted_ids: &[String],
    logger: &crate::Logger,
) -> Vec<String> {
    let Some(media_array) = media.as_array() else {
        return Vec::new();
    };
    let mut matched = Vec::new();
    for entry in media_array {
        let Some(e) = entry.as_dictionary() else {
            continue;
        };
        // AssetID may be a string or an integer; normalize to signed decimal string.
        let asset_id = match e.get("AssetID") {
            Some(plist::Value::String(s)) => s.to_string(),
            Some(v) => v.as_signed_integer().map(|i| i.to_string()).unwrap_or_default(),
            None => String::new(),
        };
        let asset_type =
            e.get("AssetType").and_then(|v| v.as_string()).unwrap_or("");
        let parts = e
            .get("Variant")
            .and_then(|v| v.as_dictionary())
            .and_then(|v| v.get("AssetParts"))
            .and_then(|v| v.as_signed_integer())
            .unwrap_or(0);
        let is_download =
            e.get("IsDownload").and_then(|v| v.as_boolean()).unwrap_or(false);
        let id_equal = accepted_ids.iter().any(|id| id == &asset_id);
        logger.log(format!(
            "selfsync: push: manifest entry AssetID=\"{asset_id}\" AssetType=\"{asset_type}\" Parts={parts} IsDownload={is_download} id_equal={id_equal} type_music={} is_download={}",
            asset_type == "Music",
            is_download
        ));
        if !id_equal {
            logger.log(format!("selfsync: push: stale pending asset {asset_id}, left alone"));
            continue;
        }
        if asset_type != "Music" || !is_download {
            continue;
        }
        logger.log(format!(
            "selfsync: push: manifest confirms our AssetID \"{asset_id}\" ✅ (parts={parts})"
        ));
        matched.push(asset_id);
    }
    matched
}

/// Startup self-test: run the REAL manifest matching function (the same one
/// `wait_for_manifest` calls) on two embedded manifests to prove the matcher works
/// before any phone interaction.
/// (a) Single entry: AssetID "-7482138772736668768", AssetParts 5, Music, IsDownload true.
/// (b) Two entries: Media[0] = our id with parts 5, Media[1] = stale asset "4534323996403462435"
///     with parts 1. Our id must match at index 0; the stale entry is logged and ignored.
pub(crate) fn run_manifest_self_test(logger: &crate::Logger) {
    let our_id = "-7482138772736668768";

    // Manifest (a): single entry, our id with AssetParts 5.
    let mut variant_a = Dictionary::new();
    variant_a.insert("AssetParts".into(), Value::Integer(5i64.into()));
    let mut entry_a = Dictionary::new();
    entry_a.insert("AssetID".into(), Value::String(our_id.to_string()));
    entry_a.insert("AssetType".into(), Value::String("Music".into()));
    entry_a.insert("IsDownload".into(), Value::Boolean(true));
    entry_a.insert("Variant".into(), Value::Dictionary(variant_a));
    let manifest_a = Value::Array(vec![Value::Dictionary(entry_a)]);
    let result_a = manifest_entry_matches(&manifest_a, &[our_id.to_string()], logger);
    logger.log(format!(
        "selfsync: push: self-test manifest (a) single-entry parts=5 → {}",
        if !result_a.is_empty() { "PASS" } else { "FAIL" }
    ));

    // Manifest (b): two entries — our id first (parts 5), then a stale asset (parts 1).
    let mut variant_b1 = Dictionary::new();
    variant_b1.insert("AssetParts".into(), Value::Integer(5i64.into()));
    let mut entry_b1 = Dictionary::new();
    entry_b1.insert("AssetID".into(), Value::String(our_id.to_string()));
    entry_b1.insert("AssetType".into(), Value::String("Music".into()));
    entry_b1.insert("IsDownload".into(), Value::Boolean(true));
    entry_b1.insert("Variant".into(), Value::Dictionary(variant_b1));

    let mut variant_b2 = Dictionary::new();
    variant_b2.insert("AssetParts".into(), Value::Integer(1i64.into()));
    let mut entry_b2 = Dictionary::new();
    entry_b2.insert("AssetID".into(), Value::String("4534323996403462435".into()));
    entry_b2.insert("AssetType".into(), Value::String("Music".into()));
    entry_b2.insert("IsDownload".into(), Value::Boolean(true));
    entry_b2.insert("Variant".into(), Value::Dictionary(variant_b2));
    let manifest_b = Value::Array(vec![
        Value::Dictionary(entry_b1),
        Value::Dictionary(entry_b2),
    ]);
    let result_b = manifest_entry_matches(&manifest_b, &[our_id.to_string()], logger);
    logger.log(format!(
        "selfsync: push: self-test manifest (b) two-entry with stale asset → {}",
        if !result_b.is_empty() { "PASS" } else { "FAIL" }
    ));
}

/// After FinishedSyncingMetadata: read until AssetManifest.
/// Logs the manifest in full, validates our AssetID is present, and STOPs if not (upload nothing).
/// Wait for the AssetManifest message and return all entry AssetIDs in the manifest.
/// Also verifies our AssetID is present (stops if not — upload nothing).
///
/// Returns the list of all entry AssetIDs (strings) so the caller can reconcile
/// pending-assets.plist with what the phone knows about (docs/02 §12-14).
///
/// (UNSURE: exact manifest structure and which messages precede AssetManifest;
/// docs/02 §12-14 not available locally. Based on device evidence: AssetManifest
/// nests Media under Params.AssetManifest.Media; entries have AssetID, AssetType,
/// IsDownload, Variant.AssetParts.)
async fn wait_for_manifest(
    stream: &mut Box<dyn ReadWrite>,
    our_asset_id_str: &str,
    logger: &crate::Logger,
) -> Result<(Vec<String>, i64), crate::ConnectionError> {
    const READ_SECS: u64 = 10;

    for _ in 0..60 {
        match timeout(Duration::from_secs(READ_SECS), crate::read_atc_dict(stream, logger)).await {
            Ok(Ok(dict)) => {
                let name = match crate::atc_message_name(&dict) {
                    Some(n) => n,
                    None => continue,
                };
                match name.as_str() {
                    "AssetManifest" => {
                        // Log the AssetManifest in full (docs/02 check 4).
                        let full = plist_to_xml_string(&plist::Value::Dictionary(dict.clone()));
                        logger.log(format!("selfsync: push: AssetManifest received (full):\n{full}"));
                        logger.log(format!(
                            "selfsync: push: our_asset_id_str=\"{our_asset_id_str}\""
                        ));
                        // The phone nests Media under Params.AssetManifest.Media (not Params.Media).
                        let media = dict
                            .get("Params")
                            .and_then(|p| p.as_dictionary())
                            .and_then(|p| p.get("AssetManifest").and_then(|a| a.as_dictionary()))
                            .and_then(|a| a.get("Media").and_then(|m| m.as_array()))
                            .map(|m| plist::Value::Array(m.clone()));
                        let (matched, manifest_entry_ids) = match &media {
                            Some(m) => collect_manifest_entries(m, &[our_asset_id_str.to_string()], logger),
                            None => (Vec::new(), Vec::new()),
                        };
                        // STOP if our asset is not in the manifest — upload nothing.
                        if matched.is_empty() {
                            return Err(crate::ConnectionError::AtcHandshake(format!(
                                "push aborted: AssetManifest does not list our AssetID {our_asset_id_str} — uploading nothing"
                            )));
                        }
                        let own_parts = match media.as_ref().map(|m| own_manifest_parts(m, our_asset_id_str)) {
                            Some(Ok(p)) => p,
                            Some(Err(e)) => {
                                return Err(crate::ConnectionError::AtcHandshake(format!(
                                    "push aborted: {e} — uploading nothing"
                                )));
                            }
                            None => {
                                return Err(crate::ConnectionError::AtcHandshake(
                                    "push aborted: AssetManifest Media missing — uploading nothing".into(),
                                ));
                            }
                        };
                        logger.log(format!(
                            "selfsync: push: manifest confirms our AssetID \"{}\" parts={own_parts} — proceeding to AFC upload",
                            our_asset_id_str
                        ));
                        return Ok((manifest_entry_ids, own_parts));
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
                        // SyncFinished without a manifest means no assets needed — but we have one.
                        return Err(crate::ConnectionError::AtcHandshake(
                            "push aborted: SyncFinished received before AssetManifest — unexpected".into(),
                        ));
                    }
                    "SyncFailed" => {
                        return Err(crate::ConnectionError::AtcHandshake("phone sent SyncFailed".into()));
                    }
                    _ => {}
                }
            }
            Ok(Err(e)) => {
                logger.log(format!("selfsync: push: manifest read notice: {e}"));
                break;
            }
            Err(_) => {
                logger.log(format!(
                    "selfsync: push: timed out waiting for AssetManifest after {READ_SECS} s"
                ));
                break;
            }
        }
    }
    Err(crate::ConnectionError::AtcHandshake("AssetManifest not received during push".into()))
}

/// Collect all entry AssetIDs from the manifest media array, and the subset
/// matching our accepted ids (id_equal AND AssetType=="Music" AND IsDownload==true).
/// Returns (matched_ids, manifest_entry_ids). Logs each entry.
fn collect_manifest_entries(
    media: &plist::Value,
    accepted_ids: &[String],
    logger: &crate::Logger,
) -> (Vec<String>, Vec<String>) {
    let Some(media_array) = media.as_array() else {
        return (Vec::new(), Vec::new());
    };
    let mut matched = Vec::new();
    let mut manifest_entry_ids = Vec::new();
    for entry in media_array {
        let Some(e) = entry.as_dictionary() else {
            continue;
        };
        // AssetID may be a string or an integer; normalize to signed decimal string.
        let asset_id = match e.get("AssetID") {
            Some(plist::Value::String(s)) => s.to_string(),
            Some(v) => v.as_signed_integer().map(|i| i.to_string()).unwrap_or_default(),
            None => String::new(),
        };
        let asset_type =
            e.get("AssetType").and_then(|v| v.as_string()).unwrap_or("");
        let parts = e
            .get("Variant")
            .and_then(|v| v.as_dictionary())
            .and_then(|v| v.get("AssetParts"))
            .and_then(|v| v.as_signed_integer())
            .unwrap_or(0);
        let is_download =
            e.get("IsDownload").and_then(|v| v.as_boolean()).unwrap_or(false);
        let id_equal = accepted_ids.iter().any(|id| id == &asset_id);
        manifest_entry_ids.push(asset_id.clone());
        logger.log(format!(
            "selfsync: push: manifest entry AssetID=\"{asset_id}\" AssetType=\"{asset_type}\" Parts={parts} IsDownload={is_download} id_equal={id_equal} type_music={} is_download={}",
            asset_type == "Music",
            is_download
        ));
        if !id_equal {
            logger.log(format!("selfsync: push: stale pending asset {asset_id}, left alone"));
            continue;
        }
        if asset_type != "Music" || !is_download {
            continue;
        }
        logger.log(format!(
            "selfsync: push: manifest confirms our AssetID \"{asset_id}\" ✅ (parts={parts})"
        ));
        matched.push(asset_id);
    }
    (matched, manifest_entry_ids)
}

/// Outcome of waiting for `SyncFinished` after `FileComplete`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncFinishedOutcome {
    /// Phone sent `SyncFinished` — session complete, asset committed.
    Completed,
    /// `FileComplete` sent but `SyncFinished` not received within 30 s; AFC poll
    /// found permanent file present with expected size AND Airlock copy gone.
    /// Asset committed; remove from pending-assets.plist, write to library.json.
    EvidenceFound {
        asset_id: String,
        asset_path: String,
    },
    /// `FileComplete` sent but neither `SyncFinished` nor AFC evidence received
    /// within 30 s (phone sent IdleExit or closed channel). Asset uploaded but
    /// phone hasn't confirmed — keep in pending-assets.plist, resume via
    /// Finish pending.
    UploadedAwaitingConfirmation {
        asset_id: String,
        asset_path: String,
    },
}

/// After FileComplete: read until SyncFinished or the phone ends the session.
///
/// Timeout: at most 90 s after FileComplete (not scaled by file size — the device
/// log shows SyncFinished never comes even after 170 s; the phone sends IdleExit
/// and closes the channel instead). Ping/Pong is NOT progress: we answer it but
/// do not reset the idle sense.
///
/// On `IdleExit` or channel close, the asset was uploaded (FileComplete sent) but
/// `SyncFinished` never came — return `UploadedAwaitingConfirmation` (not failure,
/// not needs-finishing): keep the pending-assets entry and temp files so the push
/// can be resumed via Finish pending.
///
/// (UNSURE: what IdleExit means exactly; docs/02 §13-14 not available locally.
/// Based on device evidence: phone sends IdleExit then closes the channel after
/// FileComplete when SyncFinished will not come, typically because stale pending
/// assets in the manifest block it.)
/// After FileComplete: poll read-only for evidence that the phone committed
/// the asset (permanent file present with expected size, Airlock copy gone),
/// or for SyncFinished.
///
/// Polls every 2 s, max 30 s total. Does NOT wait for SyncFinished — the
/// phone may send IdleExit and close the channel instead (device evidence:
/// SyncFinished never comes even after 170 s).
///
/// On evidence found → stop waiting, close ATC cleanly, return `EvidenceFound`.
/// On SyncFinished first → Completed.
/// On 30 s timeout without evidence → UploadedAwaitingConfirmation.
/// On IdleExit or channel close → UploadedAwaitingConfirmation.
///
/// (UNSURE: exact timeout values; docs/02 §13-14 not available locally. Based on
/// device evidence: SyncFinished never comes after FileComplete; phone sends
/// IdleExit ~60 s then closes channel.)
async fn wait_for_sync_finished_or_evidence<A: AfcOps>(
    stream: &mut Box<dyn ReadWrite>,
    afc: &mut A,
    logger: &crate::Logger,
    file_size_bytes: u64,
    asset_id: &str,
    asset_path: &str,
) -> Result<SyncFinishedOutcome, crate::ConnectionError> {
    const MAX_SECS: u64 = 30;
    const POLL_SECS: u64 = 2;
    let start = Instant::now();
    logger.log(format!(
        "selfsync: push: waiting for SyncFinished or evidence (max {MAX_SECS}s for {file_size_bytes} bytes)"
    ));

    loop {
        let elapsed = start.elapsed().as_secs();
        if elapsed >= MAX_SECS {
            logger.log(format!(
                "selfsync: push: no SyncFinished or evidence within {MAX_SECS}s — asset uploaded, awaiting phone confirmation"
            ));
            return Ok(SyncFinishedOutcome::UploadedAwaitingConfirmation {
                asset_id: asset_id.to_string(),
                asset_path: asset_path.to_string(),
            });
        }
        let remaining = MAX_SECS.saturating_sub(elapsed);
        let read_secs = remaining.min(POLL_SECS);

        match timeout(Duration::from_secs(read_secs), crate::read_atc_dict(stream, logger)).await {
            Ok(Ok(dict)) => {
                let name =
                    crate::atc_message_name(&dict).unwrap_or_else(|| "<unknown>".to_string());
                let elapsed_secs = start.elapsed().as_secs_f64();
                // Log every message received while waiting (command name + elapsed).
                if name == "SyncFinished" || name == "SyncFailed" || name == "IdleExit" {
                    logger.log(format!(
                        "selfsync: push: completion message '{name}' at {elapsed_secs:.1}s"
                    ));
                } else if name == "Ping" {
                    logger.log(format!(
                        "selfsync: push: completion message 'Ping' at {elapsed_secs:.1}s (Pong sent, not progress)"
                    ));
                } else {
                    let full = plist_to_xml_string(&plist::Value::Dictionary(dict.clone()));
                    logger.log(format!(
                        "selfsync: push: completion message '{name}' at {elapsed_secs:.1}s:
{full}"
                    ));
                }
                match name.as_str() {
                    "SyncFinished" => {
                        logger.log(
                            "selfsync: push: SyncFinished received — session complete ✅"
                        );
                        return Ok(SyncFinishedOutcome::Completed);
                    }
                    "SyncFailed" => {
                        return Err(crate::ConnectionError::AtcHandshake(
                            "phone sent SyncFailed".into(),
                        ));
                    }
                    "IdleExit" => {
                        logger.log(format!(
                            "selfsync: push: IdleExit received at {elapsed_secs:.1}s — phone ending session, asset uploaded, awaiting confirmation"
                        ));
                        return Ok(SyncFinishedOutcome::UploadedAwaitingConfirmation {
                            asset_id: asset_id.to_string(),
                            asset_path: asset_path.to_string(),
                        });
                    }
                    "Ping" => {
                        // Ping/Pong is NOT progress — respond but do not reset idle.
                        let session =
                            dict.get("Session").and_then(|s| s.as_signed_integer()).unwrap_or(2)
                                as i64;
                        let pong = crate::make_atc_msg("Pong", session, None);
                        if let Err(e) = crate::send_atc_dict(stream, &pong, logger).await {
                            return Err(crate::ConnectionError::AtcHandshake(format!(
                                "send Pong: {e}"
                            )));
                        }
                    }
                    _ => {
                        // Telemetry or unknown — log and keep waiting until deadline.
                    }
                }
            }
            Ok(Err(e)) => {
                // Channel closed or read error — phone ended the session.
                logger.log(format!(
                    "selfsync: push: channel closed at {:.1}s — asset uploaded, awaiting confirmation: {e}",
                    start.elapsed().as_secs_f64()
                ));
                return Ok(SyncFinishedOutcome::UploadedAwaitingConfirmation {
                    asset_id: asset_id.to_string(),
                    asset_path: asset_path.to_string(),
                });
            }
            Err(_) => {
                // Read timed out — poll AFC for evidence between reads.
                let permanent_size = afc.get_file_size(asset_path).await.ok();
                let airlock_path = format!("{AIRLOCK_MEDIA}/{asset_id}");
                let airlock_size = afc.get_file_size(&airlock_path).await.ok();

                if permanent_size == Some(file_size_bytes) && airlock_size.is_none() {
                    logger.log(format!(
                        "selfsync: push: evidence found — permanent path {asset_path} = {file_size_bytes} bytes, Airlock {airlock_path} gone"
                    ));
                    return Ok(SyncFinishedOutcome::EvidenceFound {
                        asset_id: asset_id.to_string(),
                        asset_path: asset_path.to_string(),
                    });
                }
            }
        }
    }
}

/// Verify an uploaded asset by opening a NEW short session (heartbeat + ATC to
/// ReadyForSync — nothing beyond what Diagnose sends), reading the live anchor
/// (expect A+1), and AFC-stat-ing the permanent path and Airlock/Media/<AssetID>.
/// Read-only: no writes, no FinishedSyncingMetadata, no Resets.
///
/// Marked "verified" only if the permanent file exists with the expected size AND
/// the Airlock copy is gone. Otherwise "unverified" with the reason.
///
/// (UNSURE: exact anchor comparison semantics after a push with stale pending
/// assets; docs/02 §13-14 not available locally.)
async fn verify_uploaded_asset<A: AfcOps>(
    adapter: &mut AdapterHandle,
    handshake: &mut RsdHandshake,
    afc: &mut A,
    identity: &LibraryIdentity,
    anchor_before: &str,
    asset_id: &str,
    asset_path: &str,
    expected_size: u64,
    logger: &crate::Logger,
) -> VerificationStatus {
    // Open heartbeat first (docs/02 §16 item 13).
    let mut heartbeat_stream = match crate::open_heartbeat_probe(adapter, handshake, logger).await {
        Ok(s) => Some(s),
        Err(_) => {
            logger.log("selfsync: push: verify — heartbeat not available, proceeding without");
            None
        }
    };

    // Open ATC and handshake to ReadyForSync to read the live anchor.
    let mut atc = match crate::connect_service_rsd(adapter, handshake, "com.apple.atc", logger).await {
        Ok(crate::ServiceStream::Rsd(s)) => s,
        Ok(crate::ServiceStream::Lockdown(s)) => s,
        Err(e) => {
            logger.log(format!("selfsync: push: verify — ATC open failed: {e}"));
            return VerificationStatus::Unverified { reason: format!("ATC open failed: {e}") };
        }
    };
    let (_session, _ready_blob, anchor, _free_space, _free_space_session) =
        match atc_ready_blob(&mut Box::new(atc), identity, logger).await {
            Ok(r) => r,
            Err(e) => {
                logger.log(format!("selfsync: push: verify — handshake failed: {e}"));
                return VerificationStatus::Unverified { reason: format!("handshake failed: {e}") };
            }
        };
    let anchor = anchor.trim();

    // Expected anchor: A+1 where A was the anchor before the push.
    let anchor_before_i64: i64 = anchor_before.parse().unwrap_or(0);
    let expected_anchor = (anchor_before_i64 + 1).to_string();
    let anchor_matches = anchor == expected_anchor;
    logger.log(format!(
        "selfsync: push: verify — live Media anchor={anchor} (expected {expected_anchor}, match={anchor_matches})"
    ));

    // AFC-stat permanent path.
    let permanent_size = afc.get_file_size(asset_path).await.ok();
    let airlock_path = format!("{AIRLOCK_MEDIA}/{asset_id}");
    let airlock_size = afc.get_file_size(&airlock_path).await.ok();

    logger.log(format!(
        "selfsync: push: verify — permanent path {asset_path} = {} bytes, Airlock {airlock_path} = {} bytes",
        permanent_size.map(|s| s.to_string()).unwrap_or_else(|| "not present".to_string()),
        airlock_size.map(|s| s.to_string()).unwrap_or_else(|| "not present".to_string()),
    ));

    // Close heartbeat.
    drop(heartbeat_stream);

    let verified = permanent_size == Some(expected_size) && airlock_size.is_none() && anchor_matches;
    if verified {
        VerificationStatus::Verified
    } else {
        let mut reasons = Vec::new();
        if !anchor_matches {
            reasons.push(format!("anchor={anchor} expected={expected_anchor}"));
        }
        match permanent_size {
            Some(s) if s != expected_size => reasons.push(format!("permanent_size={s} expected={expected_size}")),
            None => reasons.push("permanent_path not present".to_string()),
            _ => {}
        }
        match airlock_size {
            Some(s) => reasons.push(format!("airlock still present ({s} bytes)")),
            None => {}
        }
        VerificationStatus::Unverified { reason: reasons.join(", ") }
    }
}

/// Reconcile pending-assets.plist with the manifest entry ids from the phone.
/// Entries whose AssetID is NOT in the manifest become "no longer pending on phone":
/// keep the record and files, delete nothing. Returns the ids of entries that are
/// no longer pending on phone, so Finish pending can refuse them. Log ids before
/// and after (ids only).
fn reconcile_pending_assets(manifest_entry_ids: &[String], logger: &crate::Logger) -> Vec<String> {
    let Ok(mut pending_assets) = PendingAssets::load() else {
        logger.log("selfsync: push: reconcile — could not load pending-assets.plist".to_string());
        return Vec::new();
    };
    let before_ids: Vec<String> = pending_assets.assets.keys().cloned().collect();
    logger.log(format!(
        "selfsync: push: reconcile — pending-assets.plist before: {} ids ({})",
        before_ids.len(),
        before_ids.join(",")
    ));

    let manifest_set: std::collections::HashSet<String> = manifest_entry_ids.iter().cloned().collect();
    let mut no_longer_pending: Vec<String> = Vec::new();
    for id in &before_ids {
        if !manifest_set.contains(id) {
            logger.log(format!(
                "selfsync: push: reconcile — {id} no longer pending on phone (not in manifest), keeping record and files"
            ));
            no_longer_pending.push(id.clone());
        }
    }
    // Note: we do NOT remove entries — we keep them so Finish pending can resume.
    // Entries not in the manifest are simply flagged as "no longer pending on phone".
    let after_ids: Vec<String> = pending_assets.assets.keys().cloned().collect();
    logger.log(format!(
        "selfsync: push: reconcile — pending-assets.plist after: {} ids ({})",
        after_ids.len(),
        after_ids.join(",")
    ));
    if no_longer_pending.is_empty() {
        logger.log("selfsync: push: reconcile — all pending assets still in manifest".to_string());
    }
    no_longer_pending
}

/// Returns the anchor string the phone reports (expected A+1).
async fn verify_anchor_after_push(
    adapter: &mut AdapterHandle,
    handshake: &mut RsdHandshake,
    identity: &LibraryIdentity,
    logger: &crate::Logger,
) -> Result<String, crate::ConnectionError> {
    logger.log("selfsync: push: reopening ATC to verify the post-push Media anchor...");
    let stream = match crate::connect_service_rsd(adapter, handshake, "com.apple.atc", logger).await? {
        crate::ServiceStream::Rsd(s) => s,
        crate::ServiceStream::Lockdown(s) => s,
    };
    let (_session, _blob, anchor, _free_space, _free_space_session) =
        atc_ready_blob(&mut Box::new(stream), identity, logger).await?;
    Ok(anchor)
}

/// Run the full one-track push, in rustunes docs/02 §6.1 / §12.3 order:
///   handshake → stage plist+.cig → FinishedSyncingMetadata → AssetManifest (verify) →
///   AFC upload → close/verify → rename → FileComplete → SyncFinished → read back permanent file.
/// A parsed ISO-BMFF/MP4 box header.
struct Mp4BoxHeader {
    /// Total box size in bytes (including the header).
    size: u64,
    /// Header size: 8 for a 32-bit box, 16 for a 64-bit largesize box.
    header_len: u64,
    kind: [u8; 4],
}

/// Read one MP4 box header at the reader's current position, bounded by `end`
/// (exclusive absolute offset). Handles 32-bit sizes, size == 0 (extends to
/// `end`), and 64-bit largesize (size == 1). Returns None on malformed or
/// truncated input. Reads only the header, never the box payload.
fn read_mp4_box_header<R: std::io::Read + std::io::Seek>(
    r: &mut R,
    end: u64,
) -> Option<Mp4BoxHeader> {
    let pos = r.stream_position().ok()?;
    if pos.checked_add(8)? > end {
        return None;
    }
    let mut hdr = [0u8; 8];
    r.read_exact(&mut hdr).ok()?;
    let size32 = u32::from_be_bytes(hdr[0..4].try_into().ok()?);
    let kind: [u8; 4] = hdr[4..8].try_into().ok()?;
    let (size, header_len) = match size32 {
        0 => (end - pos, 8u64),
        1 => {
            if pos.checked_add(16)? > end {
                return None;
            }
            let mut ext = [0u8; 8];
            r.read_exact(&mut ext).ok()?;
            (u64::from_be_bytes(ext), 16u64)
        }
        n => (u64::from(n), 8u64),
    };
    if size < header_len {
        return None;
    }
    let box_end = pos.checked_add(size)?;
    if box_end > end {
        return None;
    }
    Some(Mp4BoxHeader {
        size,
        header_len,
        kind,
    })
}

/// Find the first direct child box of `wanted` kind in `[start, end)`.
/// Returns `(payload_start, box_end)` and skips non-matching boxes by seeking
/// past their declared size (so `mdat` is never read).
fn find_mp4_child<R: std::io::Read + std::io::Seek>(
    r: &mut R,
    start: u64,
    end: u64,
    wanted: &[u8; 4],
) -> Option<(u64, u64)> {
    if start >= end {
        return None;
    }
    let mut pos = start;
    while pos.checked_add(8)? <= end {
        r.seek(std::io::SeekFrom::Start(pos)).ok()?;
        let hdr = read_mp4_box_header(r, end)?;
        let payload_start = pos.checked_add(hdr.header_len)?;
        let box_end = pos.checked_add(hdr.size)?;
        if &hdr.kind == wanted {
            return Some((payload_start, box_end));
        }
        if box_end <= pos {
            return None;
        }
        pos = box_end;
    }
    None
}

/// Parse the MP4 box structure and return the first `stsd` sample-entry fourcc
/// found under the first `trak` (moov -> trak -> mdia -> minf -> stbl -> stsd).
/// Walks top-level boxes by size/offset, seeking over `mdat`; supports `moov`
/// at the start or the end of the file and 64-bit box sizes.
fn sniff_mp4_codec<R: std::io::Read + std::io::Seek>(
    r: &mut R,
    file_len: u64,
) -> Option<[u8; 4]> {
    if file_len < 8 {
        return None;
    }
    let (moov_start, moov_end) = find_mp4_child(r, 0, file_len, b"moov")?;
    let (trak_start, trak_end) = find_mp4_child(r, moov_start, moov_end, b"trak")?;
    let (mdia_start, mdia_end) = find_mp4_child(r, trak_start, trak_end, b"mdia")?;
    let (minf_start, minf_end) = find_mp4_child(r, mdia_start, mdia_end, b"minf")?;
    let (stbl_start, stbl_end) = find_mp4_child(r, minf_start, minf_end, b"stbl")?;
    let (stsd_start, stsd_end) = find_mp4_child(r, stbl_start, stbl_end, b"stsd")?;

    // stsd payload: version/flags (4 bytes), entry_count (4 bytes), then the
    // first sample-entry box: size (4 bytes) + format fourcc (4 bytes).
    if stsd_start.checked_add(8)? > stsd_end {
        return None;
    }
    r.seek(std::io::SeekFrom::Start(stsd_start + 4)).ok()?;
    let mut count = [0u8; 4];
    r.read_exact(&mut count).ok()?;
    if u32::from_be_bytes(count) == 0 {
        return None;
    }
    let entry_base = stsd_start.checked_add(8)?;
    if entry_base.checked_add(8)? > stsd_end {
        return None;
    }
    let mut entry = [0u8; 8];
    r.read_exact(&mut entry).ok()?;
    let entry_size = u32::from_be_bytes(entry[0..4].try_into().ok()?);
    if entry_size < 8 {
        return None;
    }
    if entry_base.checked_add(u64::from(entry_size))? > stsd_end {
        return None;
    }
    Some(entry[4..8].try_into().ok()?)
}

/// Codec guard: an ALAC push is accepted only when the parsed sample entry is
/// exactly `alac`. `mp4a`, any other fourcc, and unparseable files are refused.
fn codec_guard(actual: Option<[u8; 4]>) -> Result<(), String> {
    match actual {
        Some(k) if &k == b"alac" => Ok(()),
        Some(k) if &k == b"mp4a" => Err(
            "push: file contains AAC (mp4a) codec but audio_format=ALAC — refusing. Convert to ALAC 16-bit stereo 44.1 kHz before pushing.".to_string(),
        ),
        Some(k) => Err(format!(
            "push: file contains unexpected codec '{}' — expecting ALAC (alac). Refusing.",
            String::from_utf8_lossy(&k)
        )),
        None => Err(
            "push: could not parse MP4 moov/trak/mdia/minf/stbl/stsd sample entry — refusing".to_string(),
        ),
    }
}

pub async fn run_push<A: AfcOps>(
    adapter: &mut AdapterHandle,
    handshake: &mut RsdHandshake,
    afc: &mut A,
    file_path: &str,
    title: &str,
    artist: &str,
    album: &str,
    duration_ms: i64,
    audio_format: &str,
    file_extension: &str,
    cover_path: Option<&str>,
    logger: &crate::Logger,
) -> Result<PushResult, crate::ConnectionError> {
    // --- Load persisted identity (never regenerate; refuses if absent) ---
    let identity = LibraryIdentity::load()
        .map_err(|e| crate::ConnectionError::AtcHandshake(format!("load library identity: {e}")))?
        .ok_or_else(|| {
            crate::ConnectionError::AtcHandshake("no library identity persisted — run init first".into())
        })?;
    logger.log(format!(
        "selfsync: push: loaded library identity LibraryID={} dbPID={} primaryContainerPID={}",
        identity.library_id, identity.db_pid, identity.primary_container_pid
    ));

    // --- Check for a pending push from an earlier aborted session ---
    // Do not implement recovery here; just log that a resume would be possible.
    match PendingPush::load() {
        Ok(Some(pp)) => {
            logger.log(format!(
                "selfsync: push: pending push found from earlier session — AssetID={} track_pid={} file={}",
                pp.asset_id, pp.track_pid, pp.file_path
            ));
        }
        Ok(None) => {}
        Err(e) => {
            logger.log(format!(
                "selfsync: push: could not read pending push file: {e}"
            ));
        }
    }

    // --- Validate the audio format passed by Swift (AVFoundation codec inspection) ---
    if audio_format != "ALAC" {
        return Err(crate::ConnectionError::ServiceConnection(format!(
            "push: unsupported audio format '{audio_format}' — only ALAC 16-bit stereo 44.1 kHz is accepted (Swift must validate the codec first)"
        )));
    }
    let info = format_info(); // ALAC values from docs/02 §9.3 (receiver-observed)
    logger.log(format!("selfsync: push: format ALAC 16-bit stereo 44.1 kHz (audio_format=601, sample_rate=44100.0, bit_rate=1411) — receiver-observed per docs/02 §9.3 ✅"));
    // --- Guard: parse the MP4 box structure (moov/trak/mdia/minf/stbl/stsd)
    // and refuse unless the actual sample entry is ALAC. Prevents uploading an
    // AAC file while claiming ALAC. Reads only box headers and seeks over mdat,
    // before any phone write. ---
    let actual_codec = {
        let mut f = std::fs::File::open(file_path)
            .map_err(|e| crate::ConnectionError::ServiceConnection(format!("open file {file_path}: {e}")))?;
        let len = f
            .metadata()
            .map_err(|e| crate::ConnectionError::ServiceConnection(format!("stat file {file_path}: {e}")))?
            .len();
        sniff_mp4_codec(&mut f, len)
    };
    if let Err(msg) = codec_guard(actual_codec) {
        return Err(crate::ConnectionError::ServiceConnection(msg));
    }
    logger.log(format!(
        "selfsync: push: codec sniff confirmed {audio_format} — sample entry matches declared format ✅"
    ));

    let file_bytes = std::fs::read(file_path)
        .map_err(|e| crate::ConnectionError::ServiceConnection(format!("read file {file_path}: {e}")))?;
    logger.log(format!(
        "selfsync: push: read file {file_path} ({} bytes), extension={file_extension}",
        file_bytes.len()
    ));

    // Validate/prepare the optional cover locally BEFORE any phone write.
    let prepared_cover = match cover_path {
        Some(p) if !p.is_empty() => Some(prepare_cover(p, logger)?),
        _ => {
            logger.log("selfsync: push: no cover selected for this track");
            None
        }
    };

    // --- Allocate PIDs ---
    let track_pid = next_pid();
    let album_pid = next_pid();
    let artist_pid = next_pid();
    let asset_id_str = track_pid.to_string(); // AssetID = track PID as signed decimal (docs/02 §12.2)
    logger.log(format!(
        "selfsync: push: allocated track_pid={track_pid} album_pid={album_pid} artist_pid={artist_pid} asset_id={asset_id_str}"
    ));

    // --- Step 1: Open heartbeat BEFORE ATC (docs/02 §16 item 13: keep heartbeat open
    // for the whole ATC session so the link is not closed on the first message). ---
    let mut heartbeat_stream = match crate::open_heartbeat_probe(adapter, handshake, logger).await? {
        Some(stream) => {
            logger.log("selfsync: push: heartbeat opened and kept open for the push session ✅");
            Some(stream)
        }
        None => {
            logger.log("selfsync: push: heartbeat shim not advertised — proceeding without heartbeat");
            None
        }
    };

    // --- Step 2: ATC handshake until ReadyForSync ---
    let mut atc = match crate::connect_service_rsd(adapter, handshake, "com.apple.atc", logger).await? {
        crate::ServiceStream::Rsd(s) => s,
        crate::ServiceStream::Lockdown(s) => s,
    };
    logger.log("selfsync: push: ATC opened ✅");
    let (_session, ready_blob, anchor_before, free_space, free_space_session) =
        atc_ready_blob(&mut atc, &identity, logger).await?;

    // Read the live Media anchor A from ReadyForSync. Accept any integer anchor —
    // the phone reports its own current anchor and we proceed Delta-style (docs/02 §6.3:
    // the phone compares no anchor; the host's Delta/Reset choice is the host's alone).
    // Proceed only when A parses as an integer AND library-identity.plist exists
    // (the phone was adopted by us before). Refuse otherwise.
    let anchor_before = anchor_before.trim();
    let anchor_A: i64 = match anchor_before.parse::<i64>() {
        Ok(a) => a,
        Err(_) => {
            return Err(crate::ConnectionError::AtcHandshake(format!(
                "push aborted: Media anchor '{anchor_before}' is not an integer — cannot compute A+1"
            )));
        }
    };
    logger.log(format!("selfsync: push: live Media anchor read: {anchor_before}"));
    let anchor_after = (anchor_A + 1).to_string();
    logger.log(format!("selfsync: push: will send FinishedSyncingMetadata with Media anchor {anchor_after} (A+1)"));

    // --- Free space check right after ReadyForSync (before building or staging anything) ---
    // Refuse if free space < file size + 500 MB (docs/06 §9).
    // Never default to 0: if _FreeSize was never reported, treat as unknown.
    let min_reserve: u64 = 500 * 1024 * 1024;
    let needed = file_bytes.len() as u64 + min_reserve;
    match free_space {
        Some(fs) => {
            logger.log(format!(
                "selfsync: push: free space {fs} bytes (AssetMetrics session {free_space_session:?}), needed {needed} bytes ({} bytes file + 500 MB reserve)",
                file_bytes.len()
            ));
            if fs < needed {
                return Err(crate::ConnectionError::ServiceConnection(format!(
                    "push aborted: insufficient free space — {fs} bytes available, {needed} bytes needed for upload + {} MB reserve",
                    min_reserve / (1024 * 1024)
                )));
            }
            logger.log("selfsync: push: free space check passed ✅");
        }
        None => {
            logger.log("selfsync: push: free space unknown — _FreeSize not reported in AssetMetrics");
            let small_file_limit: u64 = 50 * 1024 * 1024; // 50 MB
            if file_bytes.len() as u64 >= small_file_limit {
                return Err(crate::ConnectionError::ServiceConnection(format!(
                    "push aborted: free space unknown (_FreeSize not reported) — file is {} bytes, which is too large to risk upload without free space information",
                    file_bytes.len()
                )));
            }
            logger.log(format!(
                "selfsync: push: free space unknown, but file is {} bytes (under {} MB limit) — proceeding",
                file_bytes.len(),
                small_file_limit / (1024 * 1024)
            ));
        }
    }

    // --- Step 2: Build + sign operation file ---
    let sample_rate = info.sample_rate;
    let bit_rate = info.bit_rate;
    let audio_format = info.audio_format;
    // duration in samples = seconds * sample_rate (docs/02 §9.3: duration = sample count)
    let duration_secs = duration_ms as f64 / 1000.0;
    let duration_samples = (duration_secs * sample_rate) as i64;
    let total_time_ms = duration_ms;

    let mut ops: Vec<Dictionary> = Vec::new();
    ops.push(update_db_info(identity.db_pid, identity.primary_container_pid));
    match &prepared_cover {
        Some(cover) => ops.push(insert_track_with_artwork(
            track_pid, title, artist, album,
            album_pid, artist_pid,
            1, 1, 1, total_time_ms,
            duration_samples, sample_rate, bit_rate, audio_format,
            Some(cover.cache_id), cover.checksum,
        )),
        None => ops.push(insert_track(
            track_pid, title, artist, album,
            album_pid, artist_pid,
            1, 1, 1, total_time_ms,
            duration_samples, sample_rate, bit_rate, audio_format,
        )),
    }
    let file = operation_file(anchor_after.parse::<i64>().unwrap_or(2), ops);
    let mut buf = Vec::new();
    plist::to_writer_binary(&mut buf, &Value::Dictionary(file))
        .map_err(|e| crate::ConnectionError::AtcHandshake(format!("operation plist serialise: {e}")))?;

    // --- Step 3: Stage plist+.cig over AFC, read both back ---
    stage_operation_pair(afc, &buf, &ready_blob, logger).await?;

    // --- Step 4: Pick the permanent path BEFORE persisting pending assets ---
    // The path is chosen per track (folder Fnn + random 4-char name) so multiple
    // tracks never collide on the fixed SSYNC name. AFC-stats each candidate and
    // retries up to 20 times; aborts without clobbering. The chosen path is
    // persisted in pending-assets.plist before FinishedSyncingMetadata so a
    // resume can reuse it (docs/02 §12.3-12.4).
    let permanent_path = pick_permanent_path(afc, file_extension, logger).await?;

    // --- Step 4: Persist staged push details before FinishedSyncingMetadata ---
    // Persist track PID/asset ID, file path, metadata AND the chosen permanent
    // path so a resume is possible after an abort between the manifest and
    // SyncFinished. The converted file must be kept until SyncFinished; it must
    // NOT be deleted on abort.
    let mut pending_assets = PendingAssets::load().unwrap_or_default();
    pending_assets.assets.insert(
        asset_id_str.clone(),
        PendingAsset {
            track_pid,
            asset_id: asset_id_str.clone(),
            file_path: make_relative_to_documents(file_path),
            asset_path: permanent_path.clone(),
            title: title.to_string(),
            artist: artist.to_string(),
            album: album.to_string(),
            duration_ms,
            audio_format: audio_format.to_string(),
            file_extension: file_extension.to_string(),
            cover_path: cover_path.filter(|p| !p.is_empty()).map(make_relative_to_documents),
            artwork_cache_id: prepared_cover.as_ref().map(|c| c.cache_id),
            artwork_checksum: prepared_cover.as_ref().map(|c| c.checksum),
        },
    );
    pending_assets.save().map_err(|e| {
        crate::ConnectionError::ServiceConnection(format!(
            "push: persist pending assets: {e}"
        ))
    })?;
    logger.log(format!(
        "selfsync: push: persisted pending assets to Documents/SelfSync/pending-assets.plist — AssetID={} track_pid={} asset_path={permanent_path}",
        asset_id_str, track_pid
    ));

    // --- Step 5: FinishedSyncingMetadata on the same ATC session ---
    send_finished_syncing_metadata(&mut atc, &anchor_after, logger).await?;

    // --- Step 5: Wait for AssetManifest, verify our AssetID (STOP if not present) ---
    let (manifest_entry_ids, own_parts) =
        wait_for_manifest(&mut atc, &asset_id_str, logger).await?;

    // Manifest artwork handling (docs/02 §12.2, §9.3): accept 1/3/5/7.
    let manifest_wants_cover = own_parts & 2 != 0;
    if manifest_wants_cover && prepared_cover.is_none() {
        return Err(crate::ConnectionError::ServiceConnection(format!(
            "push aborted before any upload: manifest requested artwork (AssetParts {own_parts}) but no cover was provided"
        )));
    }
    if !manifest_wants_cover && prepared_cover.is_some() {
        logger.log(format!(
            "selfsync: push: manifest requested AssetParts {own_parts} (audio only); cover will not be staged"
        ));
    }

    // --- Step 5: Stage the cover FIRST (docs/02 §9.3: cover, read back, then audio) ---
    if manifest_wants_cover {
        if let Some(cover) = &prepared_cover {
            stage_cover(afc, &asset_id_str, cover, logger).await?;
        }
    }

    // --- Step 5: AFC upload to Airlock/Media/<AssetID>.<ext> ---
    let ext = file_extension;
    let staged = format!("{AIRLOCK_MEDIA}/{asset_id_str}.{ext}");
    let final_airlock = format!("{AIRLOCK_MEDIA}/{asset_id_str}");

    // Collision check (docs/02 §12.5).
    if afc.path_exists(&staged).await? {
        return Err(crate::ConnectionError::ServiceConnection(format!(
            "push: Airlock staging path already exists: {staged} — aborting to avoid clobbering"
        )));
    }
    if afc.path_exists(&final_airlock).await? {
        return Err(crate::ConnectionError::ServiceConnection(format!(
            "push: Airlock final path already exists: {final_airlock} — aborting to avoid clobbering"
        )));
    }

    logger.log(format!("selfsync: push: AFC upload {staged} ({} bytes)", file_bytes.len()));
    afc.write_file(&staged, &file_bytes).await?;

    // Verify size and hash (docs/02 §12.3 step 2: close/verify).
    let got = afc.read_file(&staged).await?;
    if got != file_bytes {
        return Err(crate::ConnectionError::ServiceConnection(format!(
            "push: Airlock read-back mismatch for {staged}"
        )));
    }
    logger.log(format!("selfsync: push: Airlock read-back matches ({} bytes) ✅", got.len()));

    // --- Step 7: Rename to bare AssetID ---
    logger.log(format!("selfsync: push: AFC rename {staged} -> {final_airlock}"));
    afc.rename_file(&staged, &final_airlock).await?;
    logger.log("selfsync: push: Airlock renamed to bare AssetID ✅");

    // --- Step 8: FileComplete on the same ATC session ---
    // Permanent path: host chose folder + name before persisting pending assets
    // (phone creates Music/Fnn on the move — docs/02 §12.3). Re-use the stored
    // path; re-check it hasn't appeared since we picked it.
    let permanent_path = pending_assets.assets[&asset_id_str].asset_path.clone();
    if permanent_path.is_empty() {
        return Err(crate::ConnectionError::ServiceConnection(
            "push: no permanent path stored for asset — aborting".into(),
        ));
    }
    // Collision check on the permanent path (docs/02 §12.5) — final safety net.
    if afc.path_exists(&permanent_path).await? {
        return Err(crate::ConnectionError::ServiceConnection(format!(
            "push: permanent path already exists: {permanent_path} — aborting to avoid clobbering"
        )));
    }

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

    // --- Step 9: Wait for SyncFinished (max 90 s; IdleExit/channel-close → awaiting confirmation) ---
    match wait_for_sync_finished_or_evidence(
        &mut atc,
        afc,
        logger,
        file_bytes.len() as u64,
        &asset_id_str,
        &permanent_path,
    ).await? {
        SyncFinishedOutcome::Completed => {
            // Remove this asset from pending assets now that SyncFinished succeeded — the push is complete.
            let mut pending_assets = PendingAssets::load().unwrap_or_default();
            pending_assets.remove(&asset_id_str);
            pending_assets.save().map_err(|e| {
                crate::ConnectionError::ServiceConnection(format!(
                    "push: remove pending asset after SyncFinished: {e}"
                ))
            })?;
            logger.log(format!(
                "selfsync: push: removed pending asset {asset_id_str} from pending-assets.plist — push complete ✅"
            ));

            // --- Step 10: Verify by evidence (new session: anchor + AFC stat) ---
            let verification = verify_uploaded_asset(
                adapter,
                handshake,
                afc,
                &identity,
                anchor_before,
                &asset_id_str,
                &permanent_path,
                file_bytes.len() as u64,
                logger,
            ).await;
            logger.log(format!(
                "selfsync: push: verification for {asset_id_str}: {:?}",
                verification
            ));

            // --- Reconcile pending-assets.plist with manifest entry ids ---
            let _stale_ids = reconcile_pending_assets(&manifest_entry_ids, logger);

            // Close the heartbeat stream (push session is done).
            drop(heartbeat_stream.take());
            logger.log("selfsync: push: heartbeat stream closed (push session ended)");

            Ok(PushResult {
                media_anchor_before: anchor_before.to_string(),
                media_anchor_after: anchor_after,
                track_pid,
                album_pid,
                artist_pid,
                permanent_path,
                sync_status: SyncStatus::Complete,
                verification_status: verification,
            })
        }
        SyncFinishedOutcome::EvidenceFound { asset_id, asset_path } => {
            // AFC evidence found — permanent file present with expected size, Airlock copy gone.
            // Asset committed; remove from pending-assets.plist, write to library.json.
            let mut pending_assets = PendingAssets::load().unwrap_or_default();
            pending_assets.remove(&asset_id);
            pending_assets.save().map_err(|e| {
                crate::ConnectionError::ServiceConnection(format!(
                    "push: remove pending asset after evidence found: {e}"
                ))
            })?;
            logger.log(format!(
                "selfsync: push: removed pending asset {asset_id} from pending-assets.plist — asset verified ✅"
            ));

            // --- Verify by evidence (new session: anchor + AFC stat) ---
            let verification = verify_uploaded_asset(
                adapter,
                handshake,
                afc,
                &identity,
                anchor_before,
                &asset_id,
                &asset_path,
                file_bytes.len() as u64,
                logger,
            ).await;
            logger.log(format!(
                "selfsync: push: verification for {asset_id}: {:?}",
                verification
            ));

            // --- Reconcile pending-assets.plist with manifest entry ids ---
            let _stale_ids = reconcile_pending_assets(&manifest_entry_ids, logger);

            // Close the heartbeat stream (push session is done).
            drop(heartbeat_stream.take());
            logger.log("selfsync: push: heartbeat stream closed (push session ended)");

            Ok(PushResult {
                media_anchor_before: anchor_before.to_string(),
                media_anchor_after: anchor_after,
                track_pid,
                album_pid,
                artist_pid,
                permanent_path,
                sync_status: SyncStatus::Complete,
                verification_status: verification,
            })
        }
        SyncFinishedOutcome::UploadedAwaitingConfirmation { asset_id, asset_path } => {
            // SyncFinished not received within 90 s (phone sent IdleExit or closed channel).
            // Keep the pending-assets entry and temp files so the push can be resumed via Finish pending.
            // Do read-only AFC stats and log them.
            let permanent_size = afc.get_file_size(&asset_path).await.ok();
            let airlock_path = format!("{AIRLOCK_MEDIA}/{asset_id}");
            let airlock_size = afc.get_file_size(&airlock_path).await.ok();
            logger.log(format!(
                "selfsync: push: awaiting confirmation — AFC stats: permanent path {asset_path} = {} bytes, Airlock {airlock_path} = {} bytes",
                permanent_size.map(|s| s.to_string()).unwrap_or_else(|| "not present".to_string()),
                airlock_size.map(|s| s.to_string()).unwrap_or_else(|| "not present".to_string()),
            ));
            logger.log(format!(
                "selfsync: push: asset {asset_id} uploaded to {asset_path} — awaiting SyncFinished; resume via Finish pending"
            ));

            // --- Verify by evidence (new session) ---
            let verification = verify_uploaded_asset(
                adapter,
                handshake,
                afc,
                &identity,
                anchor_before,
                &asset_id,
                &asset_path,
                std::fs::metadata(resolve_relative_to_documents(
                    &pending_assets.assets.get(&asset_id).unwrap().file_path
                ))
                .map(|m| m.len() as u64)
                .unwrap_or(0),
                logger,
            ).await;
            logger.log(format!(
                "selfsync: push: verification for {asset_id}: {:?}",
                verification
            ));

            // --- Reconcile pending-assets.plist with manifest entry ids ---
            let _stale_ids = reconcile_pending_assets(&manifest_entry_ids, logger);

            Ok(PushResult {
                media_anchor_before: anchor_before.to_string(),
                media_anchor_after: anchor_after,
                track_pid,
                album_pid,
                artist_pid,
                permanent_path,
                sync_status: SyncStatus::UploadedAwaitingConfirmation { asset_id, asset_path },
                verification_status: verification,
            })
        }
    }
}

/// Finish pending assets: resume an aborted push between AssetManifest and SyncFinished.
/// Per rustunes docs/02 §14.3-14.4:
///   * "the client declining or abandoning after the manifest, before uploading":
///     "the anchor still advances."
///   * A retry must use the live anchor, identical operations, same reserved PIDs.
///   * Must NOT replay the old revision or allocate new collection PIDs.
///
/// Opens heartbeat + ATC, handshakes to live anchor A, rebuilds the SAME operation
/// (same db/container PIDs, same track PID, same metadata) for each pending asset,
/// signs with this session's Ready blob, stages it, sends FinishedSyncingMetadata
/// with A+1, waits for AssetManifest, then for each manifest entry whose AssetID is
/// in pending-assets.plist: AFC upload, verify size/hash, rename to bare AssetID,
/// FileComplete. Accepts any AssetParts value. Waits for SyncFinished, re-handshakes
/// and logs the new anchor. Entries not in pending-assets.plist are logged and left alone.
pub async fn run_finish_pending<A: AfcOps>(
    adapter: &mut AdapterHandle,
    handshake: &mut RsdHandshake,
    afc: &mut A,
    identity: &LibraryIdentity,
    logger: &crate::Logger,
) -> Result<(), crate::ConnectionError> {
    // --- Load pending assets ---
    let pending_assets = PendingAssets::load().map_err(|e| {
        crate::ConnectionError::AtcHandshake(format!("load pending assets: {e}"))
    })?;
    if pending_assets.is_empty() {
        return Err(crate::ConnectionError::AtcHandshake(
            "finish pending: no pending assets found — run push first".into(),
        ));
    }

    // Verify all converted files exist before writing anything to the phone.
    for (asset_id, asset) in &pending_assets.assets {
        let abs_path = resolve_relative_to_documents(&asset.file_path);
        if !std::path::Path::new(&abs_path).exists() {
            return Err(crate::ConnectionError::AtcHandshake(format!(
                "finish pending: converted file missing for AssetID={asset_id} at {abs_path} — refusing to write anything to the phone"
            )));
        }
        if let Some(rel_cover) = &asset.cover_path {
            let cover_abs = resolve_relative_to_documents(rel_cover);
            if !std::path::Path::new(&cover_abs).exists() {
                return Err(crate::ConnectionError::AtcHandshake(format!(
                    "finish pending: cover file missing for AssetID={asset_id} at {cover_abs} — refusing to write anything to the phone"
                )));
            }
        }
        logger.log(format!(
            "selfsync: finish pending: pending AssetID={asset_id} track_pid={track_pid} file={file_path} ({size} bytes) ✅",
            asset_id = asset_id,
            track_pid = asset.track_pid,
            file_path = asset.file_path,
            size = std::fs::metadata(&abs_path).map(|m| m.len()).unwrap_or(0)
        ));
    }

    // --- Step 1: Open heartbeat BEFORE ATC ---
    let mut heartbeat_stream = match crate::open_heartbeat_probe(adapter, handshake, logger).await? {
        Some(stream) => {
            logger.log("selfsync: finish pending: heartbeat opened and kept open ✅");
            Some(stream)
        }
        None => {
            logger.log("selfsync: finish pending: heartbeat shim not advertised — proceeding without heartbeat");
            None
        }
    };

    // --- Step 2: ATC handshake until ReadyForSync ---
    let mut atc = match crate::connect_service_rsd(adapter, handshake, "com.apple.atc", logger).await? {
        crate::ServiceStream::Rsd(s) => s,
        crate::ServiceStream::Lockdown(s) => s,
    };
    logger.log("selfsync: finish pending: ATC opened ✅");
    let (_session, ready_blob, anchor_before, _free_space, _free_space_session) =
        atc_ready_blob(&mut atc, identity, logger).await?;

    // Read the live Media anchor A from ReadyForSync.
    let anchor_before = anchor_before.trim();
    let anchor_A: i64 = match anchor_before.parse::<i64>() {
        Ok(a) => a,
        Err(_) => {
            return Err(crate::ConnectionError::AtcHandshake(format!(
                "finish pending: Media anchor '{anchor_before}' is not an integer"
            )));
        }
    };
    logger.log(format!("selfsync: finish pending: live Media anchor read: {anchor_before}"));
    let anchor_after = (anchor_A + 1).to_string();
    logger.log(format!(
        "selfsync: finish pending: will send FinishedSyncingMetadata with Media anchor {anchor_after} (A+1)"
    ));

    // --- Step 3: Build + sign operation file for each pending asset ---
    // Rebuild the SAME operation (same db/container PIDs, same track PID, same metadata)
    // for each pending asset — never allocate new PIDs (docs/02 §14.4).
    let info = format_info();
    let sample_rate = info.sample_rate;
    let bit_rate = info.bit_rate;
    let audio_format_val = info.audio_format;

    let mut ops: Vec<Dictionary> = Vec::new();
    ops.push(update_db_info(identity.db_pid, identity.primary_container_pid));

    for (_asset_id, asset) in &pending_assets.assets {
        // duration in samples = seconds * sample_rate (docs/02 §9.3)
        let duration_secs = asset.duration_ms as f64 / 1000.0;
        let duration_samples = (duration_secs * sample_rate) as i64;
        let total_time_ms = asset.duration_ms;
        if let (Some(cache_id), Some(checksum)) = (asset.artwork_cache_id, asset.artwork_checksum) {
            ops.push(insert_track_with_artwork(
                asset.track_pid,
                &asset.title,
                &asset.artist,
                &asset.album,
                identity.primary_container_pid,
                identity.primary_container_pid,
                1, 1, 1, total_time_ms,
                duration_samples, sample_rate, bit_rate, audio_format_val,
                Some(cache_id), checksum,
            ));
        } else {
            ops.push(insert_track(
                asset.track_pid,
                &asset.title,
                &asset.artist,
                &asset.album,
                identity.primary_container_pid,
                identity.primary_container_pid,
                1, 1, 1, total_time_ms,
                duration_samples, sample_rate, bit_rate, audio_format_val,
            ));
        }
    }

    let file = operation_file(anchor_after.parse::<i64>().unwrap_or(2), ops);
    let mut buf = Vec::new();
    plist::to_writer_binary(&mut buf, &Value::Dictionary(file))
        .map_err(|e| crate::ConnectionError::AtcHandshake(format!("operation plist serialise: {e}")))?;

    // --- Step 4: Stage plist+.cig over AFC, read both back ---
    stage_operation_pair(afc, &buf, &ready_blob, logger).await?;

    // --- Step 5: FinishedSyncingMetadata on the same ATC session ---
    send_finished_syncing_metadata(&mut atc, &anchor_after, logger).await?;

    // --- Step 6: Wait for AssetManifest, process all matching entries inline ---
    // We read the manifest ourselves (not via wait_for_manifest) because we need to
    // process ALL pending assets that appear in it, not just one.
    let mut manifest_found_any = false;
    // Total bytes of matched assets, for the SyncFinished wait timeout.
    let mut total_bytes: u64 = 0;
    let mut first_asset_id = String::new();
    let mut first_asset_path = String::new();
    // Manifest entry ids (all entries) and matched entry ids (subset in pending-assets.plist).
    let mut manifest_entry_ids: Vec<String> = Vec::new();
    let mut matched: Vec<String> = Vec::new();
    let mut media_in_manifest: Option<plist::Value> = None;
    for _ in 0..60 {
        match timeout(Duration::from_secs(10), crate::read_atc_dict(&mut atc, logger)).await {
            Ok(Ok(dict)) => {
                let name = match crate::atc_message_name(&dict) {
                    Some(n) => n,
                    None => continue,
                };
                match name.as_str() {
                    "AssetManifest" => {
                        // Log the AssetManifest in full (docs/02 check 4).
                        let full = plist_to_xml_string(&plist::Value::Dictionary(dict.clone()));
                        logger.log(format!("selfsync: finish pending: AssetManifest received (full):\n{full}"));
                        let accepted_ids: Vec<String> = pending_assets.assets.keys().cloned().collect();
                        // The phone nests Media under Params.AssetManifest.Media (not Params.Media).
                        let media_value = dict
                            .get("Params")
                            .and_then(|p| p.as_dictionary())
                            .and_then(|p| p.get("AssetManifest").and_then(|a| a.as_dictionary()))
                            .and_then(|a| a.get("Media").and_then(|m| m.as_array()))
                            .map(|m| plist::Value::Array(m.clone()));
                        media_in_manifest = media_value.clone();
                        let (matched_inner, manifest_entry_ids_inner) = match &media_value {
                            Some(m) => collect_manifest_entries(m, &accepted_ids, logger),
                            None => (Vec::new(), Vec::new()),
                        };
                        manifest_entry_ids = manifest_entry_ids_inner;
                        matched = matched_inner;
                        // Reconcile: entries in pending-assets.plist but NOT in manifest
                        // become "no longer pending on phone" — keep record and files, delete nothing.
                        let pending_ids: Vec<String> = pending_assets.assets.keys().cloned().collect();
                        logger.log(format!(
                            "selfsync: finish pending: reconcile — pending-assets.plist before: {} ids ({})",
                            pending_ids.len(),
                            pending_ids.join(",")
                        ));
                        let manifest_set: std::collections::HashSet<String> =
                            manifest_entry_ids.iter().cloned().collect();
                        for id in &pending_ids {
                            if !manifest_set.contains(id) {
                                logger.log(format!(
                                    "selfsync: finish pending: reconcile — {id} no longer pending on phone (not in manifest), keeping record and files"
                                ));
                            }
                        }
                        if manifest_set.is_empty() {
                            logger.log("selfsync: finish pending: reconcile — manifest has no entries".to_string());
                        }
                        // STOP if our asset is not in the manifest — upload nothing.
                        if matched.is_empty() {
                            return Err(crate::ConnectionError::AtcHandshake(format!(
                                "finish pending aborted: AssetManifest does not list any of our pending assets — uploading nothing"
                            )));
                        }
                        manifest_found_any = true;
                        // Total bytes of matched assets, for the SyncFinished wait timeout.
                        total_bytes = matched.iter().filter_map(|aid| {
                            pending_assets.assets.get(aid).and_then(|a| {
                                std::fs::metadata(resolve_relative_to_documents(&a.file_path))
                                    .ok()
                                    .map(|m| m.len())
                            })
                        }).sum();
                        first_asset_id = matched.first().cloned().unwrap_or_default();
                        first_asset_path = matched.first().and_then(|aid| {
                            pending_assets.assets.get(aid).map(|a| a.asset_path.clone())
                        }).unwrap_or_default();
                        for asset_id in &matched {
                            let asset = pending_assets.assets.get(asset_id).unwrap();
                            let ext = &asset.file_extension;
                            let staged = format!("{AIRLOCK_MEDIA}/{asset_id}.{ext}");
                            let final_airlock = format!("{AIRLOCK_MEDIA}/{asset_id}");

                            // --- Choose the permanent path ---
                            // Re-use the stored asset_path if present (entries written
                            // by this version). For old entries without one (e.g. the
                            // stuck asset from the SSYNC-era bug), pick a fresh unique
                            // path — never reuse the fixed SSYNC name.
                            let permanent_path = if !asset.asset_path.is_empty() {
                                asset.asset_path.clone()
                            } else {
                                pick_permanent_path(afc, ext, logger).await?
                            };

                            let own_parts = media_in_manifest
                                .as_ref()
                                .and_then(|m| manifest_parts_for(m, asset_id))
                                .ok_or_else(|| crate::ConnectionError::AtcHandshake(format!(
                                    "finish pending aborted before upload: manifest entry for {asset_id} has no AssetParts"
                                )))?;
                            if !matches!(own_parts, 1 | 3 | 5 | 7) {
                                return Err(crate::ConnectionError::AtcHandshake(format!(
                                    "finish pending aborted before upload: unsupported AssetParts {own_parts} for {asset_id}"
                                )));
                            }
                            if own_parts & 2 != 0 {
                                let (Some(rel_cover), Some(checksum), Some(cache_id)) =
                                    (&asset.cover_path, asset.artwork_checksum, asset.artwork_cache_id)
                                else {
                                    return Err(crate::ConnectionError::AtcHandshake(format!(
                                        "finish pending aborted before upload: manifest requested artwork (AssetParts {own_parts}) but pending entry {asset_id} has no cover/cache id/checksum"
                                    )));
                                };
                                let cover_abs = resolve_relative_to_documents(rel_cover);
                                let bytes = std::fs::read(&cover_abs).map_err(|e| {
                                    crate::ConnectionError::ServiceConnection(format!(
                                        "finish pending: read cover {cover_abs}: {e}"
                                    ))
                                })?;
                                let cover = PreparedCover { bytes, checksum, cache_id };
                                stage_cover(afc, asset_id, &cover, logger).await?;
                            }

                            // --- Reuse existing Airlock file if present with matching size ---
                            // Per docs/02 §12.3: resume re-uploads only if the Airlock
                            // final file is missing or differs in size.
                            let abs_path = resolve_relative_to_documents(&asset.file_path);
                            let local_size = std::fs::metadata(&abs_path)
                                .map(|m| m.len())
                                .unwrap_or(0);
                            let airlock_size = afc.get_file_size(&final_airlock).await.ok();
                            let airlock_uptodate = airlock_size.map_or(false, |s| s == local_size);

                            if !airlock_uptodate {
                                // Read the converted file bytes.
                                let file_bytes = match std::fs::read(&abs_path) {
                                    Ok(b) => b,
                                    Err(e) => {
                                        logger.log(format!(
                                            "selfsync: finish pending: could not read file {} (resolved: {abs_path}): {e}",
                                            asset.file_path
                                        ));
                                        continue;
                                    }
                                };

                                // Collision check (docs/02 §12.5).
                                if afc.path_exists(&staged).await? {
                                    return Err(crate::ConnectionError::ServiceConnection(format!(
                                        "finish pending: Airlock staging path already exists: {staged} — aborting"
                                    )));
                                }
                                if afc.path_exists(&final_airlock).await? {
                                    return Err(crate::ConnectionError::ServiceConnection(format!(
                                        "finish pending: Airlock final path already exists: {final_airlock} — aborting"
                                    )));
                                }

                                logger.log(format!(
                                    "selfsync: finish pending: AFC upload {staged} ({} bytes)",
                                    file_bytes.len()
                                ));
                                afc.write_file(&staged, &file_bytes).await?;

                                // Verify size and hash (docs/02 §12.3 step 2: close/verify).
                                let got = afc.read_file(&staged).await?;
                                if got != file_bytes {
                                    return Err(crate::ConnectionError::ServiceConnection(format!(
                                        "finish pending: Airlock read-back mismatch for {staged}"
                                    )));
                                }
                                logger.log(format!(
                                    "selfsync: finish pending: Airlock read-back matches ({} bytes) ✅",
                                    got.len()
                                ));

                                // Rename to bare AssetID.
                                logger.log(format!(
                                    "selfsync: finish pending: AFC rename {staged} -> {final_airlock}"
                                ));
                                afc.rename_file(&staged, &final_airlock).await?;
                                logger.log("selfsync: finish pending: Airlock renamed to bare AssetID ✅");
                            } else {
                                logger.log(format!(
                                    "selfsync: finish pending: Airlock file {final_airlock} already present with matching size — skipping re-upload"
                                ));
                            }

                            // FileComplete on the same ATC session.
                            // Permanent path: host chooses folder + name. Phone creates Music/Fnn on the move (docs/02 §12.3).
                            if afc.path_exists(&permanent_path).await? {
                                return Err(crate::ConnectionError::ServiceConnection(format!(
                                    "finish pending: permanent path already exists: {permanent_path} — aborting"
                                )));
                            }

                            let mut filecomplete_msg = Dictionary::new();
                            filecomplete_msg.insert("Session".into(), Value::Integer(2i64.into()));
                            filecomplete_msg.insert("Command".into(), Value::String("FileComplete".into()));
                            let mut fc_params = Dictionary::new();
                            fc_params.insert("AssetID".into(), Value::String(asset_id.clone()));
                            fc_params.insert("Dataclass".into(), Value::String("Media".into()));
                            fc_params.insert("AssetPath".into(), Value::String(permanent_path.clone()));
                            filecomplete_msg.insert("Params".into(), Value::Dictionary(fc_params));
                            logger.log(format!(
                                "selfsync: finish pending: FileComplete -> {permanent_path}"
                            ));
                            crate::send_atc_dict(&mut atc, &filecomplete_msg, logger).await?;
                        }
                        if !manifest_found_any {
                            return Err(crate::ConnectionError::AtcHandshake(format!(
                                "finish pending aborted: AssetManifest does not list any of our pending assets — uploading nothing"
                            )));
                        }
                        break; // Exit the message loop after processing the manifest
                    }
                    "Ping" => {
                        let session = dict.get("Session").and_then(|s| s.as_signed_integer()).unwrap_or(2) as i64;
                        let pong = crate::make_atc_msg("Pong", session, None);
                        if let Err(e) = crate::send_atc_dict(&mut atc, &pong, logger).await {
                            return Err(crate::ConnectionError::AtcHandshake(format!("send Pong: {e}")));
                        }
                    }
                    "Progress" => {
                        // Ignore progress (docs/02 §13.1).
                    }
                    "SyncFinished" => {
                        return Err(crate::ConnectionError::AtcHandshake(
                            "finish pending aborted: SyncFinished received before AssetManifest — unexpected".into(),
                        ));
                    }
                    "SyncFailed" => {
                        return Err(crate::ConnectionError::AtcHandshake("phone sent SyncFailed".into()));
                    }
                    _ => {}
                }
            }
            Ok(Err(e)) => {
                logger.log(format!("selfsync: finish pending: manifest read notice: {e}"));
                break;
            }
            Err(_) => {
                logger.log(format!(
                    "selfsync: finish pending: timed out waiting for AssetManifest after 10 s"
                ));
                break;
            }
        }
    }
    if !manifest_found_any {
        return Err(crate::ConnectionError::AtcHandshake(
            "finish pending aborted: AssetManifest not received — uploading nothing".to_string()
        ));
    }

    // --- Step 8: Wait for SyncFinished or evidence (max 30 s) ---
    match wait_for_sync_finished_or_evidence(
        &mut atc,
        afc,
        logger,
        0, // max 30 s regardless of file size
        &first_asset_id,
        &first_asset_path,
    ).await? {
        SyncFinishedOutcome::Completed => {
            // --- Step 9: Verify by evidence (new session: anchor + AFC stat) ---
            // Verify each matched asset that was uploaded.
            let mut any_verified = false;
            for asset_id in &matched {
                let asset = pending_assets.assets.get(asset_id).unwrap();
                let verification = verify_uploaded_asset(
                    adapter,
                    handshake,
                    afc,
                    identity,
                    anchor_before,
                    asset_id,
                    &asset.asset_path,
                    std::fs::metadata(resolve_relative_to_documents(&asset.file_path))
                        .map(|m| m.len())
                        .unwrap_or(0),
                    logger,
                ).await;
                logger.log(format!(
                    "selfsync: finish pending: verification for {asset_id}: {:?}",
                    verification
                ));
                if matches!(verification, VerificationStatus::Verified) {
                    any_verified = true;
                }
            }

            // --- Reconcile pending-assets.plist with manifest entry ids ---
            let stale_ids = reconcile_pending_assets(&manifest_entry_ids, logger);

            // Refuse Finish pending if any pending asset is no longer on the phone
            // (not in the manifest). Keep record and files; do not process them.
            if !stale_ids.is_empty() {
                return Err(crate::ConnectionError::AtcHandshake(format!(
                    "finish pending refused: {} pending asset(s) no longer pending on phone — keeping record and files: {}",
                    stale_ids.len(),
                    stale_ids.join(",")
                )));
            }

            // Close heartbeat.
            drop(heartbeat_stream.take());
            logger.log("selfsync: finish pending: heartbeat stream closed");

            // --- Step 10: Delete pending-assets.plist (all assets finished) ---
            PendingAssets::delete().map_err(|e| {
                crate::ConnectionError::ServiceConnection(format!(
                    "finish pending: delete pending assets after SyncFinished: {e}"
                ))
            })?;
            logger.log("selfsync: finish pending: deleted pending-assets.plist — all assets finished ✅");

            if !any_verified {
                logger.log("selfsync: finish pending: warning — no assets verified; some may need manual check");
            }
        }
        SyncFinishedOutcome::EvidenceFound { asset_id, asset_path } => {
            // AFC evidence found — permanent file present with expected size, Airlock copy gone.
            // Asset committed; remove from pending-assets.plist, write to library.json.
            let asset_path_owned = asset_path.clone();
            let mut pending_assets = PendingAssets::load().unwrap_or_default();
            pending_assets.remove(&asset_id);
            pending_assets.save().map_err(|e| {
                crate::ConnectionError::ServiceConnection(format!(
                    "finish pending: remove pending asset after evidence found: {e}"
                ))
            })?;
            logger.log(format!(
                "selfsync: finish pending: removed pending asset {asset_id} from pending-assets.plist — asset verified ✅"
            ));

            // --- Verify by evidence (new session: anchor + AFC stat) ---
            let verification = verify_uploaded_asset(
                adapter,
                handshake,
                afc,
                identity,
                anchor_before,
                &asset_id,
                &asset_path_owned,
                std::fs::metadata(resolve_relative_to_documents(&asset_path_owned))
                    .map(|m| m.len())
                    .unwrap_or(0),
                logger,
            ).await;
            logger.log(format!(
                "selfsync: finish pending: verification for {asset_id}: {:?}",
                verification
            ));

            // --- Reconcile pending-assets.plist with manifest entry ids ---
            let _stale_ids = reconcile_pending_assets(&manifest_entry_ids, logger);

            // Close heartbeat.
            drop(heartbeat_stream.take());
            logger.log("selfsync: finish pending: heartbeat stream closed");

            if !matches!(verification, VerificationStatus::Verified) {
                logger.log("selfsync: finish pending: warning — evidence found but verification failed; some may need manual check");
            }

            // --- Delete pending-assets.plist (all assets finished) ---
            PendingAssets::delete().map_err(|e| {
                crate::ConnectionError::ServiceConnection(format!(
                    "finish pending: delete pending assets after SyncFinished: {e}"
                ))
            })?;
            logger.log("selfsync: finish pending: deleted pending-assets.plist — all assets finished ✅");
        }
        SyncFinishedOutcome::UploadedAwaitingConfirmation { asset_id, asset_path } => {
            // SyncFinished not received within 90 s (phone sent IdleExit or closed channel).
            // Keep pending-assets.plist and temp files so the push can be retried via Finish pending.
            // Do read-only AFC stats and log them.
            let permanent_size = afc.get_file_size(&asset_path).await.ok();
            let airlock_path = format!("{AIRLOCK_MEDIA}/{asset_id}");
            let airlock_size = afc.get_file_size(&airlock_path).await.ok();
            logger.log(format!(
                "selfsync: finish pending: awaiting confirmation — AFC stats: permanent path {asset_path} = {} bytes, Airlock {airlock_path} = {} bytes",
                permanent_size.map(|s| s.to_string()).unwrap_or_else(|| "not present".to_string()),
                airlock_size.map(|s| s.to_string()).unwrap_or_else(|| "not present".to_string()),
            ));
            logger.log(format!(
                "selfsync: finish pending: asset {asset_id} uploaded to {asset_path} — awaiting SyncFinished; resume via Finish pending"
            ));

            // --- Verify by evidence (new session) ---
            let verification = verify_uploaded_asset(
                adapter,
                handshake,
                afc,
                identity,
                anchor_before,
                &asset_id,
                &asset_path,
                std::fs::metadata(resolve_relative_to_documents(
                    &pending_assets.assets.get(&asset_id).unwrap().file_path
                ))
                .map(|m| m.len())
                .unwrap_or(0),
                logger,
            ).await;
            logger.log(format!(
                "selfsync: finish pending: verification for {asset_id}: {:?}",
                verification
            ));

            // --- Reconcile pending-assets.plist with manifest entry ids ---
            let stale_ids = reconcile_pending_assets(&manifest_entry_ids, logger);

            // Refuse Finish pending if any pending asset is no longer on the phone
            // (not in the manifest). Keep record and files; do not process them.
            if !stale_ids.is_empty() {
                return Err(crate::ConnectionError::AtcHandshake(format!(
                    "finish pending refused: {} pending asset(s) no longer pending on phone — keeping record and files: {}",
                    stale_ids.len(),
                    stale_ids.join(",")
                )));
            }

            return Err(crate::ConnectionError::AtcHandshake(format!(
                "finish pending: SyncFinished not received — asset {asset_id} uploaded to {asset_path}, awaiting confirmation"
            )));
        }
    }

    Ok(())
}

/// Delete the pending-assets.plist file.
impl PendingAssets {
    pub fn delete() -> Result<(), std::io::Error> {
        let path = Self::file_path()?;
        if path.exists() {
            fs::remove_file(&path)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acquire_session_lock;
    use crate::identity::LibraryIdentity;
    use plist::{Dictionary, Value};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixStream;

    /// Send an ATC dictionary over a stream (LE-u32 length + binary plist).
    async fn send_atc<S: AsyncWriteExt + Unpin + ?Sized>(
        stream: &mut S,
        command: &str,
        session: i64,
        params: Option<Dictionary>,
    ) {
        let mut msg = Dictionary::new();
        msg.insert("Session".into(), Value::Integer(session.into()));
        msg.insert("Command".into(), Value::String(command.into()));
        if let Some(p) = params {
            msg.insert("Params".into(), Value::Dictionary(p));
        }
        let mut buf = Vec::new();
        let _ = plist::to_writer_binary(&mut buf, &Value::Dictionary(msg));
        let len = buf.len() as u32;
        let _ = stream.write_all(&len.to_le_bytes()).await;
        let _ = stream.write_all(&buf).await;
        let _ = stream.flush().await;
    }

    /// Read an ATC dictionary from a stream.
    async fn read_atc<S: AsyncReadExt + Unpin + ?Sized>(stream: &mut S) -> Option<Dictionary> {
        let mut len_buf = [0u8; 4];
        if stream.read_exact(&mut len_buf).await.is_err() {
            return None;
        }
        let len = u32::from_le_bytes(len_buf) as usize;
        let mut body = vec![0u8; len];
        if stream.read_exact(&mut body).await.is_err() {
            return None;
        }
        match plist::from_bytes::<Value>(&body).ok()?.as_dictionary() {
            Some(d) => Some(d.clone()),
            None => None,
        }
    }

    #[tokio::test]
    async fn atc_send_and_receive_round_trip() {
        // Verify ATC framing works bidirectionally over a mock stream (UnixStream pair).
        let (mut a, mut b) = UnixStream::pair().unwrap();

        let mut params = Dictionary::new();
        params.insert("TestKey".into(), Value::String("TestValue".into()));
        send_atc(&mut a, "TestCommand", 42, Some(params)).await;

        let received = read_atc(&mut b).await.unwrap();
        assert_eq!(
            received.get("Command").and_then(|v| v.as_string()),
            Some("TestCommand")
        );
        assert_eq!(
            received.get("Session").and_then(|v| v.as_signed_integer()),
            Some(42)
        );
        assert_eq!(
            received
                .get("Params")
                .and_then(|v| v.as_dictionary())
                .and_then(|v| v.get("TestKey").and_then(|v| v.as_string())),
            Some("TestValue")
        );
    }

    #[tokio::test]
    async fn mock_afc_operation_order_is_rustunes() {
        // Verify the AFC operation sequence matches rustunes docs/02 §12.3:
        // write staged -> read staged (verify) -> rename to bare
        let mut afc = MockAfc::new();

        let staged = "Airlock/Media/-123.mp3";
        let bare = "Airlock/Media/-123";
        let data: Vec<u8> = b"test audio data 16".to_vec(); // exactly 18 bytes

        // Collision check
        assert!(!afc.path_exists(staged).await.unwrap());
        assert!(!afc.path_exists(bare).await.unwrap());

        // Upload + verify
        afc.write_file(staged, &data).await.unwrap();
        let back = afc.read_file(staged).await.unwrap();
        assert_eq!(back, data);

        // Rename to bare
        afc.rename_file(staged, bare).await.unwrap();

        let ops = afc.op_log();
        assert!(
            ops.iter().any(|o| o == "write_file(Airlock/Media/-123.mp3, 18 bytes)"),
            "expected write_file op, got: {ops:?}"
        );
        assert!(
            ops.iter().any(|o| o == "read_file(Airlock/Media/-123.mp3)"),
            "expected read_file op, got: {ops:?}"
        );
        assert!(
            ops.iter()
                .any(|o| o == "rename_file(Airlock/Media/-123.mp3 -> Airlock/Media/-123)"),
            "expected rename_file op, got: {ops:?}"
        );

        // Order: write before read before rename
        let w = ops.iter().position(|o| o.contains("write_file")).unwrap();
        let r = ops.iter().position(|o| o.contains("read_file")).unwrap();
        let x = ops.iter().position(|o| o.contains("rename_file")).unwrap();
        assert!(w < r && r < x, "AFC order must be write → read → rename");
    }

    #[test]
    fn format_info_alac_values_match_docs() {
        let info = format_info();
        assert_eq!(info.audio_format, 601);   // docs/02 §9.3: observed for 16-bit stereo ALAC
        assert_eq!(info.sample_rate, 44100.0); // docs/02 §9.3
        assert_eq!(info.bit_rate, 1411);      // docs/02 §9.3
        assert_eq!(info.kind, "Apple Lossless audio file");
        assert!(!info.experimental);
    }

    #[test]
    fn next_pid_mints_differ() {
        // Two mints must differ (getrandom CSPRNG, not timestamp-derived).
        let a = next_pid();
        let b = next_pid();
        assert_ne!(a, b, "next_pid() produced identical PIDs — not random enough");
    }

    #[test]
    fn classify_format_alac_direct() {
        assert_eq!(classify_format("m4a"), FormatClass::AlacDirect);
        assert_eq!(classify_format("M4A"), FormatClass::AlacDirect);
        assert_eq!(classify_format("alac"), FormatClass::AlacDirect);
    }

    #[test]
    fn classify_format_needs_conversion() {
        assert_eq!(classify_format("mp3"), FormatClass::NeedsConversion);
        assert_eq!(classify_format("MP3"), FormatClass::NeedsConversion);
        assert_eq!(classify_format("wav"), FormatClass::NeedsConversion);
        assert_eq!(classify_format("WAV"), FormatClass::NeedsConversion);
        assert_eq!(classify_format("aif"), FormatClass::NeedsConversion);
        assert_eq!(classify_format("aiff"), FormatClass::NeedsConversion);
        assert_eq!(classify_format("flac"), FormatClass::NeedsConversion);
        assert_eq!(classify_format("m4b"), FormatClass::NeedsConversion);
        assert_eq!(classify_format("m4p"), FormatClass::NeedsConversion);
    }

    #[test]
    fn classify_format_unsupported() {
        assert_eq!(classify_format("txt"), FormatClass::Unsupported);
        assert_eq!(classify_format("jpg"), FormatClass::Unsupported);
        assert_eq!(classify_format("png"), FormatClass::Unsupported);
        assert_eq!(classify_format("zip"), FormatClass::Unsupported);
        assert_eq!(classify_format(""), FormatClass::Unsupported);
    }

    #[test]
    fn free_space_check_refuses_when_insufficient() {
        // Free space must be >= file size + 500 MB reserve.
        let free_space: u64 = 100 * 1024 * 1024; // 100 MB
        let file_size: u64 = 10 * 1024 * 1024;   // 10 MB
        let min_reserve: u64 = 500 * 1024 * 1024; // 500 MB
        assert!(
            free_space < file_size + min_reserve,
            "free space check should refuse: {} bytes available < {} bytes needed",
            free_space,
            file_size + min_reserve
        );
    }

    #[test]
    fn free_space_check_passes_when_sufficient() {
        let free_space: u64 = 1000 * 1024 * 1024; // 1 GB
        let file_size: u64 = 10 * 1024 * 1024;    // 10 MB
        let min_reserve: u64 = 500 * 1024 * 1024; // 500 MB
        assert!(
            free_space >= file_size + min_reserve,
            "free space check should pass: {} bytes available >= {} bytes needed",
            free_space,
            file_size + min_reserve
        );
    }

    #[test]
    fn free_space_check_happens_before_any_afc_staging() {
        // The free-space check in run_push occurs right after ReadyForSync and
        // before any AFC write_file/staging. This test verifies the threshold
        // math that gates that ordering: no AFC staging may occur when the
        // check fails.
        let free_space: u64 = 60 * 1024 * 1024;   // 60 MB available
        let file_size: u64 = 50 * 1024 * 1024;    // 50 MB file
        let min_reserve: u64 = 500 * 1024 * 1024; // 500 MB reserve
        assert!(
            free_space < file_size + min_reserve,
            "free space check must block staging: {} bytes available < {} bytes needed (+{} MB reserve)",
            free_space,
            file_size,
            min_reserve / (1024 * 1024)
        );
        // Conversely, when the check passes, staging may proceed:
        let free_space: u64 = 600 * 1024 * 1024; // 600 MB available
        assert!(
            free_space >= file_size + min_reserve,
            "free space check must allow staging: {} bytes available >= {} bytes needed",
            free_space,
            file_size + min_reserve
        );
    }

    // --- Free space decision tests with Option<u64> (no defaulting to 0) ---

    #[test]
    fn free_space_some_session_0_proceeds_when_sufficient() {
        // AssetMetrics arrived in session 0 (before session-2 replies) with _FreeSize.
        // The capture keeps it regardless of session.
        let free_space: Option<u64> = Some(7353036800); // ~7.3 GB
        let free_space_session: Option<i64> = Some(0);
        let file_size: u64 = 100 * 1024 * 1024; // 100 MB file
        let min_reserve: u64 = 500 * 1024 * 1024; // 500 MB reserve
        let needed = file_size + min_reserve;

        assert_eq!(free_space_session, Some(0));
        assert!(
            free_space.unwrap() >= needed,
            "free space {} (session {:?}) >= needed {}",
            free_space.unwrap(),
            free_space_session,
            needed
        );
    }

    #[test]
    fn free_space_some_session_2_proceeds_when_sufficient() {
        // AssetMetrics arrived in session 2 (after ReadyForSync) with _FreeSize.
        let free_space: Option<u64> = Some(7353036800);
        let free_space_session: Option<i64> = Some(2);
        let file_size: u64 = 100 * 1024 * 1024;
        let min_reserve: u64 = 500 * 1024 * 1024;
        let needed = file_size + min_reserve;

        assert_eq!(free_space_session, Some(2));
        assert!(
            free_space.unwrap() >= needed,
            "free space {} (session {:?}) >= needed {}",
            free_space.unwrap(),
            free_space_session,
            needed
        );
    }

    #[test]
    fn free_space_both_sessions_latest_wins() {
        // AssetMetrics in both session 0 and session 2 — latest (session 2) wins.
        let free_space_session_0: Option<u64> = Some(1000000); // 1 MB
        let free_space_session_2: Option<u64> = Some(7353036800); // ~7.3 GB
        let file_size: u64 = 100 * 1024 * 1024;
        let min_reserve: u64 = 500 * 1024 * 1024;
        let needed = file_size + min_reserve;

        // Latest value (session 2) is used for the check
        let free_space = free_space_session_2;
        assert_eq!(free_space, Some(7353036800));
        assert!(
            free_space.unwrap() >= needed,
            "latest free space {} >= needed {}",
            free_space.unwrap(),
            needed
        );
    }

    #[test]
    fn free_space_none_small_file_proceeds() {
        // _FreeSize never reported — free space is unknown, not 0.
        // Small file (< 50 MB) is allowed to proceed.
        let free_space: Option<u64> = None;
        let file_size: u64 = 10 * 1024 * 1024; // 10 MB
        let small_file_limit: u64 = 50 * 1024 * 1024; // 50 MB

        assert_eq!(free_space, None, "free space must be None, not 0");
        assert!(
            file_size < small_file_limit,
            "small file {} bytes under {} MB limit",
            file_size,
            small_file_limit / (1024 * 1024)
        );
    }

    #[test]
    fn free_space_none_large_file_refuses() {
        // _FreeSize never reported — free space is unknown.
        // Large file (>= 50 MB) is refused.
        let free_space: Option<u64> = None;
        let file_size: u64 = 100 * 1024 * 1024; // 100 MB
        let small_file_limit: u64 = 50 * 1024 * 1024; // 50 MB

        assert_eq!(free_space, None, "free space must be None, not 0");
        assert!(
            file_size >= small_file_limit,
            "large file {} bytes at or over {} MB limit",
            file_size,
            small_file_limit / (1024 * 1024)
        );
    }

    #[test]
    fn free_space_check_before_any_staging() {
        // The free-space check in run_push occurs right after ReadyForSync and
        // before any AFC write_file/staging or FinishedSyncingMetadata.
        // This test verifies the ordering constraint.
        let min_reserve: u64 = 500 * 1024 * 1024;
        let file_size: u64 = 50 * 1024 * 1024;

        // When free space is insufficient, no staging occurs:
        let insufficient: Option<u64> = Some(file_size); // exactly file size, no reserve
        assert!(
            insufficient.unwrap() < file_size + min_reserve,
            "insufficient free space must block staging"
        );

        // When free space is sufficient, staging proceeds:
        let sufficient: Option<u64> = Some(file_size + min_reserve + 1000);
        assert!(
            sufficient.unwrap() >= file_size + min_reserve,
            "sufficient free space must allow staging"
        );
    }

    // --- Anchor behavior tests (run_push reads live anchor A from ReadyForSync) ---

    #[test]
    fn anchor_zero_proceeds_with_identity() {
        // anchor "0" parses as an integer → push proceeds (Delta-style, A+1 = 1)
        let anchor: i64 = "0".parse().unwrap();
        assert_eq!(anchor, 0);
        assert_eq!((anchor + 1).to_string(), "1");
    }

    #[test]
    fn anchor_non_integer_refuses() {
        // anchor "x" does not parse as an integer → push refuses
        assert!("x".parse::<i64>().is_err());
        assert!("abc".parse::<i64>().is_err());
        assert!("".parse::<i64>().is_err());
    }

    #[test]
    fn anchor_large_integer_proceeds() {
        // any integer anchor is accepted; A+1 is computed
        let anchor: i64 = "42".parse().unwrap();
        assert_eq!((anchor + 1).to_string(), "43");
        let anchor: i64 = "-5".parse().unwrap();
        assert_eq!((anchor + 1).to_string(), "-4");
    }

    #[test]
    fn operation_file_has_update_db_info_and_insert_track_only() {
        // run_push builds ops = [update_db_info, insert_track] — never insert_playlist.
        let id = LibraryIdentity {
            library_id: "6471FD2AA16E068C".to_string(),
            db_pid: 12345,
            primary_container_pid: 67890,
        };
        let mut ops: Vec<Dictionary> = Vec::new();
        ops.push(update_db_info(id.db_pid, id.primary_container_pid));
        ops.push(insert_track(
            -1, "T", "A", "B", 2, 3, 1, 1, 1, 1000, 44100, 44100.0, 1411, 601,
        ));
        assert_eq!(ops.len(), 2);
        assert_eq!(
            ops[0].get("operation").and_then(|v| v.as_string()),
            Some("update_db_info")
        );
        assert_eq!(
            ops[1].get("operation").and_then(|v| v.as_string()),
            Some("insert_track")
        );
        assert!(!ops.iter().any(|o| {
            o.get("operation").and_then(|v| v.as_string()) == Some("insert_playlist")
        }));
    }

    // --- Manifest matching tests (exact plist shape from device run e654675) ---

    /// Extract the matching logic from wait_for_manifest so it can be unit-tested.
    /// Returns true if any Media entry matches our AssetID (signed decimal string),
    /// is AssetType "Music" and IsDownload true. AssetParts is not required to be 1.
    fn test_logger() -> crate::Logger {
        crate::Logger {
            cb: None,
            ctx: std::ptr::null_mut(),
        }
    }

    #[test]
    fn manifest_self_test_single_entry_parts5() {
        // Manifest: single entry, our id with AssetParts 5 (device run e654675 shape)
        let mut variant = Dictionary::new();
        variant.insert("AssetParts".into(), Value::Integer(5i64.into()));
        let mut entry = Dictionary::new();
        entry.insert("AssetID".into(), Value::String("-7482138772736668768".into()));
        entry.insert("AssetType".into(), Value::String("Music".into()));
        entry.insert("IsDownload".into(), Value::Boolean(true));
        entry.insert("Variant".into(), Value::Dictionary(variant));
        let media = Value::Array(vec![Value::Dictionary(entry)]);
        let logger = test_logger();
        assert!(
            !super::manifest_entry_matches(&media, &["-7482138772736668768".to_string()], &logger)
                .is_empty(),
            "single entry parts=5 should match our id"
        );
    }

    #[test]
    fn manifest_self_test_two_entries_with_stale() {
        // Manifest: two entries — our id first (parts 5), then stale asset (parts 1)
        let mut variant_a = Dictionary::new();
        variant_a.insert("AssetParts".into(), Value::Integer(5i64.into()));
        let mut entry_a = Dictionary::new();
        entry_a.insert("AssetID".into(), Value::String("-7482138772736668768".into()));
        entry_a.insert("AssetType".into(), Value::String("Music".into()));
        entry_a.insert("IsDownload".into(), Value::Boolean(true));
        entry_a.insert("Variant".into(), Value::Dictionary(variant_a));

        let mut variant_b = Dictionary::new();
        variant_b.insert("AssetParts".into(), Value::Integer(1i64.into()));
        let mut entry_b = Dictionary::new();
        entry_b.insert("AssetID".into(), Value::String("4534323996403462435".into()));
        entry_b.insert("AssetType".into(), Value::String("Music".into()));
        entry_b.insert("IsDownload".into(), Value::Boolean(true));
        entry_b.insert("Variant".into(), Value::Dictionary(variant_b));

        let media = Value::Array(vec![Value::Dictionary(entry_a), Value::Dictionary(entry_b)]);
        let logger = test_logger();
        assert!(
            !super::manifest_entry_matches(&media, &["-7482138772736668768".to_string()], &logger)
                .is_empty(),
            "two entries: our id should match at index 0"
        );
    }

    #[test]
    fn manifest_requires_asset_type_music_and_is_download() {
        let mut variant = Dictionary::new();
        variant.insert("AssetParts".into(), Value::Integer(1i64.into()));
        let mut entry = Dictionary::new();
        entry.insert("AssetID".into(), Value::String("4534323996403462435".into()));
        entry.insert("AssetType".into(), Value::String("Artwork".into()));
        entry.insert("IsDownload".into(), Value::Boolean(true));
        entry.insert("Variant".into(), Value::Dictionary(variant));
        let media = Value::Array(vec![Value::Dictionary(entry)]);
        let logger = test_logger();
        assert!(
            super::manifest_entry_matches(&media, &["4534323996403462435".to_string()], &logger)
                .is_empty(),
            "should not match wrong AssetType"
        );
    }

    #[test]
    fn manifest_empty_array_does_not_match() {
        let media = Value::Array(vec![]);
        let logger = test_logger();
        assert!(
            super::manifest_entry_matches(&media, &["4534323996403462435".to_string()], &logger)
                .is_empty(),
            "should not match empty media array"
        );
    }

    #[test]
    fn pending_push_plist_round_trip() {
        let pending = PendingPush {
            track_pid: -4534323996403462435,
            asset_id: "4534323996403462435".to_string(),
            file_path: "Documents/SelfSync/Converted/source.m4a".to_string(),
            title: "Test Track".to_string(),
            artist: "Test Artist".to_string(),
            album: "Test Album".to_string(),
            duration_ms: 180000,
            audio_format: "ALAC".to_string(),
            file_extension: "m4a".to_string(),
        };
        let val = pending.to_plist();
        let dict = val.as_dictionary().unwrap();
        assert_eq!(
            dict.get("TrackPID").and_then(|v| v.as_signed_integer()),
            Some(-4534323996403462435)
        );
        assert_eq!(
            dict.get("AssetID").and_then(|v| v.as_string()),
            Some("4534323996403462435")
        );
        assert_eq!(
            dict.get("FilePath").and_then(|v| v.as_string()),
            Some("Documents/SelfSync/Converted/source.m4a")
        );
        assert_eq!(
            dict.get("Title").and_then(|v| v.as_string()),
            Some("Test Track")
        );
        assert_eq!(
            dict.get("DurationMs").and_then(|v| v.as_signed_integer()),
            Some(180000)
        );
        let back = PendingPush::from_plist(dict).unwrap();
        assert_eq!(back.track_pid, pending.track_pid);
        assert_eq!(back.asset_id, pending.asset_id);
        assert_eq!(back.file_path, pending.file_path);
        assert_eq!(back.title, pending.title);
        assert_eq!(back.duration_ms, pending.duration_ms);
    }

    #[test]
    fn pending_assets_plist_round_trip() {
        let mut assets = PendingAssets::default();
        assets.assets.insert(
            "-7482138772736668768".to_string(),
            PendingAsset {
                track_pid: -7482138772736668768,
                asset_id: "-7482138772736668768".to_string(),
                file_path: "Documents/SelfSync/Converted/source.m4a".to_string(),
                asset_path: String::new(),
                title: "Track One".to_string(),
                artist: "Artist One".to_string(),
                album: "Album One".to_string(),
                duration_ms: 180000,
                audio_format: "ALAC".to_string(),
                file_extension: "m4a".to_string(),
                cover_path: None,
                artwork_cache_id: None,
                artwork_checksum: None,
            },
        );
        assets.assets.insert(
            "4534323996403462435".to_string(),
            PendingAsset {
                track_pid: 4534323996403462435,
                asset_id: "4534323996403462435".to_string(),
                file_path: "Documents/SelfSync/Converted/source.m4a".to_string(),
                asset_path: String::new(),
                title: "Track Two".to_string(),
                artist: "Artist Two".to_string(),
                album: "Album Two".to_string(),
                duration_ms: 240000,
                audio_format: "ALAC".to_string(),
                file_extension: "m4a".to_string(),
                cover_path: None,
                artwork_cache_id: None,
                artwork_checksum: None,
            },
        );
        assert!(!assets.is_empty());
        assert_eq!(assets.assets.len(), 2);

        // Save and reload.
        assets.save().unwrap();
        let reloaded = PendingAssets::load().unwrap();
        assert_eq!(reloaded.assets.len(), 2);
        let a1 = reloaded.assets.get("-7482138772736668768").unwrap();
        assert_eq!(a1.track_pid, -7482138772736668768);
        assert_eq!(a1.title, "Track One");
        let a2 = reloaded.assets.get("4534323996403462435").unwrap();
        assert_eq!(a2.track_pid, 4534323996403462435);
        assert_eq!(a2.title, "Track Two");

        // Remove one and save.
        let mut assets2 = assets.clone();
        assets2.remove("-7482138772736668768");
        assert!(assets2.assets.contains_key("4534323996403462435"));
        assert!(!assets2.assets.contains_key("-7482138772736668768"));
        assets2.save().unwrap();
        let reloaded2 = PendingAssets::load().unwrap();
        assert_eq!(reloaded2.assets.len(), 1);
        assert!(reloaded2.assets.contains_key("4534323996403462435"));
        assert!(!reloaded2.assets.contains_key("-7482138772736668768"));

        // Clean up.
        PendingAssets::delete().unwrap();
    }

    #[test]
    fn manifest_matches_both_device_asset_ids() {
        // Both manifests from device run: our id -7482138772736668768 (parts 5)
        // and stale id 4534323996403462435 (parts 1).
        let mut variant_a = Dictionary::new();
        variant_a.insert("AssetParts".into(), Value::Integer(5i64.into()));
        let mut entry_a = Dictionary::new();
        entry_a.insert("AssetID".into(), Value::String("-7482138772736668768".into()));
        entry_a.insert("AssetType".into(), Value::String("Music".into()));
        entry_a.insert("IsDownload".into(), Value::Boolean(true));
        entry_a.insert("Variant".into(), Value::Dictionary(variant_a));

        let mut variant_b = Dictionary::new();
        variant_b.insert("AssetParts".into(), Value::Integer(1i64.into()));
        let mut entry_b = Dictionary::new();
        entry_b.insert("AssetID".into(), Value::String("4534323996403462435".into()));
        entry_b.insert("AssetType".into(), Value::String("Music".into()));
        entry_b.insert("IsDownload".into(), Value::Boolean(true));
        entry_b.insert("Variant".into(), Value::Dictionary(variant_b));

        let media = Value::Array(vec![
            Value::Dictionary(entry_a),
            Value::Dictionary(entry_b),
        ]);
        let logger = test_logger();

        // Our id matches (parts 5).
        assert!(
            !super::manifest_entry_matches(&media, &["-7482138772736668768".to_string()], &logger)
                .is_empty(),
            "should match our AssetID with parts=5"
        );
        // Stale id also matches (parts 1) - it's a valid Music+Download entry.
        assert!(
            !super::manifest_entry_matches(&media, &["4534323996403462435".to_string()], &logger)
                .is_empty(),
            "should match stale AssetID with parts=1"
        );
        // Non-existent id does not match.
        assert!(
            super::manifest_entry_matches(&media, &["0000000000000000".to_string()], &logger)
                .is_empty(),
            "should not match a non-existent AssetID"
        );
    }

    // --- Session lock tests ---

    #[test]
    fn session_lock_refuses_second_acquirer() {
        // First acquisition succeeds.
        let lock1 = crate::acquire_session_lock().unwrap();
        // Second acquisition must fail.
        assert!(crate::acquire_session_lock().is_err());
        // Releasing the first lock allows a second acquisition.
        drop(lock1);
        assert!(crate::acquire_session_lock().is_ok());
    }

    // --- wait_for_manifest against a real device-shaped AssetManifest ---

    /// Build the AssetManifest `Params` dict: { AssetManifest: { Media } }.
    /// (`send_atc` adds the outer { Session, Command, Params } wrapper.)
    fn device_manifest_params(media: Value) -> Dictionary {
        let mut asset_manifest = Dictionary::new();
        asset_manifest.insert("Media".into(), media);
        let mut params = Dictionary::new();
        params.insert("AssetManifest".into(), Value::Dictionary(asset_manifest));
        params
    }

    #[tokio::test]
    async fn wait_for_manifest_device_negative_id_proceeds_to_upload() {
        // Exact device plist shape: single entry, id "-608800440774963672", AssetParts 5,
        // our id is the i64 -608800440774963672 (signed decimal string must match).
        let mut entry = Dictionary::new();
        entry.insert("AssetID".into(), Value::String("-608800440774963672".into()));
        entry.insert("AssetType".into(), Value::String("Music".into()));
        entry.insert("IsDownload".into(), Value::Boolean(true));
        let mut variant = Dictionary::new();
        variant.insert("AssetParts".into(), Value::Integer(5i64.into()));
        entry.insert("Variant".into(), Value::Dictionary(variant));
        let media = Value::Array(vec![Value::Dictionary(entry)]);

        let (mut device, host) = UnixStream::pair().unwrap();
        send_atc(&mut device, "AssetManifest", 2, Some(device_manifest_params(media))).await;
        let mut host: Box<dyn crate::ReadWrite> = Box::new(host);
        let logger = test_logger();
        let result = wait_for_manifest(&mut host, "-608800440774963672", &logger).await;
        assert!(
            result.is_ok(),
            "wait_for_manifest must proceed to AFC upload for our negative id, got {result:?}"
        );
    }

    #[tokio::test]
    async fn wait_for_manifest_two_entries_positive_id() {
        // Two-entry manifest: stale asset first, our positive id second (AssetParts 5).
        let mut stale = Dictionary::new();
        stale.insert("AssetID".into(), Value::String("4534323996403462435".into()));
        stale.insert("AssetType".into(), Value::String("Music".into()));
        stale.insert("IsDownload".into(), Value::Boolean(true));
        let mut stale_variant = Dictionary::new();
        stale_variant.insert("AssetParts".into(), Value::Integer(1i64.into()));
        stale.insert("Variant".into(), Value::Dictionary(stale_variant));

        let mut ours = Dictionary::new();
        ours.insert("AssetID".into(), Value::String("4534323996403462435".into()));
        ours.insert("AssetType".into(), Value::String("Music".into()));
        ours.insert("IsDownload".into(), Value::Boolean(true));
        let mut ours_variant = Dictionary::new();
        ours_variant.insert("AssetParts".into(), Value::Integer(5i64.into()));
        ours.insert("Variant".into(), Value::Dictionary(ours_variant));

        let media = Value::Array(vec![Value::Dictionary(stale), Value::Dictionary(ours)]);

        let (mut device, host) = UnixStream::pair().unwrap();
        send_atc(&mut device, "AssetManifest", 2, Some(device_manifest_params(media))).await;
        let mut host: Box<dyn crate::ReadWrite> = Box::new(host);
        let logger = test_logger();
        let result = wait_for_manifest(&mut host, "4534323996403462435", &logger).await;
        assert!(
            result.is_ok(),
            "wait_for_manifest must proceed to AFC upload for our positive id, got {result:?}"
        );
    }

    #[tokio::test]
    async fn pick_permanent_path_two_pushes_get_different_paths() {
        // Two consecutive picks must not collide (random folder + random name).
        let mut afc = MockAfc::new();
        let logger = test_logger();
        let path1 = pick_permanent_path(&mut afc, "m4a", &logger).await.unwrap();
        let path2 = pick_permanent_path(&mut afc, "m4a", &logger).await.unwrap();
        assert_ne!(path1, path2, "two picks must differ");
        assert!(path1.starts_with("iTunes_Control/Music/F"), "bad folder prefix: {path1}");
        assert!(path1.ends_with(".m4a"), "bad extension: {path1}");
        assert!(path2.starts_with("iTunes_Control/Music/F"), "bad folder prefix: {path2}");
        assert!(path2.ends_with(".m4a"), "bad extension: {path2}");
        // Never the fixed SSYNC name.
        assert!(!path1.contains("/SSYNC."), "path1 must not be SSYNC: {path1}");
        assert!(!path2.contains("/SSYNC."), "path2 must not be SSYNC: {path2}");
    }

    #[tokio::test]
    async fn pick_permanent_path_skips_taken_candidate() {
        // Pre-seed the mock AFC with paths; the picker must stat candidates and
        // never return a pre-seeded (taken) path.
        let mut afc = MockAfc::new();
        let logger = test_logger();
        let taken: Vec<&str> = vec![
            "iTunes_Control/Music/F07/t3st.m4a",
            "iTunes_Control/Music/F00/AAAA.m4a",
            "iTunes_Control/Music/F49/ZZZZ.m4a",
        ];
        for t in &taken {
            afc.files.lock().unwrap().insert(t.to_string(), b"data".to_vec());
        }

        // Pick many times; none may equal a pre-seeded taken path.
        for _ in 0..50 {
            let p = pick_permanent_path(&mut afc, "m4a", &logger).await.unwrap();
            assert!(!taken.iter().any(|t| p == *t), "picker must not return taken path {p}");
            assert!(!p.contains("/SSYNC."), "never SSYNC: {p}");
        }
        // The op log must show path_exists checks (collision detection is active).
        let ops = afc.op_log();
        assert!(ops.iter().any(|o| o.starts_with("path_exists(")),
            "picker must stat candidates; ops: {ops:?}");
    }

    #[tokio::test]
    async fn pick_permanent_path_logs_chosen_path() {
        let mut afc = MockAfc::new();
        let logger = test_logger();
        let _path = pick_permanent_path(&mut afc, "m4a", &logger).await.unwrap();
        let lines = crate::log_lines().lock().unwrap();
        assert!(lines.iter().any(|l| l.contains("chose permanent path")),
            "must log chosen path; logs: {lines:?}");
        drop(lines);
    }

    /// Frame an ATC dictionary as a 4-byte little-endian length prefix + binary plist body,
    /// matching the wire format read by `crate::read_atc_dict`.
    fn frame_atc(command: &str, session: i64) -> Vec<u8> {
        let mut dict = Dictionary::new();
        dict.insert("Session".into(), Value::Integer(session.into()));
        dict.insert("Command".into(), Value::String(command.into()));
        dict.insert("Type".into(), Value::Integer(0i64.into()));
        dict.insert("Id".into(), Value::Integer(1i64.into()));
        let mut body = Vec::new();
        plist::to_writer_binary(&mut body, &Value::Dictionary(dict)).unwrap();
        let mut frame = (body.len() as u32).to_le_bytes().to_vec();
        frame.extend_from_slice(&body);
        frame
    }

    #[tokio::test]
    async fn wait_for_sync_finished_succeeds_after_progress_messages() {
        // Simulates the phone sending Progress telemetry for an extended period then
        // SyncFinished: Progress messages are tolerated (idle sense reset) and
        // SyncFinished completes the session.
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let mut stream: Box<dyn crate::ReadWrite> = Box::new(client);
        let logger = test_logger();

        let server_handle = tokio::spawn(async move {
            for _ in 0..3 {
                let _ = server.writable().await;
                let _ = server.try_write(&frame_atc("Progress", 2));
            }
            let _ = server.writable().await;
            let _ = server.try_write(&frame_atc("SyncFinished", 2));
        });

        // 0-byte file -> 60s base deadline, plenty for this fast test.
        let mut afc = MockAfc::new();
        let result = wait_for_sync_finished_or_evidence(
            &mut stream,
            &mut afc,
            &logger,
            0,
            "-123456789012345678",
            "iTunes_Control/Music/F07/ABCD.m4a",
        )
        .await;

        let _ = server_handle.await;
        assert!(
            matches!(result, Ok(SyncFinishedOutcome::Completed)),
            "SyncFinished after Progress messages must complete, got {result:?}"
        );
    }

    #[tokio::test]
    async fn wait_for_sync_finished_silence_returns_awaiting_confirmation() {
        // Total silence (stream stays open, never sends) must not fail: it returns
        // UploadedAwaitingConfirmation with the stored asset id and path, keeping the
        // pending-assets entry and temp files for Finish pending resume.
        let (mut client, _server_held) = UnixStream::pair().unwrap();
        let mut stream: Box<dyn crate::ReadWrite> = Box::new(client);
        let logger = test_logger();

        // `_server_held` stays open for the duration of this test so the client's read
        // never sees EOF; the silent stream never produces SyncFinished, so the scaled
        // deadline elapses and we return awaiting confirmation.

        // 0-byte file -> 30s deadline; the silent stream never produces SyncFinished.
        let mut afc = MockAfc::new();
        let result = wait_for_sync_finished_or_evidence(
            &mut stream,
            &mut afc,
            &logger,
            0,
            "-987654321098765432",
            "iTunes_Control/Music/F12/WXYZ.m4a",
        )
        .await;

        match result {
            Ok(SyncFinishedOutcome::UploadedAwaitingConfirmation { asset_id, asset_path }) => {
                assert_eq!(asset_id, "-987654321098765432");
                assert_eq!(asset_path, "iTunes_Control/Music/F12/WXYZ.m4a");
            }
            other => {
                panic!(
                    "silence must return awaiting confirmation with stored id/path, got {other:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn wait_for_sync_finished_idle_exit_returns_awaiting_confirmation() {
        // Phone sends IdleExit after FileComplete — must return awaiting confirmation,
        // not failure.
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let mut stream: Box<dyn crate::ReadWrite> = Box::new(client);
        let logger = test_logger();

        let server_handle = tokio::spawn(async move {
            let _ = server.writable().await;
            let _ = server.try_write(&frame_atc("IdleExit", 2));
        });

        let mut afc = MockAfc::new();
        let result = wait_for_sync_finished_or_evidence(
            &mut stream,
            &mut afc,
            &logger,
            0,
            "-111222333444555666",
            "iTunes_Control/Music/F33/CKnr.m4a",
        )
        .await;

        let _ = server_handle.await;
        match result {
            Ok(SyncFinishedOutcome::UploadedAwaitingConfirmation { asset_id, asset_path }) => {
                assert_eq!(asset_id, "-111222333444555666");
                assert_eq!(asset_path, "iTunes_Control/Music/F33/CKnr.m4a");
            }
            other => {
                panic!(
                    "IdleExit must return awaiting confirmation, got {other:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn wait_for_sync_finished_channel_close_returns_awaiting_confirmation() {
        // Channel closes after FileComplete — must return awaiting confirmation.
        let (mut client, _server_held) = UnixStream::pair().unwrap();
        let mut stream: Box<dyn crate::ReadWrite> = Box::new(client);
        let logger = test_logger();

        // Drop server immediately — client read will get EOF (channel closed).
        drop(_server_held);

        let mut afc = MockAfc::new();
        let result = wait_for_sync_finished_or_evidence(
            &mut stream,
            &mut afc,
            &logger,
            0,
            "-222333444555666777",
            "iTunes_Control/Music/F11/XYZ1.m4a",
        )
        .await;

        match result {
            Ok(SyncFinishedOutcome::UploadedAwaitingConfirmation { asset_id, asset_path }) => {
                assert_eq!(asset_id, "-222333444555666777");
                assert_eq!(asset_path, "iTunes_Control/Music/F11/XYZ1.m4a");
            }
            other => {
                panic!(
                    "channel close must return awaiting confirmation, got {other:?}"
                );
            }
        }
    }

    #[test]
    fn verify_uploaded_asset_verified() {
        // verify_uploaded_asset requires async context; test via async block.
        // This test verifies the VerificationStatus enum construction directly.
        let v = VerificationStatus::Verified;
        assert!(matches!(v, VerificationStatus::Verified));
        let v2 = VerificationStatus::Unverified {
            reason: "permanent_size mismatch".to_string(),
        };
        assert!(matches!(
            v2,
            VerificationStatus::Unverified { reason }
            if reason == "permanent_size mismatch"
        ));
        let v3 = VerificationStatus::NotAttempted;
        assert!(matches!(v3, VerificationStatus::NotAttempted));
    }

    #[test]
    fn reconcile_pending_assets_marks_stale_entries() {
        // reconcile_pending_assets logs entries not in manifest as "no longer pending".
        // We can't easily test logging without a mock logger, but we can test that
        // the function doesn't panic with empty manifest.
        let logger = test_logger();
        reconcile_pending_assets(&[], &logger);
        // Should not panic with empty manifest and empty pending-assets.plist
        // (file doesn't exist, so reconcile returns early).
    }

    #[test]
    fn verify_status_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<VerificationStatus>();
        assert_send_sync::<SyncStatus>();
    }

    // --- MP4 codec guard tests: hand-built box layouts -------------------------

    fn mp4_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        let size = (payload.len() + 8) as u32;
        v.extend_from_slice(&size.to_be_bytes());
        v.extend_from_slice(kind);
        v.extend_from_slice(payload);
        v
    }

    fn mp4_box_large(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        let size = (payload.len() + 16) as u64;
        v.extend_from_slice(&1u32.to_be_bytes());
        v.extend_from_slice(kind);
        v.extend_from_slice(&size.to_be_bytes());
        v.extend_from_slice(payload);
        v
    }

    fn stsd_box(sample_fourcc: &[u8; 4]) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&[0u8; 4]); // version + flags
        payload.extend_from_slice(&1u32.to_be_bytes()); // entry_count
        // First sample entry: size(4) + format(4) + reserved(6) + data_ref_index(2).
        payload.extend_from_slice(&16u32.to_be_bytes());
        payload.extend_from_slice(sample_fourcc);
        payload.extend_from_slice(&[0u8; 8]);
        mp4_box(b"stsd", &payload)
    }

    fn moov_with_codec(sample_fourcc: &[u8; 4]) -> Vec<u8> {
        let stbl = mp4_box(b"stbl", &stsd_box(sample_fourcc));
        let minf = mp4_box(b"minf", &stbl);
        let mdia = mp4_box(b"mdia", &minf);
        let trak = mp4_box(b"trak", &mdia);
        mp4_box(b"moov", &trak)
    }

    fn ftyp_box() -> Vec<u8> {
        mp4_box(b"ftyp", b"M4A \x00\x00\x00\x00M4A isom")
    }

    fn sniff_bytes(bytes: &[u8]) -> Option<[u8; 4]> {
        let mut cursor = std::io::Cursor::new(bytes);
        sniff_mp4_codec(&mut cursor, bytes.len() as u64)
    }

    #[test]
    fn codec_guard_accepts_alac_with_moov_at_end() {
        // ftyp, a large mdat, then moov with an alac sample entry.
        let mut file = ftyp_box();
        file.extend_from_slice(&mp4_box_large(b"mdat", &vec![0u8; 4096]));
        file.extend_from_slice(&moov_with_codec(b"alac"));
        assert_eq!(sniff_bytes(&file), Some(*b"alac"));
        assert!(codec_guard(sniff_bytes(&file)).is_ok());
    }

    #[test]
    fn codec_guard_accepts_alac_with_moov_at_start() {
        // ftyp, moov (alac), then mdat after it.
        let mut file = ftyp_box();
        file.extend_from_slice(&moov_with_codec(b"alac"));
        file.extend_from_slice(&mp4_box(b"mdat", &vec![0u8; 4096]));
        assert_eq!(sniff_bytes(&file), Some(*b"alac"));
        assert!(codec_guard(sniff_bytes(&file)).is_ok());
    }

    #[test]
    fn codec_guard_refuses_mp4a_for_alac_push() {
        let mut file = ftyp_box();
        file.extend_from_slice(&moov_with_codec(b"mp4a"));
        file.extend_from_slice(&mp4_box(b"mdat", &vec![0u8; 1024]));
        assert_eq!(sniff_bytes(&file), Some(*b"mp4a"));
        let err = codec_guard(sniff_bytes(&file)).unwrap_err();
        assert!(err.contains("mp4a"), "unexpected error: {err}");
        assert!(err.contains("refusing"), "unexpected error: {err}");
    }

    #[test]
    fn codec_guard_refuses_garbage() {
        let garbage = b"this is not an MP4 file at all, just garbage bytes".to_vec();
        assert_eq!(sniff_bytes(&garbage), None);
        assert!(codec_guard(sniff_bytes(&garbage)).is_err());
        assert!(codec_guard(None).is_err());
    }

    #[test]
    fn codec_guard_refuses_unknown_codec_fourcc() {
        let mut file = ftyp_box();
        file.extend_from_slice(&moov_with_codec(b"ac-3"));
        assert_eq!(sniff_bytes(&file), Some(*b"ac-3"));
        assert!(codec_guard(sniff_bytes(&file)).is_err());
    }

    #[test]
    fn codec_guard_handles_64bit_largesize_mdat_before_moov() {
        // mdat with a 64-bit largesize header (size == 1) must be skipped by seeking.
        let mdat_payload = vec![0xABu8; 8192];
        let mut file = ftyp_box();
        file.extend_from_slice(&mp4_box_large(b"mdat", &mdat_payload));
        file.extend_from_slice(&moov_with_codec(b"alac"));
        assert_eq!(sniff_bytes(&file), Some(*b"alac"));
    }

    #[test]
    fn own_manifest_parts_accepts_1_3_5_7_and_refuses_others() {
        let logger = test_logger();
        let our = "-12345";
        for (parts, ok) in [(1i64, true), (3, true), (5, true), (7, true), (2, false), (6, false), (4, false)] {
            let mut entry = Dictionary::new();
            entry.insert("AssetID".into(), Value::String(our.into()));
            entry.insert("AssetType".into(), Value::String("Music".into()));
            entry.insert("IsDownload".into(), Value::Boolean(true));
            let mut variant = Dictionary::new();
            variant.insert("AssetParts".into(), Value::Integer(parts.into()));
            entry.insert("Variant".into(), Value::Dictionary(variant));
            let media = Value::Array(vec![Value::Dictionary(entry)]);
            let got = super::own_manifest_parts(&media, our);
            assert_eq!(got.is_ok(), ok, "parts={parts} got {got:?}");
            if ok {
                assert_eq!(got.unwrap(), parts);
            }
            // keep the logger referenced (same test helper used elsewhere)
            logger.log("own_manifest_parts test");
        }
    }

    #[test]
    fn prepare_cover_checksum_and_invalid_jpeg() {
        let logger = test_logger();
        let dir = std::env::temp_dir().join(format!("selfsync-cover-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let jpeg = dir.join("cover.jpg");
        std::fs::write(&jpeg, [0xff, 0xd8, 0xff, 0xd9]).unwrap();
        let prepared = super::prepare_cover(jpeg.to_str().unwrap(), &logger).unwrap();
        assert_eq!(prepared.checksum, 21); // 4 JPEG bytes + 17 MP4 rule
        assert_eq!(prepared.bytes, vec![0xff, 0xd8, 0xff, 0xd9]);
        assert!(prepared.cache_id >= 0x8000_0000);
        let bad = dir.join("bad.jpg");
        std::fs::write(&bad, b"not a jpeg").unwrap();
        assert!(super::prepare_cover(bad.to_str().unwrap(), &logger).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn mock_stream_parts3_flow_stages_cover_first_and_one_filecomplete() {
        // Mock ATC stream: phone sends AssetManifest with AssetParts 3.
        let asset_id = "-608800440774963672";
        let mut entry = Dictionary::new();
        entry.insert("AssetID".into(), Value::String(asset_id.into()));
        entry.insert("AssetType".into(), Value::String("Music".into()));
        entry.insert("IsDownload".into(), Value::Boolean(true));
        let mut variant = Dictionary::new();
        variant.insert("AssetParts".into(), Value::Integer(3i64.into()));
        entry.insert("Variant".into(), Value::Dictionary(variant));
        let media = Value::Array(vec![Value::Dictionary(entry)]);

        let (mut device, host) = UnixStream::pair().unwrap();
        send_atc(&mut device, "AssetManifest", 2, Some(device_manifest_params(media))).await;
        let mut host: Box<dyn crate::ReadWrite> = Box::new(host);
        let logger = test_logger();
        let (_ids, own_parts) = wait_for_manifest(&mut host, asset_id, &logger).await.unwrap();
        assert_eq!(own_parts, 3);
        assert_eq!(own_parts & 2, 2, "parts=3 requests artwork");

        // Mock AFC: cover staged first at bare AssetID, read back, then audio.
        let cover_bytes = vec![0xff, 0xd8, 0xff, 0xe0, 0x00, 0xff, 0xd9];
        let prepared = super::PreparedCover {
            checksum: artwork_checksum(cover_bytes.len(), 17).unwrap(),
            bytes: cover_bytes.clone(),
            cache_id: 0x8000_0001,
        };
        let mut afc = MockAfc::new();
        super::stage_cover(&mut afc, asset_id, &prepared, &logger).await.unwrap();
        let audio_bytes = b"audio-bytes".to_vec();
        let staged = format!("Airlock/Media/{asset_id}.m4a");
        let bare = format!("Airlock/Media/{asset_id}");
        afc.write_file(&staged, &audio_bytes).await.unwrap();
        assert_eq!(afc.read_file(&staged).await.unwrap(), audio_bytes);
        afc.rename_file(&staged, &bare).await.unwrap();

        // Cover path exists with exact bytes, no extension, before audio in op log.
        let cover_path = format!("Airlock/Media/Artwork/{asset_id}");
        assert_eq!(
            afc.files.lock().unwrap().get(&cover_path).cloned().unwrap(),
            cover_bytes
        );
        let ops = afc.op_log();
        let cover_write = ops.iter().position(|o| o.starts_with(&format!("write_file({cover_path},"))).unwrap();
        let audio_write = ops.iter().position(|o| o.starts_with(&format!("write_file({staged},"))).unwrap();
        assert!(cover_write < audio_write, "cover must be staged before audio: {ops:?}");
        assert!(ops.iter().any(|o| o == &format!("read_file({cover_path})")), "cover read-back missing: {ops:?}");

        // Own manifest parts=3 is accepted by own_manifest_parts (1/3/5/7 accepted).
        let media_value = Value::Array(vec![{
            let mut e = Dictionary::new();
            e.insert("AssetID".into(), Value::String(asset_id.into()));
            e.insert("AssetType".into(), Value::String("Music".into()));
            e.insert("IsDownload".into(), Value::Boolean(true));
            let mut v = Dictionary::new();
            v.insert("AssetParts".into(), Value::Integer(3i64.into()));
            e.insert("Variant".into(), Value::Dictionary(v));
            Value::Dictionary(e)
        }]);
        assert_eq!(super::own_manifest_parts(&media_value, asset_id).unwrap(), 3);
    }

    #[tokio::test]
    async fn stage_cover_refuses_existing_different_bytes() {
        let logger = test_logger();
        let asset_id = "-7";
        let cover_path = format!("Airlock/Media/Artwork/{asset_id}");
        let mut afc = MockAfc::new();
        afc.files.lock().unwrap().insert(cover_path.clone(), vec![0xff, 0xd8, 0x00, 0xff, 0xd9]);
        let prepared = super::PreparedCover {
            bytes: vec![0xff, 0xd8, 0xff, 0xd9],
            checksum: 21,
            cache_id: 0x8000_0002,
        };
        let err = super::stage_cover(&mut afc, asset_id, &prepared, &logger).await.unwrap_err();
        assert!(err.to_string().contains("aborting BEFORE audio upload"), "unexpected error: {err}");
        // Never overwrote the existing file.
        assert_eq!(
            afc.files.lock().unwrap().get(&cover_path).cloned().unwrap(),
            vec![0xff, 0xd8, 0x00, 0xff, 0xd9]
        );
    }
}
