#ifndef HAMN_VMRUN_CAPPED_LOG_H
#define HAMN_VMRUN_CAPPED_LOG_H

#include <stddef.h>
#include <stdint.h>

/*
 * A log file of at most `cap` bytes and the one before it: what a service
 * prints over many wakes, on a disk that it must not fill.
 *
 * New bytes go to the end of path, after what earlier processes left there.
 * When it holds cap bytes and more come, it is renamed to previous, replacing
 * the one before, and a new path is begun. Bytes are cut at the cap, not at a
 * line, so previous followed by path is what was printed, without a gap, as
 * long as every write succeeded.
 *
 * Writing never fails for the caller: what cannot be stored is dropped, the
 * first failure of a row is logged, and the next write tries again, so a full
 * disk costs the bytes of that time only. Neither file ever grows beyond cap.
 *
 * One thread at a time. One process at a time has the same path open.
 */

struct capped_log;

/* path and previous (on the same volume) must stay valid, and log_name, which
 * begins a logged failure. cap is at least 1. The file is created now (mode
 * 0600) and appended to if it is there. Returns NULL with errno when path
 * cannot be opened as this user's own regular file. */
struct capped_log *capped_log_open(const char *path, const char *previous,
                                   uint64_t cap, const char *log_name);

/* Any bytes, NUL included. */
void capped_log_write(struct capped_log *log, const void *bytes,
                      size_t length);

void capped_log_close(struct capped_log *log);

#endif
