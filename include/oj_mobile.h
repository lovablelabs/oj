/* SPDX-License-Identifier: MIT
 * Copyright (c) 2026 Raphael Amorim
 *
 * oj's dev server as a static library: the C ABI an app links. See
 * crates/oj_mobile/src/lib.rs for what each call does and docs/mobile.md for
 * how an app uses them. Strings in are UTF-8, NUL terminated. Strings out are
 * the caller's to free with oj_mobile_free. A negative return is an error;
 * oj_mobile_last_error names it.
 */
#ifndef OJ_MOBILE_H
#define OJ_MOBILE_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* The library's version, a static string. */
const char *oj_mobile_version(void);

/* Starts the dev server on `root`; the port it listens on, or -1. `port` 0
 * takes the config's port, then 5199, moving up while busy. `options_json`
 * is NULL or a JSON object: host, mode, lazy, sourceTags. One server runs at
 * a time. Blocks until the server answers requests. */
int32_t oj_mobile_start(const char *root, uint16_t port, const char *options_json);

/* Stops the server, if one runs; 0 once it is gone. */
int32_t oj_mobile_stop(void);

/* The server's status as a JSON object: state (stopped, starting, running,
 * restarting, failed), port, root, generation, version, error, restartReason. */
char *oj_mobile_status(void);

/* Tells the running server of files the app changed itself:
 * {"created":[...],"modified":[...],"removed":[...]}, paths absolute or
 * relative to the root. 0 once queued. */
int32_t oj_mobile_files_changed(const char *changes_json);

/* Unpacks a tar archive, gzip-compressed or plain, under `dest` (created
 * when missing); entries that would land outside it are left out. The number
 * of entries written, or -1. */
int32_t oj_mobile_unpack(const char *archive, const char *dest);

/* The last error's message, or NULL. */
char *oj_mobile_last_error(void);

/* Frees a string this library returned. */
void oj_mobile_free(char *s);

#ifdef __cplusplus
}
#endif

#endif /* OJ_MOBILE_H */
