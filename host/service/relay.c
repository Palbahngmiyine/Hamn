#include "service/relay.h"

#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/event.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

#include "service/frame.h"

#define EVENTS_PER_TURN 64

/* How often a connection that is to be reset looks whether it can be. */
#define RESET_CHECK_MS 5

struct connection;

/* How a side ended, as far as it tells: one that promised to end its output
 * before it closes, or one that sends frames. */
enum peer_end {
    END_UNSEEN,
    END_PROPER,
    END_CUT, /* it closed without ending its output, or sent RESET */
};

enum { FILTER_OFF, FILTER_ON, FILTER_EDGE };

struct peer {
    struct connection *connection;
    int fd;        /* -1: closed, or a failure answer, which has no server */
    int reading;   /* its read filter in the kqueue. FILTER_EDGE: nothing is
                    * read, but an abort must still be noticed */
    int writing;
    int no_output; /* it was shut down both ways before we got it */
    int promised;
    enum peer_end end;
    uint64_t check_at; /* 0: none. When to try again to reset it */
};

/* The direction from peer[i] to peer[1 - i]. */
struct flow {
    /* What the destination has not taken yet, a ring of held_size bytes that
     * is allocated only while it is not empty. From a framed side it takes the
     * whole window. From any other it holds what one read left over, and
     * nothing is read meanwhile. */
    uint8_t *held;
    size_t held_size;
    size_t held_offset;
    size_t held_length;
    size_t overhead; /* bytes of a frame to write before its content */
    int end_sent;    /* the END frame, to a framed side */
    uint64_t bytes;
    int ended;     /* the source sends no more */
    int dropping;  /* the destination reads no more: input is thrown away */
    int finished;  /* the destination was told the end, or cannot be told */
};

struct connection {
    struct connection *next;
    struct connection *previous;
    struct peer peer[2]; /* client, server */
    struct flow flow[2];
    uint64_t sequence;   /* 0 for a failure answer */
    int framed;          /* index of the peer that uses frames, or -1 */
    struct service_frames frames;

    char answer[320];    /* waits for the first byte of the request */
    uint64_t deadline;   /* 0: none. Set while input is only drained, and
                          * once the connection is to finish */
    uint64_t drain_left;
    int finishing;       /* service_relay_finish_all was called */
    int resetting;       /* nothing is forwarded any more; it is closed once
                          * a reset can arrive */

    struct service_relay_meter *meter;
    service_relay_end_fn ended;
    void *context;
    struct service_relay_end end;
    int dead;            /* closed; freed when the turn is over */
};

struct service_relay {
    dispatch_queue_t queue;
    struct service_relay_limits limits;
    int kqueue_fd;
    pthread_t thread;

    pthread_mutex_t lock; /* guards the fields up to stopping */
    struct connection *incoming;
    struct connection *incoming_last;
    uint64_t opened;
    uint64_t cancel_through;
    uint64_t finish_through;
    unsigned answers;
    int stopping;

    /* The thread's own. */
    struct connection *live;
    struct connection *dead;
    unsigned timed;       /* timers set in live connections */
    uint8_t buffer[SERVICE_FRAME_HEADER + SERVICE_RELAY_CHUNK];
};

_Static_assert(SERVICE_RELAY_CHUNK <= SERVICE_FRAME_DATA_MAX,
               "what one read brings fits into one frame");

/* For the timers. It stands still while the Mac sleeps, like the clients that
 * have to read meanwhile. */
static uint64_t awake_ms(void)
{
    return clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / 1000000;
}

int service_relay_slot_take(struct service_relay_meter *meter)
{
    unsigned used = atomic_load(&meter->used);
    do {
        if (used >= meter->limit)
            return -1;
    } while (!atomic_compare_exchange_weak(&meter->used, &used, used + 1));
    return 0;
}

void service_relay_slot_give(struct service_relay_meter *meter)
{
    atomic_fetch_sub(&meter->used, 1);
}

/* ---- One connection, on the relay's thread ---- */

static void timer_set(struct service_relay *relay, uint64_t *timer,
                      uint64_t at)
{
    if (!*timer)
        relay->timed++;
    *timer = at;
}

static void timer_clear(struct service_relay *relay, uint64_t *timer)
{
    if (*timer)
        relay->timed--;
    *timer = 0;
}

static uint64_t next_timer(const struct connection *c)
{
    const uint64_t timers[] = {c->deadline, c->peer[0].check_at,
                               c->peer[1].check_at};
    uint64_t next = UINT64_MAX;
    for (int i = 0; i < 3; i++)
        if (timers[i] && timers[i] < next)
            next = timers[i];
    return next;
}

static void live_add(struct service_relay *relay, struct connection *c)
{
    c->previous = NULL;
    c->next = relay->live;
    if (c->next)
        c->next->previous = c;
    relay->live = c;
}

static void peer_close(struct service_relay *relay, struct peer *peer)
{
    timer_clear(relay, &peer->check_at);
    if (peer->fd < 0)
        return;
    close(peer->fd); /* also removes its filters */
    peer->fd = -1;
    peer->reading = peer->writing = FILTER_OFF;
}

static void flow_forget(struct flow *flow)
{
    free(flow->held);
    flow->held = NULL;
    flow->held_length = 0;
}

/* Closes c. Its memory stays until the turn ends, because events of the same
 * turn may still point to it. */
static void connection_close(struct service_relay *relay, struct connection *c,
                             int error)
{
    if (c->dead)
        return;
    c->dead = 1;
    if (!c->end.error)
        c->end.error = error;
    for (int i = 0; i < 2; i++) {
        peer_close(relay, &c->peer[i]);
        flow_forget(&c->flow[i]);
    }
    timer_clear(relay, &c->deadline);
    if (c->previous)
        c->previous->next = c->next;
    else
        relay->live = c->next;
    if (c->next)
        c->next->previous = c->previous;
    c->next = relay->dead;
    relay->dead = c;
}

static int filter_set(struct service_relay *relay, struct peer *peer,
                      int16_t filter, int *set, int wanted);

/* Whether the kernel still has bytes that it will send. A socket whose peer
 * reset it reports them too, but has no peer any more. */
static int has_unsent(int fd)
{
    int unsent = 0;
    socklen_t size = sizeof(unsent);
    struct sockaddr_storage peer;
    socklen_t peer_size = sizeof(peer);
    return getsockopt(fd, SOL_SOCKET, SO_NWRITE, &unsent, &size) == 0 &&
           unsent > 0 &&
           getpeername(fd, (struct sockaddr *)&peer, &peer_size) == 0;
}

/* Closes the sides that a reset can reach now, and c once both are. */
static void reset_what_can_be(struct service_relay *relay,
                              struct connection *c)
{
    int waiting = 0;
    for (int i = 0; i < 2; i++) {
        struct peer *peer = &c->peer[i];
        if (peer->fd < 0)
            continue;
        if (awake_ms() < c->deadline && has_unsent(peer->fd) &&
            filter_set(relay, peer, EVFILT_READ, &peer->reading,
                       FILTER_OFF) == 0 &&
            filter_set(relay, peer, EVFILT_WRITE, &peer->writing,
                       FILTER_OFF) == 0) {
            timer_set(relay, &peer->check_at, awake_ms() + RESET_CHECK_MS);
            waiting = 1;
            continue;
        }
        peer_close(relay, peer);
    }
    if (!waiting)
        connection_close(relay, c, c->end.error);
}

/* Ends c so that neither side takes it for a complete exchange. Unix sockets
 * know no reset; there the option changes nothing. A TCP reset that is sent
 * while the kernel still has bytes for the peer may get lost, and the peer
 * would wait for ever: seen on macOS 27.2 in up to 11 of 12 tries, and never
 * once those bytes were gone. */
static void connection_reset(struct service_relay *relay, struct connection *c,
                             int error)
{
    struct linger linger = {.l_onoff = 1, .l_linger = 0};
    if (c->dead || c->resetting)
        return;
    c->resetting = 1;
    c->end.error = error;
    /* A framed side is told in a frame, unless one is half written, and
     * closed now: to keep it open unread would hold up its VM. */
    if (c->framed >= 0) {
        struct peer *vm = &c->peer[c->framed];
        uint8_t frame[SERVICE_FRAME_HEADER];
        service_frames_reset(frame);
        if (vm->fd >= 0 && !c->flow[1 - c->framed].held)
            (void)!write(vm->fd, frame, sizeof(frame));
        peer_close(relay, vm);
    }
    for (int i = 0; i < 2; i++) {
        flow_forget(&c->flow[i]);
        if (c->peer[i].fd >= 0)
            setsockopt(c->peer[i].fd, SOL_SOCKET, SO_LINGER, &linger,
                       sizeof(linger));
    }
    timer_set(relay, &c->deadline, awake_ms() + relay->limits.drain_ms);
    reset_what_can_be(relay, c);
}

static int is_over(const struct connection *c)
{
    return c->dead || c->resetting;
}

static void begin_drain(struct service_relay *relay, struct connection *c)
{
    if (c->deadline)
        return;
    timer_set(relay, &c->deadline, awake_ms() + relay->limits.drain_ms);
    c->drain_left = relay->limits.drain_bytes;
}

/* Whether nothing can be read from or written to a Unix socket any more,
 * which macOS tells by refusing this option. True for a peer that closed, and
 * after our own shutdown too. */
static int is_shut_both_ways(int fd)
{
    int one = 1;
    return setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof(one)) != 0 &&
           errno == EINVAL;
}

/* Peer i has sent its last byte, whether or not that was read yet. Tells an
 * end of output from a close: reading ends with 0 after both, and once the
 * peer has closed after a proper end the two can no longer be told apart. */
static void note_end(struct connection *c, int i)
{
    struct peer *peer = &c->peer[i];
    if (!peer->promised || peer->end != END_UNSEEN)
        return;
    /* Our own shutdown would hide the difference. */
    int told = c->flow[1 - i].finished && !c->flow[1 - i].dropping;
    peer->end = !told && is_shut_both_ways(peer->fd) ? END_CUT : END_PROPER;
}

static void note_activity(struct connection *c)
{
    c->end.last_activity_ms =
        clock_gettime_nsec_np(CLOCK_MONOTONIC) / 1000000;
    if (c->meter)
        atomic_store(&c->meter->last_activity_ms, c->end.last_activity_ms);
}

/* The source is a VM that may send as much again. */
static void give_back(struct connection *c, int direction, size_t bytes)
{
    if (direction == c->framed)
        service_frames_passed_on(&c->frames, bytes);
}

/* The destination took bytes, the first of which may belong to a frame. */
static void note_delivered(struct connection *c, int direction, size_t bytes)
{
    struct flow *flow = &c->flow[direction];
    size_t overhead = bytes < flow->overhead ? bytes : flow->overhead;
    flow->overhead -= overhead;
    bytes -= overhead;
    if (bytes == 0)
        return;
    give_back(c, direction, bytes);
    note_activity(c);
    flow->bytes += bytes;
    if (c->meter)
        atomic_fetch_add(direction == 0 ? &c->meter->to_server
                                        : &c->meter->to_client, bytes);
}

/* Writes what the destination takes now. Returns the count, less than length
 * when it takes no more for now, or -1 when it will never take any. */
static ssize_t write_some(struct peer *peer, const uint8_t *data,
                          size_t length)
{
    size_t done = 0;
    if (peer->fd < 0 || peer->no_output) {
        errno = EPIPE;
        return -1;
    }
    while (done < length) {
        ssize_t n = write(peer->fd, data + done, length - done);
        if (n > 0)
            done += (size_t)n;
        else if (n == 0 || errno == EAGAIN)
            break;
        else if (errno != EINTR) {
            /* What macOS says of a Unix socket whose peer closes just now. */
            if (errno == ENOTCONN)
                errno = EPIPE;
            return -1;
        }
    }
    return (ssize_t)done;
}

/* A write failed. A destination that reads no more, or is gone, leaves the
 * other direction alone; after any other error neither side can be told how
 * much was lost. */
static void flow_drop(struct service_relay *relay, struct connection *c,
                      int direction, int error)
{
    struct flow *flow = &c->flow[direction];
    if (error != EPIPE && error != ECONNRESET) {
        connection_reset(relay, c, error);
        return;
    }
    give_back(c, direction, flow->held_length);
    flow_forget(flow);
    flow->dropping = 1;
}

static void flow_lost(struct connection *c, int error)
{
    if (!c->end.error)
        c->end.error = error;
}

static void flow_write(struct service_relay *relay, struct connection *c,
                       int direction)
{
    struct flow *flow = &c->flow[direction];
    while (flow->held_length > 0) {
        size_t part = flow->held_size - flow->held_offset;
        if (part > flow->held_length)
            part = flow->held_length;
        ssize_t n = write_some(&c->peer[1 - direction],
                               flow->held + flow->held_offset, part);
        if (n < 0) {
            int error = errno;
            if (flow->held_length > flow->overhead)
                flow_lost(c, error);
            flow_drop(relay, c, direction, error);
            return;
        }
        note_delivered(c, direction, (size_t)n);
        flow->held_offset = (flow->held_offset + (size_t)n) % flow->held_size;
        flow->held_length -= (size_t)n;
        if ((size_t)n < part)
            return;
    }
    flow_forget(flow);
}

/* Queues data that the destination does not take yet. */
static void flow_hold(struct service_relay *relay, struct connection *c,
                      int direction, const uint8_t *data, size_t length)
{
    struct flow *flow = &c->flow[direction];
    if (!flow->held) {
        /* The window bounds what a VM may have sent and we still hold. */
        flow->held_size = direction == c->framed
                              ? SERVICE_FRAME_WINDOW_FROM_GUEST : length;
        flow->held_offset = 0;
        flow->held = malloc(flow->held_size);
        if (!flow->held) {
            connection_reset(relay, c, ENOMEM);
            return;
        }
    }
    size_t at = (flow->held_offset + flow->held_length) % flow->held_size;
    size_t part = flow->held_size - at < length ? flow->held_size - at
                                                : length;
    memcpy(flow->held + at, data, part);
    memcpy(flow->held, data + part, length - part);
    flow->held_length += length;
}

/* Hands data to the destination and queues what it does not take. The first
 * overhead bytes belong to a frame and not to the stream. */
static void flow_pass(struct service_relay *relay, struct connection *c,
                      int direction, const uint8_t *data, size_t length,
                      size_t overhead)
{
    size_t written = 0;
    if (!c->flow[direction].held) {
        c->flow[direction].overhead = overhead;
        ssize_t n = write_some(&c->peer[1 - direction], data, length);
        if (n < 0) {
            int error = errno;
            if (length > overhead)
                flow_lost(c, error);
            give_back(c, direction, length);
            flow_drop(relay, c, direction, error);
            return;
        }
        note_delivered(c, direction, (size_t)n);
        written = (size_t)n;
    }
    if (written < length)
        flow_hold(relay, c, direction, data + written, length - written);
}

/* Tells a VM that it may send more, unless something is half written. */
static void send_credit(struct service_relay *relay, struct connection *c)
{
    uint8_t frame[SERVICE_FRAME_CREDIT_SIZE];
    if (c->framed < 0 || is_over(c))
        return;
    const struct flow *flow = &c->flow[1 - c->framed];
    if (flow->held || flow->dropping || c->peer[c->framed].fd < 0)
        return;
    size_t length = service_frames_credit(&c->frames, frame);
    if (length > 0)
        flow_pass(relay, c, 1 - c->framed, frame, length, length);
}

/* Passes the end of input on once everything before it is written. */
static void flow_finish(struct service_relay *relay, struct connection *c,
                        int direction)
{
    struct flow *flow = &c->flow[direction];
    struct peer *to = &c->peer[1 - direction];
    if (is_over(c) || !flow->ended || flow->held || flow->finished ||
        c->peer[direction].end == END_CUT)
        return;
    if (!flow->dropping && 1 - direction == c->framed && !flow->end_sent) {
        uint8_t frame[SERVICE_FRAME_HEADER];
        service_frames_end(frame);
        flow->end_sent = 1;
        flow_pass(relay, c, direction, frame, sizeof(frame), sizeof(frame));
        if (is_over(c) || flow->held)
            return;
    }
    flow->finished = 1;
    if (flow->dropping || flow->end_sent || to->fd < 0 || to->no_output)
        return;
    /* ENOTCONN: that side is gone already, and reading from it tells how. */
    if (shutdown(to->fd, SHUT_WR) != 0 && errno != ENOTCONN)
        connection_reset(relay, c, errno);
}

static void send_answer(struct service_relay *relay, struct connection *c)
{
    flow_pass(relay, c, 1, (const uint8_t *)c->answer, strlen(c->answer), 0);
    c->answer[0] = '\0';
    flow_finish(relay, c, 1);
}

/* Reads what the peer has, or as much as a framed destination may be sent. */
static void flow_read(struct service_relay *relay, struct connection *c,
                      int direction)
{
    struct flow *flow = &c->flow[direction];
    uint8_t *data = relay->buffer + SERVICE_FRAME_HEADER;
    int frame = 1 - direction == c->framed && !flow->dropping;
    size_t most = frame ? service_frames_sendable(&c->frames)
                        : SERVICE_RELAY_CHUNK;
    ssize_t n;
    if (most == 0)
        return;
    if (most > SERVICE_RELAY_CHUNK)
        most = SERVICE_RELAY_CHUNK;
    do {
        n = read(c->peer[direction].fd, data, most);
    } while (n < 0 && errno == EINTR);
    if (n < 0) {
        if (errno != EAGAIN)
            connection_reset(relay, c, errno);
        return;
    }
    if (n == 0 && c->answer[0]) {
        connection_close(relay, c, 0); /* it asked for nothing */
        return;
    }
    if (n == 0) {
        /* The reset of this side was delivered to a write before; only its
         * last bytes were still to be read. */
        if (c->flow[1 - direction].dropping && c->end.error == ECONNRESET) {
            connection_reset(relay, c, ECONNRESET);
            return;
        }
        flow->ended = 1;
        note_end(c, direction);
        flow_finish(relay, c, direction);
        return;
    }
    note_activity(c);
    if (c->answer[0])
        send_answer(relay, c);
    if (is_over(c))
        return;
    if (frame) {
        service_frames_data(&c->frames, (size_t)n, relay->buffer);
        flow_pass(relay, c, direction, relay->buffer,
                  SERVICE_FRAME_HEADER + (size_t)n, SERVICE_FRAME_HEADER);
        send_credit(relay, c);
    } else if (!flow->dropping) {
        flow_pass(relay, c, direction, data, (size_t)n, 0);
    } else {
        flow_lost(c, EPIPE);
        if (!c->deadline)
            return;
        if ((uint64_t)n >= c->drain_left)
            connection_close(relay, c, 0);
        else
            c->drain_left -= (uint64_t)n;
    }
}

/* The framed side closed or sent RESET. It takes nothing any more, and
 * without an END before this its stream is cut. */
static void frames_over(struct service_relay *relay, struct connection *c)
{
    struct flow *from = &c->flow[c->framed];
    struct flow *to = &c->flow[1 - c->framed];
    if (!from->ended) {
        from->ended = 1;
        c->peer[c->framed].end = END_CUT;
    }
    if (to->held_length > to->overhead)
        flow_lost(c, EPIPE);
    if (!to->finished)
        flow_drop(relay, c, 1 - c->framed, EPIPE);
    peer_close(relay, &c->peer[c->framed]);
}

/* Reads from the framed side whatever the other side takes. */
static void frames_read(struct service_relay *relay, struct connection *c)
{
    const int direction = c->framed;
    struct flow *flow = &c->flow[direction];
    const uint8_t *at = relay->buffer, *data;
    size_t left, length;
    ssize_t n;
    do {
        n = read(c->peer[direction].fd, relay->buffer, sizeof(relay->buffer));
    } while (n < 0 && errno == EINTR);
    if (n < 0 && errno == EAGAIN)
        return;
    if (n <= 0) {
        frames_over(relay, c);
        return;
    }
    left = (size_t)n;
    while (!is_over(c)) {
        switch (service_frames_next(&c->frames, &at, &left, &data, &length)) {
        case SERVICE_FRAME_NONE:
            send_credit(relay, c);
            return;
        case SERVICE_FRAME_DATA:
            note_activity(c);
            if (!flow->dropping) {
                flow_pass(relay, c, direction, data, length, 0);
                break;
            }
            give_back(c, direction, length);
            flow_lost(c, EPIPE);
            if (!c->deadline)
                break;
            if (length >= c->drain_left)
                connection_close(relay, c, 0);
            else
                c->drain_left -= length;
            break;
        case SERVICE_FRAME_END:
            flow->ended = 1;
            flow_finish(relay, c, direction);
            break;
        case SERVICE_FRAME_RESET:
            frames_over(relay, c);
            return;
        case SERVICE_FRAME_ERROR:
            connection_reset(relay, c, EPROTO);
            return;
        }
    }
}

static int filter_set(struct service_relay *relay, struct peer *peer,
                      int16_t filter, int *set, int wanted)
{
    struct kevent changes[2];
    int count = 0;
    if (*set == wanted)
        return 0;
    /* EV_CLEAR of a filter that exists cannot be changed. */
    if (*set != FILTER_OFF)
        EV_SET(&changes[count++], (uintptr_t)peer->fd, filter, EV_DELETE, 0, 0,
               peer);
    if (wanted != FILTER_OFF)
        EV_SET(&changes[count++], (uintptr_t)peer->fd, filter,
               wanted == FILTER_EDGE ? EV_ADD | EV_CLEAR : EV_ADD, 0, 0, peer);
    *set = FILTER_OFF; /* what is left when adding fails */
    if (kevent(relay->kqueue_fd, changes, count, NULL, 0, NULL) != 0)
        return -1;
    *set = wanted;
    return 0;
}

static int read_filter(const struct connection *c, int i)
{
    const struct flow *flow = &c->flow[i];
    if (i == c->framed)
        return FILTER_ON; /* always, see relay.h */
    if (c->peer[1 - i].end == END_CUT)
        return FILTER_OFF;
    if (!flow->ended &&
        (flow->dropping || (!flow->held &&
                            (1 - i != c->framed ||
                             service_frames_sendable(&c->frames) > 0))))
        return FILTER_ON;
    return FILTER_EDGE;
}

/* Decides what c waits for next, or that it is over. */
static void connection_settle(struct service_relay *relay,
                              struct connection *c)
{
    if (is_over(c))
        return;
    for (int i = 0; i < 2; i++)
        if (c->peer[i].end == END_CUT && c->flow[i].ended &&
            !c->flow[i].held && !c->flow[i].finished) {
            connection_reset(relay, c, ECONNRESET);
            return;
        }
    if ((c->flow[0].finished && c->flow[1].finished) ||
        (c->flow[0].dropping && c->flow[1].dropping)) {
        connection_close(relay, c, 0);
        return;
    }
    /* Both directions of the frames are over. The VM need not wait for a
     * client that still reads, and learns that everything arrived. */
    if (c->framed >= 0 && c->flow[c->framed].ended &&
        c->flow[1 - c->framed].finished) {
        flow_forget(&c->flow[1 - c->framed]);
        peer_close(relay, &c->peer[c->framed]);
    }
    /* One side has got everything it will get, and nobody wants what it
     * still sends. */
    for (int i = 0; i < 2; i++)
        if (c->flow[i].dropping && c->flow[1 - i].finished)
            begin_drain(relay, c);
    for (int i = 0; i < 2; i++) {
        struct peer *peer = &c->peer[i];
        if (peer->fd < 0)
            continue;
        if (filter_set(relay, peer, EVFILT_READ, &peer->reading,
                       read_filter(c, i)) != 0 ||
            filter_set(relay, peer, EVFILT_WRITE, &peer->writing,
                       c->flow[1 - i].held ? FILTER_ON : FILTER_OFF) != 0) {
            connection_reset(relay, c, errno);
            return;
        }
    }
}

static void connection_start(struct service_relay *relay, struct connection *c)
{
    live_add(relay, c);
    if (c->sequence == 0) {
        c->flow[0].dropping = 1;
        c->flow[1].ended = 1;
        begin_drain(relay, c);
        if (c->answer[0] == '{')
            send_answer(relay, c);
    }
    connection_settle(relay, c);
}

static void deliver_end(void *argument)
{
    struct connection *c = argument;
    c->ended(c->context, &c->end);
    free(c);
}

/* Reports and frees what was closed in this turn. */
static void reap(struct service_relay *relay)
{
    struct connection *next;
    for (struct connection *c = relay->dead; c; c = next) {
        next = c->next;
        if (c->sequence == 0) {
            pthread_mutex_lock(&relay->lock);
            relay->answers--;
            pthread_mutex_unlock(&relay->lock);
            free(c);
            continue;
        }
        c->end.to_server = c->flow[0].bytes;
        c->end.to_client = c->flow[1].bytes;
        service_relay_slot_give(c->meter);
        dispatch_async_f(relay->queue, c, deliver_end);
    }
    relay->dead = NULL;
}

/* Peer i ended while nothing is read from it, which may stay so for as long as
 * the other side takes nothing. An abort does not wait for that: what is still
 * unread is given up. error is the socket's, or 0 if a write took it before. */
static void note_abort(struct service_relay *relay, struct connection *c,
                       int i, int error)
{
    struct flow *flow = &c->flow[i];
    if (!error && (c->peer[i].end == END_CUT ||
                   (c->flow[1 - i].dropping && c->end.error == ECONNRESET)))
        error = ECONNRESET;
    if (!error)
        return; /* its end of input, which is read in its turn */
    if (!flow->held) {
        connection_reset(relay, c, error);
        return;
    }
    /* What was read still arrives; then connection_settle resets c. */
    flow->ended = 1;
    c->peer[i].end = END_CUT;
}

static void handle_event(struct service_relay *relay,
                         const struct kevent *event)
{
    struct peer *peer = event->udata;
    if (!peer || is_over(peer->connection))
        return; /* the wake-up, or ended earlier in this turn */
    struct connection *c = peer->connection;
    int index = (int)(peer - c->peer);
    if (event->filter == EVFILT_READ && (event->flags & EV_EOF))
        note_end(c, index);
    if (event->filter == EVFILT_READ && (event->flags & EV_EOF) &&
        peer->reading == FILTER_EDGE) {
        note_abort(relay, c, index, (int)event->fflags);
    } else if (event->filter == EVFILT_READ && peer->reading == FILTER_ON) {
        if (index == c->framed)
            frames_read(relay, c);
        else
            flow_read(relay, c, index);
    } else if (event->filter == EVFILT_WRITE && peer->writing) {
        flow_write(relay, c, 1 - index);
        send_credit(relay, c);
        flow_finish(relay, c, 1 - index);
    }
    connection_settle(relay, c);
}

static void connection_finish(struct service_relay *relay,
                              struct connection *c)
{
    if (is_over(c))
        return;
    c->finishing = 1;
    begin_drain(relay, c);
    connection_settle(relay, c);
}

static void run_timers(struct service_relay *relay, struct connection *c)
{
    uint64_t now = awake_ms();
    if (c->resetting) {
        if (next_timer(c) <= now)
            reset_what_can_be(relay, c);
        return;
    }
    if (is_over(c) || !c->deadline || c->deadline > now)
        return;
    if (!c->finishing)
        connection_close(relay, c, 0);
    else if (c->flow[0].held || c->flow[1].held ||
             (c->framed >= 0 && !c->flow[c->framed].ended) ||
             (!c->flow[0].finished && !c->flow[1].finished))
        connection_reset(relay, c, ETIMEDOUT);
    else
        connection_close(relay, c, ETIMEDOUT);
}

/* Takes over what other threads asked for. Returns 0 to end the thread. */
static int handle_requests(struct service_relay *relay)
{
    pthread_mutex_lock(&relay->lock);
    struct connection *incoming = relay->incoming;
    uint64_t cancel_through = relay->cancel_through;
    uint64_t finish_through = relay->finish_through;
    int stopping = relay->stopping;
    relay->incoming = relay->incoming_last = NULL;
    relay->cancel_through = relay->finish_through = 0;
    pthread_mutex_unlock(&relay->lock);

    struct connection *next;
    for (struct connection *c = incoming; c; c = next) {
        next = c->next;
        connection_start(relay, c);
    }
    if (cancel_through == 0 && finish_through == 0 && !stopping)
        return 1;
    for (struct connection *c = relay->live; c; c = next) {
        next = c->next;
        if (stopping || (c->sequence > 0 && c->sequence <= cancel_through))
            connection_reset(relay, c, ECANCELED);
        if (stopping)
            connection_close(relay, c, ECANCELED); /* no time to wait */
        else if (c->sequence > 0 && c->sequence <= finish_through)
            connection_finish(relay, c);
    }
    return !stopping;
}

static void *relay_main(void *argument)
{
    struct service_relay *relay = argument;
    struct kevent events[EVENTS_PER_TURN];

    pthread_setname_np("hamn-service-relay");
    int running = 1;
    while (running) {
        struct timespec wait = {0};
        struct connection *next;
        uint64_t earliest = UINT64_MAX;
        for (struct connection *c = relay->timed ? relay->live : NULL; c;
             c = c->next)
            if (next_timer(c) < earliest)
                earliest = next_timer(c);
        if (earliest != UINT64_MAX) {
            uint64_t now = awake_ms();
            uint64_t left = earliest > now ? earliest - now : 0;
            wait.tv_sec = (time_t)(left / 1000);
            wait.tv_nsec = (long)(left % 1000) * 1000000;
        }
        /* Without a change list and with a valid queue, only a signal makes
         * this fail, and then there is nothing to handle. */
        int count = kevent(relay->kqueue_fd, NULL, 0, events, EVENTS_PER_TURN,
                           earliest != UINT64_MAX ? &wait : NULL);
        /* Requests first: an owner that cancels and then turns the VM off
         * must not see the end of its sockets passed on before. */
        running = handle_requests(relay);
        for (int i = 0; i < count; i++)
            handle_event(relay, &events[i]);
        for (struct connection *c = relay->timed ? relay->live : NULL; c;
             c = next) {
            next = c->next;
            run_timers(relay, c);
        }
        reap(relay);
    }
    return NULL;
}

/* ---- The other threads' side ---- */

static void wake(struct service_relay *relay)
{
    struct kevent change;
    EV_SET(&change, 1, EVFILT_USER, 0, NOTE_TRIGGER, 0, NULL);
    kevent(relay->kqueue_fd, &change, 1, NULL, 0, NULL);
}

static int start_thread(struct service_relay *relay)
{
    struct kevent change;
    sigset_t all, old;

    relay->kqueue_fd = kqueue();
    if (relay->kqueue_fd < 0)
        return -1;
    EV_SET(&change, 1, EVFILT_USER, EV_ADD | EV_CLEAR, 0, 0, NULL);
    int error = 0;
    if (fcntl(relay->kqueue_fd, F_SETFD, FD_CLOEXEC) != 0 ||
        kevent(relay->kqueue_fd, &change, 1, NULL, 0, NULL) != 0) {
        error = errno;
    } else {
        /* Signals are the main thread's business. */
        sigfillset(&all);
        pthread_sigmask(SIG_SETMASK, &all, &old);
        error = pthread_create(&relay->thread, NULL, relay_main, relay);
        pthread_sigmask(SIG_SETMASK, &old, NULL);
    }
    if (error == 0)
        return 0;
    close(relay->kqueue_fd);
    errno = error;
    return -1;
}

int service_relay_create(dispatch_queue_t queue,
                         const struct service_relay_limits *limits,
                         struct service_relay **out)
{
    *out = NULL;
    struct service_relay *relay = calloc(1, sizeof(*relay));
    if (!relay)
        return -1;
    relay->queue = queue;
    relay->limits = *limits;
    int error = pthread_mutex_init(&relay->lock, NULL);
    if (error != 0) {
        free(relay);
        errno = error;
        return -1;
    }
    if (start_thread(relay) != 0) {
        error = errno;
        pthread_mutex_destroy(&relay->lock);
        free(relay);
        errno = error;
        return -1;
    }
    dispatch_retain(queue);
    *out = relay;
    return 0;
}

static int prepare_socket(struct peer *peer, struct connection *c, int fd)
{
    int one = 1;
    int flags = fcntl(fd, F_GETFL);
    if (flags < 0 || fcntl(fd, F_SETFL, flags | O_NONBLOCK) != 0 ||
        fcntl(fd, F_SETFD, FD_CLOEXEC) != 0)
        return -1;
    /* Without this, writing to a peer that is gone ends the process. macOS
     * refuses it with EINVAL for a socket that is shut down both ways, to
     * which nothing can be written anyway. */
    if (setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof(one)) != 0) {
        if (errno != EINVAL)
            return -1;
        peer->no_output = 1;
    }
    /* The relay adds no delay of its own. Only TCP knows this option. */
    setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one));
    peer->connection = c;
    peer->fd = fd;
    return 0;
}

static void enqueue(struct service_relay *relay, struct connection *c)
{
    c->next = NULL;
    if (relay->incoming_last)
        relay->incoming_last->next = c;
    else
        relay->incoming = c;
    relay->incoming_last = c;
}

int service_relay_open(struct service_relay *relay, int client, int server,
                       unsigned sides, struct service_relay_meter *meter,
                       service_relay_end_fn ended, void *context)
{
    const int framed = sides & SERVICE_RELAY_CLIENT_FRAMED   ? 0
                       : sides & SERVICE_RELAY_SERVER_FRAMED ? 1 : -1;
    if ((framed == 0 &&
         (sides & (SERVICE_RELAY_CLIENT | SERVICE_RELAY_SERVER_FRAMED))) ||
        (framed == 1 && (sides & SERVICE_RELAY_SERVER))) {
        errno = EINVAL;
        return -1;
    }
    struct connection *c = calloc(1, sizeof(*c));
    if (!c)
        return -1;
    if (prepare_socket(&c->peer[0], c, client) != 0 ||
        prepare_socket(&c->peer[1], c, server) != 0) {
        int error = errno;
        free(c);
        errno = error;
        return -1;
    }
    c->peer[0].promised = (sides & SERVICE_RELAY_CLIENT) != 0;
    c->peer[1].promised = (sides & SERVICE_RELAY_SERVER) != 0;
    c->framed = framed;
    service_frames_init(&c->frames);
    c->meter = meter;
    c->ended = ended;
    c->context = context;
    atomic_fetch_add(&meter->forwarded, 1);
    pthread_mutex_lock(&relay->lock);
    c->sequence = ++relay->opened;
    enqueue(relay, c);
    pthread_mutex_unlock(&relay->lock);
    wake(relay);
    return 0;
}

static void write_answer(char *text, size_t size,
                         enum service_relay_protocol protocol,
                         enum service_relay_reason reason,
                         uint64_t retry_after_ms)
{
    /* The names of the host and guest protocol, design.md 7.2.1. */
    static const char *const NAMES[] = {
        [SERVICE_RELAY_NOT_ALLOWED] = "notAllowed",
        [SERVICE_RELAY_STOPPED] = "stopped",
        [SERVICE_RELAY_REFUSED] = "refused",
        [SERVICE_RELAY_FAILED] = "failed",
        [SERVICE_RELAY_BUSY] = "busy",
    };
    const char *name = NAMES[reason];
    uint64_t seconds = retry_after_ms / 1000 + (retry_after_ms % 1000 != 0);

    if (protocol == SERVICE_RELAY_INTERNAL)
        snprintf(text, size, "{\"ok\":false,\"reason\":\"%s\"}\n", name);
    else
        snprintf(text, size,
                 "HTTP/1.1 503 Service Unavailable\r\n"
                 "Content-Type: text/plain; charset=utf-8\r\n"
                 "Content-Length: %zu\r\n"
                 "Retry-After: %llu\r\n"
                 "Cache-Control: no-store\r\n"
                 "Connection: close\r\n"
                 "\r\n"
                 "%s\n",
                 strlen(name) + 1, (unsigned long long)(seconds ? seconds : 1),
                 name);
}

void service_relay_answer(struct service_relay *relay, int fd,
                          enum service_relay_protocol protocol,
                          enum service_relay_reason reason,
                          uint64_t retry_after_ms)
{
    struct connection *c =
        protocol == SERVICE_RELAY_TCP ? NULL : calloc(1, sizeof(*c));
    if (!c || prepare_socket(&c->peer[0], c, fd) != 0) {
        free(c);
        close(fd);
        return;
    }
    c->peer[1].connection = c;
    c->peer[1].fd = -1;
    c->framed = -1;
    write_answer(c->answer, sizeof(c->answer), protocol, reason,
                 retry_after_ms);
    pthread_mutex_lock(&relay->lock);
    int room = relay->answers < relay->limits.answers;
    if (room) {
        relay->answers++;
        enqueue(relay, c);
    }
    pthread_mutex_unlock(&relay->lock);
    if (room) {
        wake(relay);
        return;
    }
    free(c);
    close(fd);
}

void service_relay_cancel_all(struct service_relay *relay)
{
    pthread_mutex_lock(&relay->lock);
    relay->cancel_through = relay->opened;
    pthread_mutex_unlock(&relay->lock);
    wake(relay);
}

void service_relay_finish_all(struct service_relay *relay)
{
    pthread_mutex_lock(&relay->lock);
    relay->finish_through = relay->opened;
    pthread_mutex_unlock(&relay->lock);
    wake(relay);
}

void service_relay_destroy(struct service_relay *relay)
{
    if (!relay)
        return;
    pthread_mutex_lock(&relay->lock);
    relay->stopping = 1;
    pthread_mutex_unlock(&relay->lock);
    wake(relay);
    pthread_join(relay->thread, NULL);
    close(relay->kqueue_fd);
    pthread_mutex_destroy(&relay->lock);
    dispatch_release(relay->queue);
    free(relay);
}
