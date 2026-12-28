#include "init/relay.h"

#include <errno.h>
#include <poll.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

#define READS_PER_STEP 16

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

/* ---- to the local side ---- */

void relay_init(struct relay *relay, int local, int host)
{
    *relay = (struct relay){ .local = local, .host = host };
}

static void drop_input(struct relay *relay)
{
    frame_delivered(&relay->reader, relay->input_length);
    free(relay->input);
    relay->input = NULL;
    relay->input_length = 0;
}

static void drop_output(struct relay *relay)
{
    free(relay->output);
    relay->output = NULL;
    relay->output_length = 0;
}

void relay_free(struct relay *relay)
{
    drop_input(relay);
    drop_output(relay);
}

void relay_local_gone(struct relay *relay)
{
    relay->local_deaf = 1;
    drop_input(relay);
}

/* EPIPE follows an end of its output that was proper. Any other error is an
 * abort, and only this write is told: reading will end as if in order. */
static void local_write_failed(struct relay *relay)
{
    if (errno != EPIPE)
        relay->local_reset = 1;
    relay_local_gone(relay);
}

static int keep_input(struct relay *relay, const char *bytes, size_t length)
{
    if (!relay->input) {
        relay->input = malloc(FRAME_WINDOW_IN);
        relay->input_offset = 0;
        if (!relay->input)
            return -1;
    }
    /* The window leaves room for whatever the reader lets through. */
    size_t at = (relay->input_offset + relay->input_length) % FRAME_WINDOW_IN;
    size_t part = FRAME_WINDOW_IN - at < length ? FRAME_WINDOW_IN - at : length;
    memcpy(relay->input + at, bytes, part);
    memcpy(relay->input, bytes + part, length - part);
    relay->input_length += length;
    return 0;
}

static int take_data(struct relay *relay, const char *bytes, size_t length)
{
    if (!relay->input && !relay->local_deaf) {
        ssize_t n = write_some(relay->local, bytes, length);
        if (n < 0) {
            local_write_failed(relay);
        } else {
            frame_delivered(&relay->reader, (size_t)n);
            bytes += n;
            length -= (size_t)n;
        }
    }
    if (length == 0)
        return 0;
    if (!relay->local_deaf)
        return keep_input(relay, bytes, length);
    frame_delivered(&relay->reader, length);
    return 0;
}

int relay_feed(struct relay *relay, const char *bytes, size_t length)
{
    const char *data;
    size_t size;
    for (;;) {
        switch (frame_read(&relay->reader, &relay->writer, &bytes, &length,
                           &data, &size)) {
        case FRAME_NONE:
            return 0;
        case FRAME_DATA:
            if (take_data(relay, data, size) != 0)
                return -1;
            break;
        case FRAME_END:
            break;
        case FRAME_RESET:
        case FRAME_ERROR:
            return -1;
        }
    }
}

static int read_host(struct relay *relay, char *scratch)
{
    for (int i = 0; i < READS_PER_STEP && !relay->host_over; i++) {
        ssize_t n = read(relay->host, scratch, RELAY_SCRATCH);
        if (n < 0 && errno == EINTR)
            continue;
        if (n < 0 && would_block())
            return 0;
        if (n > 0) {
            if (relay_feed(relay, scratch, (size_t)n) != 0)
                return -1;
            continue;
        }
        relay->host_over = 1;
        /* Once all is said, closing is its answer, with or without END. */
        if (!relay->reader.ended && !relay->all_said)
            return -1;
    }
    return 0;
}

static int write_local(struct relay *relay)
{
    while (relay->input_length > 0) {
        size_t part = FRAME_WINDOW_IN - relay->input_offset;
        if (part > relay->input_length)
            part = relay->input_length;
        ssize_t n = write_some(relay->local, relay->input + relay->input_offset,
                               part);
        if (n < 0) {
            local_write_failed(relay);
            break;
        }
        frame_delivered(&relay->reader, (size_t)n);
        relay->input_offset =
            (relay->input_offset + (size_t)n) % FRAME_WINDOW_IN;
        relay->input_length -= (size_t)n;
        if ((size_t)n < part)
            return 0;
    }
    drop_input(relay);
    if (!relay->reader.ended || relay->local_shut || relay->local_deaf)
        return 0;
    relay->local_shut = 1;
    /* ENOTCONN: the peer closed completely; there is nobody to tell. */
    return shutdown(relay->local, SHUT_WR) == 0 || errno == ENOTCONN ? 0 : -1;
}

/* ---- to the host ---- */

static int send_frame(struct relay *relay, const void *frame, size_t length)
{
    ssize_t n = write_some(relay->host, frame, length);
    if (n < 0) {
        relay->host_deaf = 1;
        return 0;
    }
    if ((size_t)n == length)
        return 0;
    relay->output_length = length - (size_t)n;
    relay->output_offset = 0;
    relay->output = malloc(relay->output_length);
    if (!relay->output)
        return -1;
    memcpy(relay->output, (const char *)frame + n, relay->output_length);
    return 0;
}

static int write_host(struct relay *relay, char *scratch)
{
    unsigned char small[FRAME_CREDIT_SIZE];
    int reads = 0;
    while (!relay->host_deaf && !relay->host_over && !relay->all_said) {
        if (relay->output) {
            ssize_t n = write_some(relay->host,
                                   relay->output + relay->output_offset,
                                   relay->output_length);
            if (n < 0) {
                relay->host_deaf = 1;
                break;
            }
            relay->output_offset += (size_t)n;
            relay->output_length -= (size_t)n;
            if (relay->output_length > 0)
                return 0;
            drop_output(relay);
        }
        size_t length = frame_credit(&relay->reader, small);
        relay->last_out = relay->last_sent;
        if (length > 0) {
            if (send_frame(relay, small, length) != 0)
                return -1;
        } else if (relay->last_sent) {
            /* CREDIT may follow while the host still sends and is heard. */
            if (!relay->local_reset && !relay->local_deaf &&
                !relay->reader.ended)
                return 0;
            (void)shutdown(relay->host, SHUT_WR); /* it may be gone */
            relay->all_said = 1;
        } else if (relay->local_ended) {
            if (relay->local_reset)
                frame_reset(small);
            else
                frame_end(small);
            relay->last_sent = 1;
            if (send_frame(relay, small, FRAME_HEADER) != 0)
                return -1;
        } else {
            size_t room = frame_room(&relay->writer);
            if (room == 0 || reads++ == READS_PER_STEP)
                return 0;
            ssize_t n = read(relay->local, scratch + FRAME_HEADER, room);
            if (n < 0 && errno == EINTR)
                continue;
            if (n < 0 && would_block())
                return 0;
            if (n <= 0) {
                relay->local_ended = 1;
                relay->local_reset |= n < 0;
                continue;
            }
            frame_data(&relay->writer, (size_t)n, (unsigned char *)scratch);
            if (send_frame(relay, scratch, FRAME_HEADER + (size_t)n) != 0)
                return -1;
        }
    }
    if (relay->host_deaf || relay->host_over)
        drop_output(relay);
    return 0;
}

enum relay_state relay_step(struct relay *relay, char *scratch)
{
    if (read_host(relay, scratch) != 0 || write_local(relay) != 0 ||
        write_host(relay, scratch) != 0)
        return RELAY_FAILED;
    if (!relay->host_over || relay->input)
        return RELAY_OPEN;
    return relay->last_out ? RELAY_FINISHED : RELAY_FAILED;
}

short relay_events(const struct relay *relay, enum relay_side side)
{
    short events = 0;
    if (side == RELAY_HOST) {
        if (!relay->host_over)
            events |= POLLIN;
        if (relay->output)
            events |= POLLOUT;
    } else {
        if (relay->input)
            events |= POLLOUT;
        if (!relay->local_ended && !relay->host_over && !relay->host_deaf &&
            !relay->output && frame_room(&relay->writer) > 0)
            events |= POLLIN;
    }
    return events;
}

/* ---- one plain direction ---- */

void relay_flow_free(struct relay_flow *flow)
{
    free(flow->pending);
    flow->pending = NULL;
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
