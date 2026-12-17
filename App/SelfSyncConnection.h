/* SPDX-License-Identifier: GPL-2.0-or-later */
/*
 * C interface to Rust/selfsync-connection (adapted from AirCard-iOS).
 * Connection test: RPPairing file -> RSD tunnel -> RSD service list ->
 * com.apple.atc.shim.remote -> ATC startup handshake -> heartbeat probe.
 */
#ifndef SELFSYNC_CONNECTION_H
#define SELFSYNC_CONNECTION_H

#include <stddef.h>
#include <stdint.h>

typedef void (*SelfSyncConnectionLogCallback)(const char *msg, void *context);

/* Compile-time build stamp: git commit hash + build time. */
const char *selfsync_build_id(void);

/* Ping: calls the callback exactly once, synchronously, with "rust: ping ok".
   Swift calls this first to verify callback delivery. */
void selfsync_ping(SelfSyncConnectionLogCallback log_cb, void *log_ctx);

/* Runs the full connection test from Swift.
   pairing_bytes: raw RPPairing plist bytes from Documents/SelfSync/rp_pairing_file.plist
   configured_host: optional target IP (NULL for auto-discovery via LocalDevVPN fallbacks)
   extra_hosts_csv: optional comma-separated list of extra IPs (NULL for none)
   out_error: if non-null, receives a newly allocated C string with the raw error
              message on failure; caller must free with selfsync_string_free.
   out_milestone: if non-null, receives a pointer to a static C string naming
                  the last milestone reached; no free needed.
   out_log: if non-null, receives a newly allocated C string containing ALL log
            lines joined by newlines; caller must free with selfsync_string_free.
   Returns 0 on overall success, 1 on any failure.
   All step results are delivered via log_cb. */
int32_t selfsync_run_connection_test(
    const uint8_t *pairing_bytes,
    size_t pairing_len,
    const char *configured_host,
    const char *extra_hosts_csv,
    char **out_error,
    const char **out_milestone,
    char **out_log,
    SelfSyncConnectionLogCallback log_cb,
    void *log_ctx);

/* Runs the Init action: prepares a phone that no computer has synced.
   Same argument/return contract as selfsync_run_connection_test.
   Never sends Reset, never deletes anything, writes only under iTunes_Control. */
int32_t selfsync_run_init(
    const uint8_t *pairing_bytes,
    size_t pairing_len,
    const char *configured_host,
    const char *extra_hosts_csv,
    char **out_error,
    const char **out_milestone,
    char **out_log,
    SelfSyncConnectionLogCallback log_cb,
    void *log_ctx);

/* Runs the Push-one-MP3 action: inserts one MP3 additively.
   file_path: MP3 in the app sandbox (Documents/SelfSync/Imports/...)
   title/artist/album: track metadata read with AVFoundation
   duration_ms: track total_time_ms
   audio_format: codec name string (e.g. "ALAC") validated by Swift AVFoundation
   file_extension: file extension (e.g. "m4a") validated by Swift AVFoundation
   Same out_error/out_milestone/out_log contract. Never sends Reset, never deletes. */
int32_t selfsync_run_push(
    const uint8_t *pairing_bytes,
    size_t pairing_len,
    const char *configured_host,
    const char *extra_hosts_csv,
    const char *file_path,
    const char *title,
    const char *artist,
    const char *album,
    int64_t duration_ms,
    const char *audio_format,
    const char *file_extension,
    char **out_error,
    const char **out_milestone,
    char **out_log,
    SelfSyncConnectionLogCallback log_cb,
    void *log_ctx);

/* Runs the Diagnose action: read-only inspection of the phone's Music library state.
   Lists iTunes_Control/iTunes and iTunes_Control/Sync/Media over AFC with names and sizes,
   parses iTunesPrefs/iTunesPrefs.plist for LibraryID/persistentUserID (docs/10 §5.1-5.2),
   logs our Documents/SelfSync/library-identity.plist contents, opens heartbeat first,
   opens ATC, handshakes to ReadyForSync, logs the Media anchor, and stops.
   Same out_error/out_milestone/out_log contract. No FinishedSyncingMetadata. No writes. */
int32_t selfsync_run_diagnose(
    const uint8_t *pairing_bytes,
    size_t pairing_len,
    const char *configured_host,
    const char *extra_hosts_csv,
    char **out_error,
    const char **out_milestone,
    char **out_log,
    SelfSyncConnectionLogCallback log_cb,
    void *log_ctx);

/* Runs the Push-one-MP3 action from Swift (v2).
   Same arguments as selfsync_run_push plus an extra out_result_json out-param.
   On success the JSON contains:
     {"track_pid":..., "album_pid":..., "artist_pid":..., "asset_id":"...",
      "anchor_before":"...", "anchor_after":"...", "status":"complete"}
   On failure: {"status":"failed", ...}. Caller must free with selfsync_string_free.
   Additive-only: selfsync_run_push is unchanged. */
int32_t selfsync_run_push_v2(
    const uint8_t *pairing_bytes,
    size_t pairing_len,
    const char *configured_host,
    const char *extra_hosts_csv,
    const char *file_path,
    const char *title,
    const char *artist,
    const char *album,
    int64_t duration_ms,
    const char *audio_format,
    const char *file_extension,
    char **out_error,
    const char **out_milestone,
    char **out_log,
    char **out_result_json,
    SelfSyncConnectionLogCallback log_cb,
    void *log_ctx);

/* Additive v3: same as selfsync_run_push_v2 plus an optional processed JPEG
   cover path (max 1000 px, q0.85) in the app sandbox. NULL / "" means no cover. */
int32_t selfsync_run_push_v3(
    const uint8_t *pairing_bytes,
    size_t pairing_len,
    const char *configured_host,
    const char *extra_hosts_csv,
    const char *file_path,
    const char *title,
    const char *artist,
    const char *album,
    int64_t duration_ms,
    const char *audio_format,
    const char *file_extension,
    const char *cover_path,
    char **out_error,
    const char **out_milestone,
    char **out_log,
    char **out_result_json,
    SelfSyncConnectionLogCallback log_cb,
    void *log_ctx);

/* Runs the Finish Pending action: resumes pending assets from
   Documents/SelfSync/pending-assets.plist. Heartbeat + ATC handshake,
   rebuilds the same operation, FinishedSyncingMetadata, AFC upload +
   FileComplete for pending assets, SyncFinished, re-handshake.
   Same out_error/out_milestone/out_log contract. Never sends Reset, never deletes. */
int32_t selfsync_run_finish_pending(
    const uint8_t *pairing_bytes,
    size_t pairing_len,
    const char *configured_host,
    const char *extra_hosts_csv,
    char **out_error,
    const char **out_milestone,
    char **out_log,
    SelfSyncConnectionLogCallback log_cb,
    void *log_ctx);

/* Runs the Library Snapshot action: copies MediaLibrary.sqlitedb, -wal, -shm from
   iTunes_Control/iTunes/ via AFC into Documents/SelfSync/snapshots/<timestamp>/.
   Same out_error/out_milestone/out_log contract. Read-only — never writes to the phone. */
int32_t selfsync_run_library_snapshot(
    const uint8_t *pairing_bytes,
    size_t pairing_len,
    const char *configured_host,
    const char *extra_hosts_csv,
    char **out_error,
    const char **out_milestone,
    char **out_log,
    SelfSyncConnectionLogCallback log_cb,
    void *log_ctx);

/* Free a C string allocated by selfsync_run_connection_test (out_error). */
void selfsync_string_free(char *s);

#endif /* SELFSYNC_CONNECTION_H */
