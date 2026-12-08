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

/* Runs the full connection test from Swift.
   pairing_bytes: raw RPPairing plist bytes from Documents/SelfSync/rp_pairing_file.plist
   configured_host: optional target IP (NULL for auto-discovery via LocalDevVPN fallbacks)
   extra_hosts_csv: optional comma-separated list of extra IPs (NULL for none)
   Returns 0 on overall success, 1 on any failure.
   All step results are delivered via log_cb. */
int32_t selfsync_run_connection_test(
    const uint8_t *pairing_bytes,
    size_t pairing_len,
    const char *configured_host,
    const char *extra_hosts_csv,
    SelfSyncConnectionLogCallback log_cb,
    void *log_ctx);

#endif /* SELFSYNC_CONNECTION_H */
