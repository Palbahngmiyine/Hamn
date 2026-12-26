#include "vmrun/console.h"

#include <assert.h>
#include <errno.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include "core/log.h"
#include "vmrun/pipe_relay.h"

static const char START_BANNER[] = "Kernel panic - not syncing";
static const char END_BANNER[] = "---[ end Kernel panic - not syncing";

#define START_LENGTH (sizeof(START_BANNER) - 1)
#define END_LENGTH (sizeof(END_BANNER) - 1)

void console_scan_init(struct console_scan *scan)
{
    assert(scan);
    memset(scan, 0, sizeof(*scan));
}

/* Longest proper prefix of pattern[0, n) that is also its suffix. */
static size_t border(const char *pattern, size_t n)
{
    for (size_t k = n - 1; k > 0; k--) {
        if (memcmp(pattern, pattern + n - k, k) == 0)
            return k;
    }
    return 0;
}

/* Matched length of pattern after byte c, given matched bytes before it. */
static size_t step(const char *pattern, size_t matched, unsigned char c)
{
    while (matched > 0 && (unsigned char)pattern[matched] != c)
        matched = border(pattern, matched);
    if ((unsigned char)pattern[matched] == c)
        matched++;
    return matched;
}

enum console_panic_stage console_scan_feed(struct console_scan *scan,
                                           const void *bytes, size_t length)
{
    assert(scan);
    assert(bytes || length == 0);
    assert(scan->start_matched < START_LENGTH);
    assert(scan->end_matched < END_LENGTH);
    assert(scan->reason_length < CONSOLE_PANIC_REASON_CAP);
    const unsigned char *p = bytes;
    for (size_t i = 0; i < length && scan->stage != CONSOLE_PANIC_ENDED; i++) {
        if (scan->stage == CONSOLE_QUIET) {
            scan->start_matched = step(START_BANNER, scan->start_matched, p[i]);
            if (scan->start_matched == START_LENGTH) {
                scan->start_matched = 0;
                scan->stage = CONSOLE_PANIC_STARTED;
                scan->reason_open = 1;
            }
        } else {
            if (scan->reason_open) {
                if (p[i] == '\n' || p[i] == '\r') {
                    scan->reason_open = 0;
                } else if (scan->reason_length < CONSOLE_PANIC_REASON_CAP - 1) {
                    scan->reason[scan->reason_length++] =
                        p[i] >= 0x20 && p[i] < 0x7f ? (char)p[i] : '?';
                    scan->reason[scan->reason_length] = '\0';
                }
            }
            scan->end_matched = step(END_BANNER, scan->end_matched, p[i]);
            if (scan->end_matched == END_LENGTH) {
                scan->end_matched = 0;
                scan->stage = CONSOLE_PANIC_ENDED;
            }
        }
    }
    return scan->stage;
}

const char *console_scan_reason(const struct console_scan *scan)
{
    assert(scan);
    /* The kernel prints "Kernel panic - not syncing: <reason>". */
    const char *reason = scan->reason;
    if (*reason == ':')
        reason++;
    while (*reason == ' ')
        reason++;
    return reason;
}

struct console_relay {
    int log_fd;
    const char *log_name;
    int log_failed;
    struct console_filter filter;
    struct console_scan scan;
    console_panic_fn on_panic;
    console_closed_fn on_closed;
    void *context;
};

static void relay_write_log(void *context, const void *from, size_t length)
{
    struct console_relay *relay = context;
    const unsigned char *bytes = from;
    while (length > 0) {
        ssize_t written = write(relay->log_fd, bytes, length);
        if (written > 0) {
            bytes += written;
            length -= (size_t)written;
            continue;
        }
        if (written < 0 && errno == EINTR)
            continue;
        if (!relay->log_failed) {
            logerr("%s: cannot write the serial log: %s; the guest "
                   "console is still watched", relay->log_name,
                   written < 0 ? strerror(errno) : "no progress");
            relay->log_failed = 1;
        }
        return;
    }
}

static void relay_bytes(void *context, const void *bytes, size_t length)
{
    struct console_relay *relay = context;
    if (relay->filter.next)
        relay->filter.next(relay->filter.self, bytes, length, relay_write_log,
                           relay);
    else
        relay_write_log(relay, bytes, length);
    enum console_panic_stage before = relay->scan.stage;
    enum console_panic_stage after =
        console_scan_feed(&relay->scan, bytes, length);
    const char *reason = console_scan_reason(&relay->scan);
    if (before < CONSOLE_PANIC_STARTED && after >= CONSOLE_PANIC_STARTED)
        relay->on_panic(CONSOLE_PANIC_STARTED, reason, relay->context);
    if (before < CONSOLE_PANIC_ENDED && after == CONSOLE_PANIC_ENDED)
        relay->on_panic(CONSOLE_PANIC_ENDED, reason, relay->context);
}

static void relay_ended(void *context)
{
    struct console_relay *relay = context;
    if (relay->filter.next) {
        relay->filter.end(relay->filter.self, relay_write_log, relay);
        relay->filter.free(relay->filter.self);
    }
    close(relay->log_fd);
    if (relay->on_closed)
        relay->on_closed(relay->context);
    free(relay);
}

int console_relay_start(int read_fd, int log_fd, const char *log_name,
                        const struct console_filter *filter,
                        console_panic_fn on_panic,
                        console_closed_fn on_closed, void *context)
{
    assert(on_panic);
    struct console_relay *relay =
        log_fd >= 0 ? calloc(1, sizeof(*relay)) : NULL;
    if (!relay) {
        if (read_fd >= 0)
            close(read_fd);
        if (log_fd >= 0)
            close(log_fd);
        if (filter && filter->next)
            filter->free(filter->self);
        return -1;
    }
    relay->log_fd = log_fd;
    relay->log_name = log_name;
    if (filter)
        relay->filter = *filter;
    relay->on_panic = on_panic;
    relay->on_closed = on_closed;
    relay->context = context;
    console_scan_init(&relay->scan);
    if (pipe_relay_start(read_fd, log_name,
                         &(struct pipe_relay_sink){
                             .bytes = relay_bytes, .ended = relay_ended,
                             .context = relay }) != 0) {
        close(log_fd);
        if (relay->filter.next)
            relay->filter.free(relay->filter.self);
        free(relay);
        return -1;
    }
    return 0;
}
