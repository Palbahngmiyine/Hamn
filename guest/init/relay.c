#include "init/relay.h"

#include <errno.h>
#include <poll.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

#define READS_PER_STEP 16

void relay_init(struct relay *relay, int side0, int side1)
{
    *relay = (struct relay){ .flow = { { .from = side0, .to = side1 },
                                       { .from = side1, .to = side0 } } };
}

void relay_flow_free(struct relay_flow *flow)
{
    free(flow->pending);
    flow->pending = NULL;
}

void relay_free(struct relay *relay)
{
    relay_flow_free(&relay->flow[0]);
    relay_flow_free(&relay->flow[1]);
}

static int hold(struct relay_flow *flow, const char *bytes, size_t length)
{
    char *copy = malloc(length);
    if (!copy)
        return -1;
    memcpy(copy, bytes, length);
    flow->pending = copy;
    flow->offset = 0;
    flow->length = length;
    return 0;
}

int relay_preload(struct relay *relay, int side, const char *bytes,
                  size_t length)
{
    return length ? hold(&relay->flow[side], bytes, length) : 0;
}

static int would_block(void)
{
    return errno == EAGAIN || errno == EWOULDBLOCK;
}

/* Writes until done or full. Returns the bytes written, or -1 on an error. */
static ssize_t write_some(int fd, const char *bytes, size_t length)
{
    size_t done = 0;
    while (done < length) {
        ssize_t n = write(fd, bytes + done, length - done);
        if (n < 0 && errno == EINTR)
            continue;
        if (n < 0 && would_block())
            break;
        if (n <= 0)
            return -1;
        done += (size_t)n;
    }
    return (ssize_t)done;
}

enum relay_state relay_flow_step(struct relay_flow *flow, char *scratch,
                                 int *progress)
{
    if (flow->pending) {
        ssize_t n = write_some(flow->to, flow->pending + flow->offset,
                               flow->length - flow->offset);
        if (n < 0)
            return RELAY_FAILED;
        if (n > 0 && progress)
            *progress = 1;
        flow->offset += (size_t)n;
        if (flow->offset < flow->length)
            return RELAY_OPEN;
        relay_flow_free(flow);
    }
    for (int i = 0; i < READS_PER_STEP && !flow->ended; i++) {
        ssize_t n = read(flow->from, scratch, RELAY_CHUNK);
        if (n < 0 && errno == EINTR)
            continue;
        if (n < 0 && would_block())
            return RELAY_OPEN;
        if (n < 0)
            return RELAY_FAILED;
        if (progress)
            *progress = 1;
        if (n == 0) {
            flow->ended = 1;
            break;
        }
        ssize_t written = write_some(flow->to, scratch, (size_t)n);
        if (written < 0)
            return RELAY_FAILED;
        if (written < n)
            return hold(flow, scratch + written, (size_t)(n - written)) == 0
                       ? RELAY_OPEN : RELAY_FAILED;
    }
    return flow->ended ? RELAY_FINISHED : RELAY_OPEN;
}

enum relay_state relay_step(struct relay *relay, char *scratch, int *progress)
{
    int finished = 0;
    for (int i = 0; i < 2; i++) {
        struct relay_flow *flow = &relay->flow[i];
        if (flow->closed) {
            finished++;
            continue;
        }
        enum relay_state state = relay_flow_step(flow, scratch, progress);
        if (state == RELAY_FAILED)
            return RELAY_FAILED;
        if (state != RELAY_FINISHED)
            continue;
        /* ENOTCONN: the peer closed completely; there is nobody to tell. */
        if (shutdown(flow->to, SHUT_WR) != 0 && errno != ENOTCONN)
            return RELAY_FAILED;
        flow->closed = 1;
        finished++;
    }
    return finished == 2 ? RELAY_FINISHED : RELAY_OPEN;
}

short relay_events(const struct relay *relay, int side)
{
    const struct relay_flow *in = &relay->flow[side];
    const struct relay_flow *out = &relay->flow[!side];
    short events = 0;
    if (!in->ended && !in->pending)
        events |= POLLIN;
    if (out->pending)
        events |= POLLOUT;
    return events;
}
