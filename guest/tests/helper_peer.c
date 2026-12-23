#include "tests/helper_peer.h"

#include <errno.h>
#include <fcntl.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

static _Noreturn void die(const char *what)
{
    fprintf(stderr, "helper test: %s: %s\n", what, strerror(errno));
    _exit(2);
}

int64_t now_ms(void)
{
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    return (int64_t)now.tv_sec * 1000 + now.tv_nsec / 1000000;
}

void sleep_ms(int ms)
{
    struct timespec pause = { ms / 1000, ms % 1000 * 1000000L };
    nanosleep(&pause, NULL);
}

void stream_bytes(uint64_t seed, int side, uint64_t offset, unsigned char *out,
                  size_t length)
{
    while (length > 0) {
        uint64_t z = seed * 4 + (uint64_t)side * 2 + offset / 8 * 1000003;
        z = (z ^ z >> 30) * UINT64_C(0xbf58476d1ce4e5b9);
        z = (z ^ z >> 27) * UINT64_C(0x94d049bb133111eb);
        z ^= z >> 31;
        size_t skip = offset % 8, part = 8 - skip < length ? 8 - skip : length;
        memcpy(out, (unsigned char *)&z + skip, part);
        out += part;
        offset += part;
        length -= part;
    }
}

static int same_stream(uint64_t seed, int side, uint64_t offset,
                       const unsigned char *bytes, size_t length)
{
    unsigned char expected[4096];
    while (length > 0) {
        size_t part = length < sizeof(expected) ? length : sizeof(expected);
        stream_bytes(seed, side, offset, expected, part);
        if (memcmp(bytes, expected, part) != 0)
            return 0;
        bytes += part;
        offset += part;
        length -= part;
    }
    return 1;
}

static void put_number(unsigned char *out, uint64_t value, int bytes)
{
    for (int i = 0; i < bytes; i++)
        out[i] = (unsigned char)(value >> (8 * (bytes - 1 - i)));
}

static uint64_t get_number(const unsigned char *in, int bytes)
{
    uint64_t value = 0;
    for (int i = 0; i < bytes; i++)
        value = value << 8 | in[i];
    return value;
}

static void request_bytes(const struct request *r,
                          unsigned char out[REQUEST_SIZE])
{
    memcpy(out, "ask!", 4);
    out[4] = (unsigned char)r->habit;
    out[5] = 0;
    put_number(out + 6, r->wait_ms, 2);
    put_number(out + 8, r->seed, 8);
    put_number(out + 16, r->up, 8);
    put_number(out + 24, r->down, 8);
}

static void set_nonblocking(int fd)
{
    if (fcntl(fd, F_SETFL, fcntl(fd, F_GETFL) | O_NONBLOCK) != 0)
        die("O_NONBLOCK");
}

/* Some C libraries give a thread less than the buffers below need. */
static void start_thread(pthread_t *thread, void *(*body)(void *),
                         void *argument)
{
    pthread_attr_t attributes;
    if (pthread_attr_init(&attributes) != 0 ||
        pthread_attr_setstacksize(&attributes, 512 * 1024) != 0 ||
        pthread_create(thread, &attributes, body, argument) != 0)
        die("start a thread");
    pthread_attr_destroy(&attributes);
}

/* ---- the service ---- */

static pthread_mutex_t heard_lock = PTHREAD_MUTEX_INITIALIZER;
static struct {
    uint64_t seed;
    struct report report;
} heard[4096];
static size_t heard_count;

int bind_loopback(uint16_t *port)
{
    int fd = socket(AF_INET, SOCK_STREAM, 0), on = 1;
    struct sockaddr_in address = {
        .sin_family = AF_INET,
        .sin_port = htons(*port),
        .sin_addr.s_addr = htonl(INADDR_LOOPBACK),
    };
    socklen_t size = sizeof(address);
    if (fd < 0 ||
        setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &on, sizeof(on)) != 0 ||
        bind(fd, (struct sockaddr *)&address, size) != 0 ||
        getsockname(fd, (struct sockaddr *)&address, &size) != 0)
        die("bind");
    *port = ntohs(address.sin_port);
    return fd;
}

static void report_bytes(const struct report *r, unsigned char out[REPORT_SIZE])
{
    put_number(out, r->got_all, 4);
    put_number(out + 4, r->ended, 4);
    put_number(out + 8, r->got, 8);
}

static int read_all(int fd, unsigned char *bytes, size_t length)
{
    while (length > 0) {
        ssize_t n = read(fd, bytes, length);
        if (n <= 0)
            return -1;
        bytes += n;
        length -= (size_t)n;
    }
    return 0;
}

static void write_all(int fd, const unsigned char *bytes, size_t length)
{
    while (length > 0) {
        ssize_t n = write(fd, bytes, length);
        if (n <= 0)
            return;
        bytes += n;
        length -= (size_t)n;
    }
}

static void answer_report(int fd, uint64_t seed)
{
    struct report found = { 0 };
    unsigned char bytes[REPORT_SIZE];
    for (int64_t end = now_ms() + 5000; !found.ended && now_ms() < end;) {
        pthread_mutex_lock(&heard_lock);
        for (size_t i = 0; i < heard_count; i++)
            if (heard[i].seed == seed)
                found = heard[i].report;
        pthread_mutex_unlock(&heard_lock);
        if (!found.ended)
            sleep_ms(5);
    }
    report_bytes(&found, bytes);
    write_all(fd, bytes, sizeof(bytes));
}

static void converse(int fd, const struct request *r)
{
    unsigned char in[65536], out[65536];
    struct report report = { 0 };
    uint64_t sent = 0;
    size_t held = 0, offset = 0;
    int right = 1, shut = 0;
    int64_t read_from = now_ms() + r->wait_ms;
    set_nonblocking(fd);
    while (!report.ended || sent < r->down || held > 0) {
        int sends = (sent < r->down || held > 0) &&
                    (r->habit != HABIT_AFTER_END || report.ended);
        if (!sends && !shut && r->habit == HABIT_END_FIRST) {
            shutdown(fd, SHUT_WR);
            shut = 1;
        }
        if (!sends && (r->habit == HABIT_EARLY || r->habit == HABIT_ABORT ||
                       r->habit == HABIT_ABORT_LATE))
            break;
        int64_t wait = read_from - now_ms();
        struct pollfd p = { .fd = fd,
            .events = (short)((report.ended || wait > 0 ? 0 : POLLIN) |
                              (sends ? POLLOUT : 0)) };
        if (!p.events)
            p.fd = -1;
        poll(&p, 1, wait > 0 ? (int)wait : -1);
        if (p.events & POLLIN && p.revents) {
            ssize_t n = read(fd, in, sizeof(in));
            if (n > 0) {
                right &= report.got + (uint64_t)n <= r->up &&
                         same_stream(r->seed, 0, report.got, in, (size_t)n);
                report.got += (uint64_t)n;
            } else if (n == 0) {
                report.ended = 1;
            } else if (errno != EAGAIN) {
                report.ended = 2;
                break;
            }
        }
        if (p.revents && sends) {
            if (held == 0) {
                held = r->down - sent < sizeof(out) ? (size_t)(r->down - sent)
                                                    : sizeof(out);
                stream_bytes(r->seed, 1, sent, out, held);
                sent += held;
                offset = 0;
            }
            ssize_t n = write(fd, out + offset, held);
            if (n > 0) {
                offset += (size_t)n;
                held -= (size_t)n;
            } else if (errno != EAGAIN) {
                report.ended = 2;
                break;
            }
        }
    }
    report.got_all = right && report.got == r->up;
    if (r->habit == HABIT_DUPLEX || r->habit == HABIT_AFTER_END) {
        unsigned char bytes[REPORT_SIZE];
        report_bytes(&report, bytes);
        fcntl(fd, F_SETFL, 0);
        write_all(fd, bytes, sizeof(bytes));
    }
    pthread_mutex_lock(&heard_lock);
    if (heard_count < sizeof(heard) / sizeof(heard[0])) {
        heard[heard_count].seed = r->seed;
        heard[heard_count++].report = report;
    }
    pthread_mutex_unlock(&heard_lock);
}

static void *serve_one(void *argument)
{
    int fd = (int)(intptr_t)argument;
    unsigned char bytes[REQUEST_SIZE];
    if (read_all(fd, bytes, sizeof(bytes)) == 0 &&
        memcmp(bytes, "ask!", 4) == 0) {
        struct request r = { .habit = (enum habit)bytes[4],
                             .wait_ms = (unsigned)get_number(bytes + 6, 2),
                             .seed = get_number(bytes + 8, 8),
                             .up = get_number(bytes + 16, 8),
                             .down = get_number(bytes + 24, 8) };
        if (r.habit == HABIT_REPORT)
            answer_report(fd, r.seed);
        else
            converse(fd, &r);
        if (r.habit == HABIT_EARLY) {
            /* The reset that follows, for what it never read, may destroy an
             * answer that the other end did not read yet. */
            shutdown(fd, SHUT_WR);
            sleep_ms(500);
        }
        if (r.habit == HABIT_ABORT_LATE)
            sleep_ms(1000);
        if (r.habit == HABIT_ABORT || r.habit == HABIT_ABORT_LATE) {
            struct linger now = { .l_onoff = 1, .l_linger = 0 };
            setsockopt(fd, SOL_SOCKET, SO_LINGER, &now, sizeof(now));
        }
    }
    close(fd);
    return NULL;
}

void serve(int listener)
{
    for (;;) {
        pthread_t thread;
        int fd = accept(listener, NULL, NULL);
        if (fd < 0)
            continue;
        fcntl(fd, F_SETFL, 0);
        start_thread(&thread, serve_one, (void *)(intptr_t)fd);
        pthread_detach(thread);
    }
}

/* ---- the host ---- */

enum { DATA = 1, CREDIT, END, RESET, OPEN, OPENED, REFUSED, READY, PORTS };
#define WINDOW_TO_HELPER 65536
#define WINDOW_TO_HOST 262144

static void *grown(void *bytes, size_t *capacity, size_t needed)
{
    if (needed <= *capacity)
        return bytes;
    while (*capacity < needed)
        *capacity = *capacity ? 2 * *capacity : 65536;
    if (!(bytes = realloc(bytes, *capacity)))
        die("memory");
    return bytes;
}

static void broken(struct peer *peer, const char *what, uint32_t number)
{
    fprintf(stderr, "FAIL: the helper sends %s (number %u)\n", what, number);
    peer->broken++;
}

void peer_init(struct peer *peer, int outer, int to, int from, int errors)
{
    memset(peer, 0, sizeof(*peer));
    peer->outer = outer;
    peer->to = to;
    peer->from = from;
    peer->errors = errors;
    peer->answer = 1;
    set_nonblocking(to);
    set_nonblocking(from);
    if (errors >= 0)
        set_nonblocking(errors);
}

void peer_free(struct peer *peer)
{
    for (uint32_t i = 1; i <= peer->last; i++)
        free(peer->flows[i].echo);
    free(peer->out);
    free(peer->in);
}

void peer_send(struct peer *peer, const void *bytes, size_t length)
{
    if (peer->out_start > 0) {
        memmove(peer->out, peer->out + peer->out_start, peer->out_length);
        peer->out_start = 0;
    }
    peer->out = grown(peer->out, &peer->out_capacity,
                      peer->out_length + length);
    memcpy(peer->out + peer->out_length, bytes, length);
    peer->out_length += length;
}

static void send_frame(struct peer *peer, int type, uint32_t number,
                       const void *content, size_t length)
{
    unsigned char header[8];
    put_number(header, (uint64_t)length, 4);
    header[0] = (unsigned char)type;
    put_number(header + 4, number, 4);
    peer_send(peer, header, sizeof(header));
    if (length > 0)
        peer_send(peer, content, length);
}

static void close_flow(struct flow *flow)
{
    flow->state = FLOW_CLOSED;
    flow->closed_at = now_ms();
}

static struct flow *new_flow(struct peer *peer)
{
    if (peer->last == FLOWS_MAX) {
        errno = ENOSPC;
        die("flows");
    }
    struct flow *flow = &peer->flows[++peer->last];
    flow->state = FLOW_ASKED;
    flow->may_send = WINDOW_TO_HELPER;
    flow->may_get = WINDOW_TO_HOST;
    return flow;
}

uint32_t peer_open(struct peer *peer, const struct request *request)
{
    new_flow(peer)->request = *request;
    send_frame(peer, OPEN, peer->last, NULL, 0);
    return peer->last;
}

void peer_reset(struct peer *peer, uint32_t number)
{
    send_frame(peer, RESET, number, NULL, 0);
    close_flow(&peer->flows[number]);
}

void peer_ask_ports(struct peer *peer)
{
    send_frame(peer, PORTS, 0, NULL, 0);
}

static void got_data(struct peer *peer, struct flow *f, uint32_t number,
                     const unsigned char *bytes, size_t length)
{
    if (length > f->may_get)
        broken(peer, "more than its window", number);
    f->may_get -= length;
    if (peer->outer) {
        size_t capacity = 0;
        f->echo = grown(f->echo, &capacity, f->echo_length + length);
        memcpy(f->echo + f->echo_length, bytes, length);
        f->echo_length += length;
        f->got += length;
        return;
    }
    f->owed += length;
    size_t part = f->got < f->request.down ? (size_t)(f->request.down - f->got)
                                           : 0;
    if (part > length)
        part = length;
    f->wrong |= !same_stream(f->request.seed, 1, f->got, bytes, part);
    for (size_t i = part; i < length; i++) {
        uint64_t at = f->got + i - f->request.down;
        if (at < REPORT_SIZE)
            f->report[at] = bytes[i];
        else
            f->wrong = 1;
    }
    f->got += length;
}

static void got_open(struct peer *peer, uint32_t number,
                     const unsigned char *content, size_t length)
{
    if (!peer->outer || number != peer->last + 1 || length < 1 || length > 63) {
        broken(peer, "a wrong OPEN", number);
        return;
    }
    struct flow *f = new_flow(peer);
    memcpy(f->target, content, length);
    if (peer->refuse_from && (int)number >= peer->refuse_from) {
        send_frame(peer, REFUSED, number, "\5", 1);
        close_flow(f);
        f->refusal = 5;
    } else if (peer->answer) {
        send_frame(peer, OPENED, number, NULL, 0);
        f->state = FLOW_OPEN;
    }
}

static void got_stream_frame(struct peer *peer, int type, uint32_t number,
                             const unsigned char *content, size_t length)
{
    if (type == READY && length == 0 && number == 0 && !peer->ready &&
        peer->port_answers == 0) {
        peer->ready = 1;
        return;
    }
    if (type != PORTS || number != 0 || length % 2 != 0 || length > 64 ||
        peer->outer) {
        broken(peer, "a wrong frame about itself", number);
        return;
    }
    peer->port_answers++;
    peer->port_count = length / 2;
    for (size_t i = 0; i < length / 2; i++)
        peer->ports[i] = (uint16_t)get_number(content + 2 * i, 2);
}

static void got_frame(struct peer *peer, int type, uint32_t number,
                      const unsigned char *content, size_t length)
{
    if (type == READY || type == PORTS) {
        got_stream_frame(peer, type, number, content, length);
        return;
    }
    if (type == OPEN) {
        got_open(peer, number, content, length);
        return;
    }
    if (number == 0 || number > peer->last) {
        broken(peer, "a number that was never opened", number);
        return;
    }
    struct flow *f = &peer->flows[number];
    if (f->state == FLOW_CLOSED)
        return; /* late */
    if (f->state == FLOW_ASKED && !peer->outer && type == OPENED &&
        length == 0) {
        f->state = FLOW_OPEN;
    } else if (f->state == FLOW_ASKED && !peer->outer && type == REFUSED &&
               length == 1 && (content[0] == 4 || content[0] == 5)) {
        f->refusal = content[0];
        close_flow(f);
    } else if (type == RESET && length == 0 &&
               (f->state == FLOW_OPEN || peer->outer)) {
        f->reset = 1;
        close_flow(f);
    } else if (f->state != FLOW_OPEN) {
        broken(peer, "a frame before the answer", number);
    } else if (type == DATA && !f->got_end && length >= 1 && length <= 65536) {
        got_data(peer, f, number, content, length);
    } else if (type == CREDIT && length == 4 && get_number(content, 4) > 0 &&
               get_number(content, 4) + f->may_send <= WINDOW_TO_HELPER) {
        f->may_send += get_number(content, 4);
    } else if (type == END && length == 0 && !f->got_end) {
        f->got_end = 1;
        if (f->sent_end)
            close_flow(f);
    } else {
        broken(peer, "a frame against the rules", number);
    }
}

static void got_bytes(struct peer *peer, const unsigned char *bytes,
                      size_t length)
{
    size_t at = 0;
    peer->in = grown(peer->in, &peer->in_capacity, peer->in_length + length);
    memcpy(peer->in + peer->in_length, bytes, length);
    peer->in_length += length;
    while (peer->in_length - at >= 8 && !peer->broken) {
        const unsigned char *frame = peer->in + at;
        size_t size = (size_t)get_number(frame + 1, 3);
        if (size > 65536) {
            broken(peer, "a frame that is too long", 0);
            break;
        }
        if (peer->in_length - at < 8 + size)
            break;
        got_frame(peer, frame[0], (uint32_t)get_number(frame + 4, 4), frame + 8,
                  size);
        at += 8 + size;
    }
    peer->in_length -= at;
    memmove(peer->in, peer->in + at, peer->in_length);
}

static void got_error_text(struct peer *peer, const unsigned char *bytes,
                           size_t length)
{
    size_t room = sizeof(peer->error_text) - 1 - peer->error_length;
    if (length > room)
        length = room;
    memcpy(peer->error_text + peer->error_length, bytes, length);
    peer->error_length += length;
}

/* Docker puts a byte for the stream, three zeros and a length before each
 * piece. The pieces have nothing to do with our frames. */
static void got_wrapped(struct peer *peer, const unsigned char *bytes,
                        size_t length)
{
    while (length > 0) {
        if (peer->wrapped_left == 0) {
            peer->wrapper[peer->wrapper_length++] = *bytes++;
            length--;
            if (peer->wrapper_length == 8) {
                peer->wrapped_left = (size_t)get_number(peer->wrapper + 4, 4);
                peer->wrapper_length = 0;
            }
            continue;
        }
        size_t part = length < peer->wrapped_left ? length : peer->wrapped_left;
        if (peer->wrapper[0] == 1)
            got_bytes(peer, bytes, part);
        else
            got_error_text(peer, bytes, part);
        bytes += part;
        length -= part;
        peer->wrapped_left -= part;
    }
}

/* The next bytes of a flow, or its end, or a credit. */
static void say(struct peer *peer, uint32_t number)
{
    struct flow *f = &peer->flows[number];
    unsigned char content[16384];
    if (f->state != FLOW_OPEN)
        return;
    if (f->owed >= WINDOW_TO_HOST / 4 && !f->hold && !f->got_end) {
        put_number(content, f->owed, 4);
        send_frame(peer, CREDIT, number, content, 4);
        f->may_get += f->owed;
        f->owed = 0;
    }
    uint64_t total = peer->outer ? f->sent + f->echo_length
                                 : REQUEST_SIZE + f->request.up;
    size_t size = f->may_send < sizeof(content) ? f->may_send : sizeof(content);
    if (size > total - f->sent)
        size = (size_t)(total - f->sent);
    if (size > 0 && !f->sent_end) {
        if (peer->outer) {
            memcpy(content, f->echo, size);
            f->echo_length -= size;
            memmove(f->echo, f->echo + size, f->echo_length);
            f->owed += size;
        } else if (f->sent < REQUEST_SIZE) {
            unsigned char request[REQUEST_SIZE];
            request_bytes(&f->request, request);
            if (size > REQUEST_SIZE - f->sent)
                size = (size_t)(REQUEST_SIZE - f->sent);
            memcpy(content, request + f->sent, size);
        } else {
            stream_bytes(f->request.seed, 0, f->sent - REQUEST_SIZE, content,
                         size);
            if (f->flip)
                content[size / 2] ^= 1;
            f->flip = 0;
        }
        send_frame(peer, DATA, number, content, size);
        f->sent += size;
        f->may_send -= size;
    }
    if (f->sent == total && f->echo_length == 0 && !f->sent_end &&
        (!peer->outer || f->got_end)) {
        send_frame(peer, END, number, NULL, 0);
        f->sent_end = 1;
        if (f->got_end)
            close_flow(f);
    }
}

void peer_step(struct peer *peer, int timeout)
{
    static unsigned char bytes[262144];
    for (uint32_t i = 0; i < peer->last && peer->out_length < 262144; i++) {
        peer->turn = peer->turn % peer->last + 1;
        say(peer, peer->turn);
    }
    struct pollfd p[3] = {
        { .fd = peer->ended || peer->deaf ? -1 : peer->from, .events = POLLIN },
        { .fd = peer->out_length > 0 ? peer->to : -1, .events = POLLOUT },
        { .fd = peer->errors, .events = POLLIN },
    };
    if (poll(p, 3, timeout) < 0 && errno != EINTR)
        die("poll");
    if (p[0].revents) {
        ssize_t n = read(peer->from, bytes,
                         peer->sip ? peer->sip : sizeof(bytes));
        if (n == 0 || (n < 0 && errno != EAGAIN))
            peer->ended = 1;
        else if (n > 0 && peer->wrapped)
            got_wrapped(peer, bytes, (size_t)n);
        else if (n > 0)
            got_bytes(peer, bytes, (size_t)n);
    }
    if (p[1].revents) {
        ssize_t n = write(peer->to, peer->out + peer->out_start,
                          peer->out_length);
        if (n > 0) {
            peer->out_start += (size_t)n;
            peer->out_length -= (size_t)n;
        } else if (errno != EAGAIN) {
            peer->out_length = 0; /* the helper is gone */
        }
    }
    if (p[2].revents) {
        ssize_t n = read(peer->errors, bytes, sizeof(bytes));
        if (n > 0)
            got_error_text(peer, bytes, (size_t)n);
        else
            peer->errors = -1;
    }
}

int peer_run(struct peer *peer, int (*done)(const struct peer *peer), int limit)
{
    int64_t end = now_ms() + limit;
    while (!done(peer) && !peer->ended && !peer->broken) {
        int64_t left = end - now_ms();
        if (left <= 0)
            break;
        /* While there is something to generate, only the pipe sets the pace. */
        peer_step(peer, left < 50 ? (int)left : 50);
    }
    return done(peer) && !peer->broken;
}

int peer_is_ready(const struct peer *peer)
{
    return peer->ready;
}

int peer_all_closed(const struct peer *peer)
{
    for (uint32_t i = 1; i <= peer->last; i++)
        if (peer->flows[i].state != FLOW_CLOSED)
            return 0;
    return 1;
}

struct report flow_report(const struct flow *flow)
{
    return (struct report){
        .got_all = (uint32_t)get_number(flow->report, 4),
        .ended = (uint32_t)get_number(flow->report + 4, 4),
        .got = get_number(flow->report + 8, 8),
    };
}

/* The service's answer arrived whole; its own report is another matter. */
int flow_holds_all(const struct flow *flow)
{
    int reports = flow->request.habit == HABIT_DUPLEX ||
                  flow->request.habit == HABIT_AFTER_END ||
                  flow->request.habit == HABIT_REPORT;
    return flow->state == FLOW_CLOSED && !flow->refusal && !flow->reset &&
           flow->got_end && flow->sent_end && !flow->wrong &&
           flow->got == flow->request.down + (reports ? REPORT_SIZE : 0);
}

int flow_whole(const struct flow *flow)
{
    struct report report = flow_report(flow);
    return flow_holds_all(flow) && report.got_all && report.ended == 1 &&
           report.got == flow->request.up;
}

/* ---- the app ---- */

struct app {
    pthread_t thread;
    struct sockaddr_in address;
    uint64_t seed;
    size_t bytes;
    int64_t read_from;
    struct app_result result;
};

static void *app_connection(void *argument)
{
    struct app *app = argument;
    unsigned char out[16384], in[16384];
    size_t sent = 0, got = 0, held = 0, offset = 0;
    int ended = 0, wrong = 0, reset = 0;
    ssize_t n = -1;
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    app->result = (struct app_result){ .other = 1 };
    if (fd < 0 || connect(fd, (struct sockaddr *)&app->address,
                          sizeof(app->address)) != 0) {
        /* The reset may come before this thread runs again. */
        if (fd >= 0 && errno == ECONNRESET)
            app->result = (struct app_result){ .reset = 1 };
        if (fd >= 0)
            close(fd);
        return NULL;
    }
    set_nonblocking(fd);
    for (;;) {
        int waits = now_ms() < app->read_from;
        struct pollfd p = { .fd = fd,
                            .events = (short)((waits ? 0 : POLLIN) |
                                              (ended ? 0 : POLLOUT)) };
        if (poll(&p, 1, waits ? 100 : 30000) <= 0) {
            if (waits)
                continue;
            break;
        }
        if (p.revents & POLLOUT && !ended) {
            if (held == 0) {
                held = app->bytes - sent < sizeof(out) ? app->bytes - sent
                                                       : sizeof(out);
                stream_bytes(app->seed, 0, sent, out, held);
                offset = 0;
            }
            n = held > 0 ? write(fd, out + offset, held) : 0;
            if (n < 0 && errno != EAGAIN) {
                reset = 1; /* told once, to a read or, as here, to a write */
                break;
            }
            if (n > 0) {
                offset += (size_t)n;
                held -= (size_t)n;
                sent += (size_t)n;
            }
            if (sent == app->bytes) {
                shutdown(fd, SHUT_WR);
                ended = 1;
            }
        }
        if (p.revents & (POLLIN | POLLHUP | POLLERR)) {
            n = read(fd, in, sizeof(in));
            if (n < 0 && errno == EAGAIN)
                continue;
            reset = n < 0;
            if (n <= 0)
                break;
            wrong |= !same_stream(app->seed, 0, got, in, (size_t)n);
            got += (size_t)n;
        }
    }
    int whole = !reset && n == 0 && ended && !wrong && got == app->bytes;
    app->result = (struct app_result){ whole, reset, !whole && !reset };
    close(fd);
    return NULL;
}

struct app_result run_app(struct in_addr address, uint16_t port, int count,
                          size_t bytes, int wait)
{
    struct app_result sum = { 0 };
    struct app *apps = calloc((size_t)count, sizeof(*apps));
    if (!apps)
        die("memory");
    for (int i = 0; i < count; i++) {
        apps[i].address = (struct sockaddr_in){
            .sin_family = AF_INET, .sin_port = htons(port), .sin_addr = address };
        apps[i].seed = 7000 + (uint64_t)i;
        apps[i].bytes = bytes;
        apps[i].read_from = now_ms() + wait;
        start_thread(&apps[i].thread, app_connection, &apps[i]);
    }
    for (int i = 0; i < count; i++) {
        pthread_join(apps[i].thread, NULL);
        sum.whole += apps[i].result.whole;
        sum.reset += apps[i].result.reset;
        sum.other += apps[i].result.other;
    }
    free(apps);
    return sum;
}
