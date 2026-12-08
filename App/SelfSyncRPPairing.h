/* SPDX-License-Identifier: GPL-2.0-or-later */
/*
 * C interface to Rust/rppairing-ios (adapted from Husk).
 * Keep in step with Rust/rppairing-ios/src/lib.rs.
 */
#ifndef SELFSYNC_RPPAIRING_H
#define SELFSYNC_RPPAIRING_H

#include <stddef.h>
#include <stdint.h>

typedef struct SelfSyncRPPairing SelfSyncRPPairing;
typedef void (*SelfSyncRPPairingPinCallback)(const char *pin, void *context);

/* New host identity and a listener on all IPv4 interfaces. NULL on failure,
   with *error set (free with selfsync_rppairing_string_free). */
SelfSyncRPPairing *selfsync_rppairing_new(const char *name, char **error);
uint16_t selfsync_rppairing_port(const SelfSyncRPPairing *session);
/* The Bonjour instance name to publish; owned by the session. */
const char *selfsync_rppairing_service_name(const SelfSyncRPPairing *session);
size_t selfsync_rppairing_txt_count(const SelfSyncRPPairing *session);
const char *selfsync_rppairing_txt_key(const SelfSyncRPPairing *session, size_t index);
const char *selfsync_rppairing_txt_value(const SelfSyncRPPairing *session, size_t index);

/* Blocks until paired (0), failed (1, *error set) or cancelled (2). On success
   *out_plist and *out_len hold the RPPairing plist
   (selfsync_rppairing_bytes_free) and *out_device_name the device's name
   (selfsync_rppairing_string_free). */
int32_t selfsync_rppairing_accept(const SelfSyncRPPairing *session,
                                  SelfSyncRPPairingPinCallback pin_callback, void *pin_context,
                                  uint8_t **out_plist, size_t *out_len,
                                  char **out_device_name, char **error);

/* Ends a running or future accept with 2. Safe from any thread. */
void selfsync_rppairing_cancel(const SelfSyncRPPairing *session);
/* Only after accept has returned (or was never called). */
void selfsync_rppairing_free(SelfSyncRPPairing *session);
void selfsync_rppairing_bytes_free(uint8_t *bytes, size_t len);
void selfsync_rppairing_string_free(char *string);

#endif /* SELFSYNC_RPPAIRING_H */
