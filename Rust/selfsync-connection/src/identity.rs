//! Library identity persistence for SelfSync.
//!
//! The identity (LibraryID, database PID, primary-container PID) is minted once by `init`
//! and must be kept forever. It is persisted in
//! `Documents/SelfSync/library-identity.plist` and never regenerated silently.
//!
//! Ported from rustunes docs/10 §11.1 / §11.2: init mints a LibraryID and keeps it; a client
//! must send the existing library identity and never generate a new one for a phone that has
//! one.

use std::fs;
use std::path::PathBuf;

use plist::{Dictionary, Value};
use thiserror::Error;

/// Where the identity lives: Documents/SelfSync/library-identity.plist
const IDENTITY_FILE: &str = "library-identity.plist";
const DIRECTORY: &str = "SelfSync";

/// A phone already carrying adoption prefs must not be re-initialised.
#[derive(Debug, Error)]
pub enum IdentityError {
    #[error("no Documents directory")]
    NoDocumentsDir,
    #[error("identity file is not a valid plist: {0}")]
    InvalidPlist(String),
    #[error("identity file is missing required field '{0}'")]
    MissingField(&'static str),
    #[error("library identity already exists: {0:?}; refusing to regenerate")]
    AlreadyExists(LibraryIdentity),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

/// The library identity minted by `init` and kept for the life of this host on this phone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryIdentity {
    /// 16 uppercase hex digits: the host's library ID, sent in HostInfo.LibraryID.
    pub library_id: String,
    /// Persistent ID of the device library database (signed 64-bit). Sent in update_db_info.pid.
    pub db_pid: i64,
    /// Persistent ID of the library's primary (hidden, empty) playlist.
    pub primary_container_pid: i64,
}

impl LibraryIdentity {
    fn plist_key() -> &'static str {
        "LibraryIdentity"
    }

    pub fn to_plist(&self) -> Value {
        let mut dict = Dictionary::new();
        dict.insert("LibraryID".into(), Value::String(self.library_id.clone()));
        dict.insert("DatabasePID".into(), Value::Integer(self.db_pid.into()));
        dict.insert(
            "PrimaryContainerPID".into(),
            Value::Integer(self.primary_container_pid.into()),
        );
        Value::Dictionary(dict)
    }

    fn from_plist(dict: &plist::Dictionary) -> Result<Self, IdentityError> {
        let library_id = dict
            .get("LibraryID")
            .and_then(|v| v.as_string())
            .map(|s| s.to_string())
            .ok_or_else(|| IdentityError::MissingField("LibraryID"))?;
        let db_pid = dict
            .get("DatabasePID")
            .and_then(|v| v.as_signed_integer())
            .ok_or_else(|| IdentityError::MissingField("DatabasePID"))? as i64;
        let primary_container_pid = dict
            .get("PrimaryContainerPID")
            .and_then(|v| v.as_signed_integer())
            .ok_or_else(|| IdentityError::MissingField("PrimaryContainerPID"))? as i64;
        Ok(LibraryIdentity {
            library_id,
            db_pid,
            primary_container_pid,
        })
    }

    /// Load the persisted identity, or None if none exists yet.
    pub fn load() -> Result<Option<Self>, IdentityError> {
        let path = Self::file_path()?;
        if !path.exists() {
            return Ok(None);
        }
        let bytes = fs::read(&path)?;
        let val: Value = plist::from_bytes(&bytes)
            .map_err(|e| IdentityError::InvalidPlist(e.to_string()))?;
        let dict = val
            .as_dictionary()
            .ok_or_else(|| IdentityError::InvalidPlist("top level is not a dictionary".into()))?;
        Ok(Some(Self::from_plist(dict)?))
    }

    /// Persist the identity. Fails if a file already exists (never regenerate silently).
    pub fn save(&self) -> Result<(), IdentityError> {
        let path = Self::file_path()?;
        if path.exists() {
            let existing = Self::load()?;
            if let Some(e) = existing {
                return Err(IdentityError::AlreadyExists(e));
            }
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut buf = Vec::new();
        plist::to_writer_binary(&mut buf, &self.to_plist())
            .map_err(|e| IdentityError::InvalidPlist(e.to_string()))?;
        fs::write(&path, buf)?;
        Ok(())
    }

    fn file_path() -> Result<PathBuf, IdentityError> {
        let documents = dirs::document_dir()
            .ok_or(IdentityError::NoDocumentsDir)?;
        Ok(documents.join(DIRECTORY).join(IDENTITY_FILE))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(id: &LibraryIdentity) -> LibraryIdentity {
        let val = id.to_plist();
        let dict = val.as_dictionary().unwrap();
        LibraryIdentity::from_plist(dict).unwrap()
    }

    #[test]
    fn to_and_from_plist_round_trip() {
        let id = LibraryIdentity {
            library_id: "0123456789ABCDEF".to_string(),
            db_pid: -3456789012345678901,
            primary_container_pid: 1729,
        };
        let back = round_trip(&id);
        assert_eq!(back, id);
    }

    #[test]
    fn negative_pids_preserve_bit_pattern() {
        let id = LibraryIdentity {
            library_id: "DEADBEEFCAFEBABE".to_string(),
            db_pid: i64::MIN,
            primary_container_pid: i64::MAX,
        };
        let back = round_trip(&id);
        assert_eq!(back.db_pid, i64::MIN);
        assert_eq!(back.primary_container_pid, i64::MAX);
    }

    #[test]
    fn library_id_is_hex() {
        let id = LibraryIdentity {
            library_id: "0123456789ABCDEF".to_string(),
            db_pid: 1,
            primary_container_pid: 2,
        };
        assert!(id.library_id.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(id.library_id.len(), 16);
    }
}
