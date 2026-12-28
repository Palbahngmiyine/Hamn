#include "vmrun/pipe_relay.h"

#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include <dispatch/dispatch.h>

#include "core/log.h"

/* Reads per wakeup before the relay yields its queue. */
#define READS_PER_EVENT 64

struct pipe_relay {
    dispatch_source_t source;
    int read_fd;
    const char *log_name;
    struct pipe_relay_sink sink;
};

static void relay_read(void *context)
{
    struct pipe_relay *relay = context;
    unsigned char buffer[4096];
    for (int reads = 0; reads < READS_PER_EVENT; reads++) {
        ssize_t n = read(relay->read_fd, buffer, sizeof(buffer));
        if (n > 0) {
            relay->sink.bytes(relay->sink.context, buffer, (size_t)n);
            continue;
        }
        if (n < 0 && errno == EINTR)
            continue;
        if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK))
            return;
        if (n < 0)
            logerr("%s: cannot read the guest console: %s", relay->log_name,
                   strerror(errno));
        dispatch_source_cancel(relay->source);
        return;
    }
}

static void relay_cancel(void *context)
{
    struct pipe_relay *relay = context;
    close(relay->read_fd);
    relay->sink.ended(relay->sink.context);
    dispatch_release(relay->source);
    free(relay);
}

int pipe_relay_start(int read_fd, const char *log_name,
                     const struct pipe_relay_sink *sink)
{
    assert(log_name && sink->bytes && sink->ended);
    struct pipe_relay *relay = NULL;
    int flags = read_fd >= 0 ? fcntl(read_fd, F_GETFL) : -1;
    if (flags < 0 || fcntl(read_fd, F_SETFL, flags | O_NONBLOCK) != 0 ||
        !(relay = calloc(1, sizeof(*relay))))
        goto fail;

    dispatch_queue_t queue =
        dispatch_queue_create("dev.hamn.console", DISPATCH_QUEUE_SERIAL);
    if (!queue)
        goto fail;
    relay->source = dispatch_source_create(DISPATCH_SOURCE_TYPE_READ,
                                           (uintptr_t)read_fd, 0, queue);
    /* The source keeps its target queue alive. */
    dispatch_release(queue);
    if (!relay->source)
        goto fail;
    relay->read_fd = read_fd;
    relay->log_name = log_name;
    relay->sink = *sink;
    dispatch_set_context(relay->source, relay);
    dispatch_source_set_event_handler_f(relay->source, relay_read);
    dispatch_source_set_cancel_handler_f(relay->source, relay_cancel);
    dispatch_resume(relay->source);
    return 0;

fail:
    free(relay);
    if (read_fd >= 0)
        close(read_fd);
    return -1;
}
