//! Plist builders for ATC operation files.
//!
//! Builds the serialised operation-plist dictionaries that the phone imports after
//! `FinishedSyncingMetadata`. Fields follow rustunes docs/02 §8–§10. All PIDs are signed
//! 64-bit plist integers; callers must keep the bit pattern (about half of all PIDs are
//! negative — docs/02 §9.1).
//!
//! These builders produce *dictionaries*, not serialised bytes. The caller serialises
//! exactly once (binary plist, format 200) and signs those exact bytes — the bytes must
//! not be re-serialised between signing and staging (docs/02 §11.4).

use plist::{Dictionary, Value};

/// `update_db_info`: echoes the phone's existing database and primary-container PIDs.
/// Required first operation in every Media operation file (docs/02 §8.4; notes item 7).
pub fn update_db_info(db_pid: i64, primary_container_pid: i64) -> Dictionary {
    let mut db_info = Dictionary::new();
    db_info.insert("primary_container_pid".into(), Value::Integer(primary_container_pid.into()));

    let mut op = Dictionary::new();
    op.insert("operation".into(), Value::String("update_db_info".into()));
    op.insert("pid".into(), Value::Integer(db_pid.into()));
    op.insert("db_info".into(), Value::Dictionary(db_info));
    op
}

/// `insert_track` for one new track. Only the fields the phone needs are included;
/// optional fields are omitted when they have no value (docs/02 §9.3 field notes).
pub fn insert_track(
    pid: i64,
    title: &str,
    artist: &str,
    album: &str,
    album_pid: i64,
    artist_pid: i64,
    track_number: i64,
    track_count: i64,
    disc_number: i64,
    total_time_ms: i64,
    duration_samples: i64,
    sample_rate: f64,
    bit_rate: i64,
    audio_format: i64,
) -> Dictionary {
    let mut item = Dictionary::new();
    item.insert("title".into(), Value::String(title.to_string()));
    item.insert("artist".into(), Value::String(artist.to_string()));
    item.insert("album".into(), Value::String(album.to_string()));
    item.insert("album_pid".into(), Value::Integer(album_pid.into()));
    item.insert("artist_pid".into(), Value::Integer(artist_pid.into()));
    item.insert("track_number".into(), Value::Integer(track_number.into()));
    item.insert("track_count".into(), Value::Integer(track_count.into()));
    item.insert("disc_number".into(), Value::Integer(disc_number.into()));
    item.insert("total_time_ms".into(), Value::Integer(total_time_ms.into()));
    item.insert("is_song".into(), Value::Boolean(true));
    item.insert("remember_bookmark".into(), Value::Boolean(false));

    // avformat_info (docs/02 §9.3). MP3: audio_format 301; gapless group emitted together.
    let mut av = Dictionary::new();
    av.insert("audio_format".into(), Value::Integer(audio_format.into()));
    av.insert("sample_rate".into(), Value::Real(sample_rate));
    av.insert("bit_rate".into(), Value::Integer(bit_rate.into()));
    av.insert("duration".into(), Value::Integer(duration_samples.into()));
    av.insert("gapless_encoding_delay".into(), Value::Integer(0i64.into()));
    av.insert("gapless_encoding_drain".into(), Value::Integer(0i64.into()));
    av.insert("gapless_heuristic_info".into(), Value::Integer(1i64.into()));
    av.insert("gapless_last_frame_resynch".into(), Value::Integer(0i64.into()));
    av.insert("analysis_inhibit_flags".into(), Value::Integer(2i64.into()));
    item.insert("avformat_info".into(), Value::Dictionary(av));

    // item_stats: all zero / false, present as a dictionary (docs/02 §9.3).
    let mut stats = Dictionary::new();
    stats.insert("has_been_played".into(), Value::Boolean(false));
    stats.insert("play_count_user".into(), Value::Integer(0i64.into()));
    stats.insert("skip_count_user".into(), Value::Integer(0i64.into()));
    stats.insert("play_count_recent".into(), Value::Integer(0i64.into()));
    stats.insert("skip_count_recent".into(), Value::Integer(0i64.into()));
    item.insert("item_stats".into(), Value::Dictionary(stats));

    // location: kind only at insertion time (docs/02 §9.3 table).
    let mut location = Dictionary::new();
    location.insert("kind".into(), Value::String("MPEG audio file".into()));
    item.insert("location".into(), Value::Dictionary(location));

    let mut op = Dictionary::new();
    op.insert("operation".into(), Value::String("insert_track".into()));
    op.insert("pid".into(), Value::Integer(pid.into()));
    op.insert("item".into(), Value::Dictionary(item));
    op
}

/// Artwork checksum per docs/02 §9.3 / docs/04 §10.1: picture count (1) plus the
/// summed picture container size. For an MP4 `covr` `data` atom the container is
/// 16 bytes, so one JPEG gives `jpeg_len + 17`; for ID3 APIC the payload alone
/// gives `jpeg_len + 1`.
pub fn artwork_checksum(jpeg_len: usize, header: u32) -> Result<u32, String> {
    let len = u32::try_from(jpeg_len).map_err(|_| "artwork image too large".to_string())?;
    len.checked_add(header)
        .ok_or_else(|| "artwork checksum overflow".to_string())
}

/// `insert_track` with the two artwork fields (docs/02 §9.3, docs/04 §10.1):
/// `artwork_checksum` is always emitted (0 when no cover), `artwork_cache_id`
/// only when a cover is declared.
pub fn insert_track_with_artwork(
    pid: i64,
    title: &str,
    artist: &str,
    album: &str,
    album_pid: i64,
    artist_pid: i64,
    track_number: i64,
    track_count: i64,
    disc_number: i64,
    total_time_ms: i64,
    duration_samples: i64,
    sample_rate: f64,
    bit_rate: i64,
    audio_format: i64,
    artwork_cache_id: Option<u32>,
    artwork_checksum: u32,
) -> Dictionary {
    let mut op = insert_track(
        pid, title, artist, album, album_pid, artist_pid,
        track_number, track_count, disc_number, total_time_ms,
        duration_samples, sample_rate, bit_rate, audio_format,
    );
    if let Some(item) = op.get_mut("item").and_then(|v| v.as_dictionary_mut()) {
        item.insert("artwork_checksum".into(), Value::Integer(i64::from(artwork_checksum).into()));
        if let Some(cache_id) = artwork_cache_id {
            item.insert("artwork_cache_id".into(), Value::Integer(i64::from(cache_id).into()));
        }
    }
    op
}

/// `insert_playlist`: hidden, empty library playlist (docs/10 §11.1; docs/10 §8.2 capture).
pub fn insert_playlist(
    pid: i64,
    name: &str,
    date_created: &str,
    date_modified: &str,
) -> Dictionary {
    let mut container = Dictionary::new();
    container.insert("is_hidden".into(), Value::Boolean(true));
    container.insert("name".into(), Value::String(name.to_string()));
    container.insert("date_created".into(), Value::String(date_created.to_string()));
    container.insert("date_modified".into(), Value::String(date_modified.to_string()));

    let mut container_ui = Dictionary::new();
    container_ui.insert("is_reversed".into(), Value::Boolean(false));
    container_ui.insert("album_field_order".into(), Value::Integer(0i64.into()));
    container_ui.insert("shuffle_items".into(), Value::Boolean(false));
    container_ui.insert("play_order".into(), Value::Integer(1i64.into()));
    container_ui.insert("repeat_mode".into(), Value::Integer(0i64.into()));
    container_ui.insert("has_been_shuffled".into(), Value::Boolean(false));

    let mut op = Dictionary::new();
    op.insert("operation".into(), Value::String("insert_playlist".into()));
    op.insert("pid".into(), Value::Integer(pid.into()));
    op.insert("container".into(), Value::Dictionary(container));
    op.insert("container_ui".into(), Value::Dictionary(container_ui));
    op.insert("item_to_container".into(), Value::Array(Vec::new()));
    op
}

/// Top-level operation file wrapper: revision (next Media anchor) + operations.
pub fn operation_file(revision: i64, operations: Vec<Dictionary>) -> Dictionary {
    let mut dict = Dictionary::new();
    dict.insert("revision".into(), Value::Integer(revision.into()));
    dict.insert("operations".into(), Value::Array(operations.into_iter().map(Value::Dictionary).collect()));
    // `timestamp` is optional for our purposes; the phone reads only `operations`
    // (docs/02 §8.2: "The phone never reads revision or timestamp"). Keep revision anyway
    // as documentation of the intended next anchor.
    dict
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_db_info_has_required_keys() {
        let op = update_db_info(-3456789012345678901, 1729);
        assert_eq!(op.get("operation").and_then(|v| v.as_string()), Some("update_db_info"));
        assert_eq!(op.get("pid").and_then(|v| v.as_signed_integer()), Some(-3456789012345678901));
        let db_info = op.get("db_info").and_then(|v| v.as_dictionary()).unwrap();
        assert_eq!(db_info.get("primary_container_pid").and_then(|v| v.as_signed_integer()), Some(1729));
        // Exactly these three keys.
        assert_eq!(op.len(), 3);
    }

    #[test]
    fn insert_track_has_required_fields() {
        let op = insert_track(
            -8123456789012345678, "Title", "Artist", "Album",
            100, 200, 1, 1, 1, 1541,
            67968, 44100.0, 128000, 301,
        );
        assert_eq!(op.get("operation").and_then(|v| v.as_string()), Some("insert_track"));
        assert_eq!(op.get("pid").and_then(|v| v.as_signed_integer()), Some(-8123456789012345678));
        let item = op.get("item").and_then(|v| v.as_dictionary()).unwrap();
        assert_eq!(item.get("title").and_then(|v| v.as_string()), Some("Title"));
        assert_eq!(item.get("artist").and_then(|v| v.as_string()), Some("Artist"));
        assert_eq!(item.get("album").and_then(|v| v.as_string()), Some("Album"));
        assert_eq!(item.get("album_pid").and_then(|v| v.as_signed_integer()), Some(100));
        assert_eq!(item.get("artist_pid").and_then(|v| v.as_signed_integer()), Some(200));
        assert_eq!(item.get("total_time_ms").and_then(|v| v.as_signed_integer()), Some(1541));
        assert_eq!(item.get("is_song").and_then(|v| v.as_boolean()), Some(true));
        let av = item.get("avformat_info").and_then(|v| v.as_dictionary()).unwrap();
        assert_eq!(av.get("audio_format").and_then(|v| v.as_signed_integer()), Some(301));
        assert_eq!(av.get("sample_rate").and_then(|v| v.as_real()), Some(44100.0));
        assert_eq!(av.get("duration").and_then(|v| v.as_signed_integer()), Some(67968));
        let loc = item.get("location").and_then(|v| v.as_dictionary()).unwrap();
        assert_eq!(loc.get("kind").and_then(|v| v.as_string()), Some("MPEG audio file"));
        assert!(item.get("item_stats").is_some());
    }

    #[test]
    fn artwork_checksum_matches_rustunes_fixtures() {
        // rustunes media/artwork.rs: 4-byte JPEG cover in one MP4 data atom -> 21.
        assert_eq!(artwork_checksum(4, 17), Ok(21));
        // docs/02 §9.3 / docs/04 §10.1: 187,306-byte JPEG -> 187,323 (MP4 +17).
        assert_eq!(artwork_checksum(187_306, 17), Ok(187_323));
        // ID3 APIC single picture: length + 1 (docs/04 §10.1: 54,360 -> 54,361).
        assert_eq!(artwork_checksum(54_360, 1), Ok(54_361));
        assert!(artwork_checksum(usize::MAX, 17).is_err());
    }

    #[test]
    fn insert_track_with_artwork_emits_both_fields() {
        let op = insert_track_with_artwork(
            -1, "T", "A", "Al", 2, 3, 1, 1, 1, 1000, 44100, 44100.0, 1411, 601,
            Some(2_147_483_648), 187_323,
        );
        let item = op.get("item").and_then(|v| v.as_dictionary()).unwrap();
        assert_eq!(item.get("artwork_checksum").and_then(|v| v.as_unsigned_integer()), Some(187_323));
        assert_eq!(item.get("artwork_cache_id").and_then(|v| v.as_unsigned_integer()), Some(2_147_483_648));
    }

    #[test]
    fn insert_track_with_artwork_zero_checksum_omits_cache_id() {
        let op = insert_track_with_artwork(
            -1, "T", "A", "Al", 2, 3, 1, 1, 1, 1000, 44100, 44100.0, 1411, 601,
            None, 0,
        );
        let item = op.get("item").and_then(|v| v.as_dictionary()).unwrap();
        assert_eq!(item.get("artwork_checksum").and_then(|v| v.as_unsigned_integer()), Some(0));
        assert!(item.get("artwork_cache_id").is_none());
    }

    #[test]
    fn operation_file_wraps_revision_and_operations() {
        let op = update_db_info(1, 2);
        let file = operation_file(5, vec![op]);
        assert_eq!(file.get("revision").and_then(|v| v.as_signed_integer()), Some(5));
        let ops = file.get("operations").and_then(|v| v.as_array()).unwrap();
        assert_eq!(ops.len(), 1);
    }

    #[test]
    fn negative_pids_preserve_bit_pattern() {
        let op = update_db_info(i64::MIN, i64::MAX);
        assert_eq!(op.get("pid").and_then(|v| v.as_signed_integer()), Some(i64::MIN));
        let db_info = op.get("db_info").and_then(|v| v.as_dictionary()).unwrap();
        assert_eq!(db_info.get("primary_container_pid").and_then(|v| v.as_signed_integer()), Some(i64::MAX));
    }
}
